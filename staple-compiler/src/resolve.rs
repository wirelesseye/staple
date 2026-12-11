//! Name resolution and stable semantic identities.
//!
//! [`NameResolver`] consumes a loaded program and expands its macros before resolution.
//! It resolves imports, lexical scopes, declarations, patterns, and references,
//! assigning module, symbol, function, type, trait, and parameter identities.
//! Missing or ambiguous names produce source diagnostics.
//!
//! The resulting [`ResolvedModule`] owns the program and resolution tables.
//! The checker uses these identities rather than source spellings to associate
//! types, effects, and ownership facts with declarations and occurrences.

use std::collections::{BTreeMap, HashMap, HashSet};

mod resource_bindings;

use crate::{ModuleId, Program};
use staple_syntax::{
    Accessor, Binding, BindingKind, BlockExpression, Diagnostic, Expression, Item,
    MacroDeclaration, Module, Pattern, PatternBindingKind, Span, Submodule, SyntaxId, Type,
    TypeDeclaration, TypeParameterPattern, UseDeclaration, UseKind, Visibility,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SymbolId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FunctionId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TypeId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TraitId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TraitMethodId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TypeParameterId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MacroId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DefinitionId {
    Symbol(SymbolId),
    Type(TypeId),
    TypeParameter(TypeParameterId),
    Trait(TraitId),
    TraitMethod(TraitMethodId),
    Macro(MacroId),
    Module(ModuleId),
    CompileTime(SyntaxId),
}

#[derive(Debug, Clone)]
pub struct ResolvedTrait {
    pub id: TraitId,
    pub declaration: staple_syntax::TraitDeclaration,
    pub parameters: Vec<TypeParameterId>,
    pub functional_dependencies: Vec<ResolvedFunctionalDependency>,
    pub methods: Vec<TraitMethodId>,
    pub default_methods: HashMap<TraitMethodId, FunctionId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFunctionalDependency {
    pub determinants: Vec<TypeParameterId>,
    pub dependent: TypeParameterId,
}

#[derive(Debug, Clone)]
pub struct ResolvedTraitImplementation {
    pub syntax: SyntaxId,
    pub span: Span,
    pub trait_id: TraitId,
    pub parameters: Vec<TypeParameterId>,
    pub arguments: Vec<Type>,
    /// Bound associated types, ordered like the trait's declaration. Empty
    /// for negative implementations.
    pub associated_arguments: Vec<Type>,
    pub trait_bounds: Vec<staple_syntax::TraitBound>,
    pub subtype_bounds: Vec<staple_syntax::SubtypeBound>,
    pub equality_bounds: Vec<staple_syntax::EqualityBound>,
    pub negative: bool,
    pub methods: HashMap<TraitMethodId, FunctionId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinType {
    Never,
    Integer(IntegerType),
    Float(FloatType),
    String,
    Shared,
    Unique,
    SharedBuffer,
    Buffer,
    CChar,
    RawOpaquePtr,
    RawOpaqueMutPtr,
    CString,
    Char,
    RawPtr,
    RawMutPtr,
    IO,
    Reactive,
    Syntax,
    Coroutine,
    Task,
    Completed,
    Cancelled,
    Scheduler,
    Tasks,
    Wait,
    Resolver,
    CompletionToken,
}

/// Describes a compiler-owned construction strategy that may be entered while
/// the constructed type is still being resolved.
///
/// This is declaration metadata rather than a trait obligation: construction
/// participates in type resolution itself, so resolving a trait implementation
/// first would be circular.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecursiveConstruction {
    Syntax,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FloatType {
    F32,
    F64,
}

impl FloatType {
    pub const ALL: [Self; 2] = [Self::F32, Self::F64];

    pub fn name(self) -> &'static str {
        match self {
            Self::F32 => "F32",
            Self::F64 => "F64",
        }
    }

    pub fn intrinsic_name(self) -> &'static str {
        match self {
            Self::F32 => "f32",
            Self::F64 => "f64",
        }
    }

    /// The float type named by a literal suffix, if it is a float suffix.
    pub fn from_number_suffix(suffix: staple_syntax::number_literal::NumberSuffix) -> Option<Self> {
        use staple_syntax::number_literal::NumberSuffix;
        match suffix {
            NumberSuffix::F32 => Some(Self::F32),
            NumberSuffix::F64 => Some(Self::F64),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegerType {
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    ISize,
    USize,
}

impl IntegerType {
    pub const ALL: [Self; 10] = [
        Self::I8,
        Self::I16,
        Self::I32,
        Self::I64,
        Self::U8,
        Self::U16,
        Self::U32,
        Self::U64,
        Self::ISize,
        Self::USize,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::I8 => "I8",
            Self::I16 => "I16",
            Self::I32 => "I32",
            Self::I64 => "I64",
            Self::U8 => "U8",
            Self::U16 => "U16",
            Self::U32 => "U32",
            Self::U64 => "U64",
            Self::ISize => "ISize",
            Self::USize => "USize",
        }
    }

    pub fn intrinsic_name(self) -> &'static str {
        match self {
            Self::I8 => "i8",
            Self::I16 => "i16",
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::U8 => "u8",
            Self::U16 => "u16",
            Self::U32 => "u32",
            Self::U64 => "u64",
            Self::ISize => "isize",
            Self::USize => "usize",
        }
    }

    pub fn is_signed(self) -> bool {
        matches!(
            self,
            Self::I8 | Self::I16 | Self::I32 | Self::I64 | Self::ISize
        )
    }

    /// The signedness counterpart of this integer type at the same width.
    pub fn sign_counterpart(self) -> Self {
        match self {
            Self::I8 => Self::U8,
            Self::I16 => Self::U16,
            Self::I32 => Self::U32,
            Self::I64 => Self::U64,
            Self::ISize => Self::USize,
            Self::U8 => Self::I8,
            Self::U16 => Self::I16,
            Self::U32 => Self::I32,
            Self::U64 => Self::I64,
            Self::USize => Self::ISize,
        }
    }

    pub fn fixed_width(self) -> Option<u32> {
        match self {
            Self::I8 | Self::U8 => Some(8),
            Self::I16 | Self::U16 => Some(16),
            Self::I32 | Self::U32 => Some(32),
            Self::I64 | Self::U64 => Some(64),
            Self::ISize | Self::USize => None,
        }
    }

    /// The integer type named by a literal suffix, if it is an integer suffix.
    pub fn from_number_suffix(suffix: staple_syntax::number_literal::NumberSuffix) -> Option<Self> {
        use staple_syntax::number_literal::NumberSuffix;
        match suffix {
            NumberSuffix::I8 => Some(Self::I8),
            NumberSuffix::I16 => Some(Self::I16),
            NumberSuffix::I32 => Some(Self::I32),
            NumberSuffix::I64 => Some(Self::I64),
            NumberSuffix::ISize => Some(Self::ISize),
            NumberSuffix::U8 => Some(Self::U8),
            NumberSuffix::U16 => Some(Self::U16),
            NumberSuffix::U32 => Some(Self::U32),
            NumberSuffix::U64 => Some(Self::U64),
            NumberSuffix::USize => Some(Self::USize),
            NumberSuffix::F32 | NumberSuffix::F64 => None,
        }
    }

    /// The literal spelling for this integer type (`u8`, `isize`, ...).
    pub fn suffix(self) -> &'static str {
        self.intrinsic_name()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegerBinaryOperation {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
}

/// Floating-point arithmetic. Kept separate from [`IntegerBinaryOperation`]
/// because floats add operations (`min`, `max`, `copysign`) that integers do
/// not share, and because an integer `%` and a float `%` lower differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FloatBinaryOperation {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Min,
    Max,
    CopySign,
}

/// A one-operand floating-point operation backed by an LLVM intrinsic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FloatUnaryOperation {
    Floor,
    Ceil,
    Trunc,
    Round,
    RoundEven,
    Abs,
    Sqrt,
}

/// A three-operand floating-point operation backed by an LLVM intrinsic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FloatTernaryOperation {
    MulAdd,
}

/// The intrinsics a float type's companion declares, keyed by the suffix of
/// their `__f32_`/`__f64_` name. Both name resolution and compile-time
/// evaluation read this one table.
pub(crate) fn float_companion_intrinsics(
    float: FloatType,
) -> [(&'static str, IntrinsicFunction); 13] {
    use FloatBinaryOperation as Binary;
    use FloatUnaryOperation as Unary;
    let unary = |operation| IntrinsicFunction::FloatUnary { float, operation };
    let binary = |operation| IntrinsicFunction::FloatBinary { float, operation };
    [
        ("floor", unary(Unary::Floor)),
        ("ceil", unary(Unary::Ceil)),
        ("trunc", unary(Unary::Trunc)),
        ("round", unary(Unary::Round)),
        ("round_even", unary(Unary::RoundEven)),
        ("abs", unary(Unary::Abs)),
        ("sqrt", unary(Unary::Sqrt)),
        ("min", binary(Binary::Min)),
        ("max", binary(Binary::Max)),
        ("copysign", binary(Binary::CopySign)),
        (
            "mul_add",
            IntrinsicFunction::FloatTernary {
                float,
                operation: FloatTernaryOperation::MulAdd,
            },
        ),
        ("to_bits", IntrinsicFunction::FloatToBits { float }),
        ("from_bits", IntrinsicFunction::FloatFromBits { float }),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegerCompareOperation {
    Equal,
    NotEqual,
    LessThan,
    LessThanOrEqual,
    GreaterThan,
    GreaterThanOrEqual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegerOverflowOperation {
    Add,
    Subtract,
    Multiply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegerCountOperation {
    CountOnes,
    LeadingZeros,
    TrailingZeros,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegerUnaryOperation {
    SwapBytes,
    ReverseBits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegerRotateDirection {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegerBitwiseOperation {
    And,
    Or,
    Xor,
    ShiftLeft,
    ShiftRight,
}

/// The intrinsics an integer type's companion declares, keyed by the suffix of
/// their `__i32_`/`__u64_` name. Both name resolution and compile-time
/// evaluation read this one table.
pub(crate) fn integer_companion_intrinsics(
    integer: IntegerType,
) -> [(&'static str, IntrinsicFunction); 11] {
    use IntegerCountOperation as Count;
    use IntegerOverflowOperation as Overflow;
    use IntegerRotateDirection as Rotate;
    use IntegerUnaryOperation as Unary;
    [
        (
            "overflowing_add",
            IntrinsicFunction::IntegerOverflowing {
                integer,
                operation: Overflow::Add,
            },
        ),
        (
            "overflowing_subtract",
            IntrinsicFunction::IntegerOverflowing {
                integer,
                operation: Overflow::Subtract,
            },
        ),
        (
            "overflowing_multiply",
            IntrinsicFunction::IntegerOverflowing {
                integer,
                operation: Overflow::Multiply,
            },
        ),
        (
            "count_ones",
            IntrinsicFunction::IntegerCount {
                integer,
                operation: Count::CountOnes,
            },
        ),
        (
            "leading_zeros",
            IntrinsicFunction::IntegerCount {
                integer,
                operation: Count::LeadingZeros,
            },
        ),
        (
            "trailing_zeros",
            IntrinsicFunction::IntegerCount {
                integer,
                operation: Count::TrailingZeros,
            },
        ),
        (
            "swap_bytes",
            IntrinsicFunction::IntegerUnary {
                integer,
                operation: Unary::SwapBytes,
            },
        ),
        (
            "reverse_bits",
            IntrinsicFunction::IntegerUnary {
                integer,
                operation: Unary::ReverseBits,
            },
        ),
        (
            "rotate_left",
            IntrinsicFunction::IntegerRotate {
                integer,
                direction: Rotate::Left,
            },
        ),
        (
            "rotate_right",
            IntrinsicFunction::IntegerRotate {
                integer,
                direction: Rotate::Right,
            },
        ),
        ("cast_sign", IntrinsicFunction::IntegerSignCast { integer }),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrimitiveMacro {
    CString,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMacro {
    pub modifier_vocabulary: Vec<staple_syntax::ModifierVocabularyEntry>,
    pub declaration: SyntaxId,
    pub name: String,
    pub modifier: bool,
    pub signature: String,
    pub docs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompileTimeBindingKind {
    MacroParameter,
    Helper,
    HelperParameter,
    Local,
    Builtin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileTimeBindingInfo {
    pub declaration: SyntaxId,
    /// Where the binding is declared.
    pub declaration_span: Span,
    pub name: String,
    pub type_display: Option<String>,
    pub kind: CompileTimeBindingKind,
    pub mutable: bool,
    pub declaration_prefix: Option<String>,
    pub module: ModuleId,
    pub definition: Option<DefinitionId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntrinsicFunction {
    NumericConvert {
        from: NumericType,
        to: NumericType,
    },
    ParseNumber {
        to: NumericType,
    },
    PointerLoad,
    PointerStore,
    PointerOffset,
    PointerCast,
    PointerAddress,
    AddressPointer,
    ValidateUtf8,
    ToString {
        value: NumericType,
    },
    IntegerBinary {
        integer: IntegerType,
        operation: IntegerBinaryOperation,
    },
    IntegerCompare {
        integer: IntegerType,
        operation: IntegerCompareOperation,
    },
    IntegerBitwise {
        integer: IntegerType,
        operation: IntegerBitwiseOperation,
    },
    IntegerNot {
        integer: IntegerType,
    },
    /// A wrapping arithmetic result paired with a `U8` overflow status.
    IntegerOverflowing {
        integer: IntegerType,
        operation: IntegerOverflowOperation,
    },
    /// A bit count widened to `U32` for every integer width.
    IntegerCount {
        integer: IntegerType,
        operation: IntegerCountOperation,
    },
    /// Byte or bit reversal within the integer's own width.
    IntegerUnary {
        integer: IntegerType,
        operation: IntegerUnaryOperation,
    },
    /// Reinterpret the bits as the other signedness at the same width
    /// (`cast_signed` on unsigned types, `cast_unsigned` on signed ones).
    IntegerSignCast {
        integer: IntegerType,
    },
    /// A rotation whose `U32` count is reduced modulo the integer's width.
    IntegerRotate {
        integer: IntegerType,
        direction: IntegerRotateDirection,
    },
    FloatBinary {
        float: FloatType,
        operation: FloatBinaryOperation,
    },
    FloatUnary {
        float: FloatType,
        operation: FloatUnaryOperation,
    },
    FloatTernary {
        float: FloatType,
        operation: FloatTernaryOperation,
    },
    /// `F32`/`F64` to their unsigned bit pattern (`U32`/`U64`).
    FloatToBits {
        float: FloatType,
    },
    /// The unsigned bit pattern (`U32`/`U64`) to `F32`/`F64`.
    FloatFromBits {
        float: FloatType,
    },
    FloatCompare {
        float: FloatType,
        operation: IntegerCompareOperation,
    },
    StringAdd,
    /// `std.source.__caller_file`: the file of the enclosing `@track_caller`
    /// function's caller, read from its closure environment.
    CallerFile,
    /// `std.source.__caller_line`: the line of that caller, as `U32`.
    CallerLine,
    /// `std.source.__caller_column`: the column of that caller, as `U32`.
    CallerColumn,
    SizeOf,
    AlignOf,
    /// The spelling an `Ident<Spelling>` parse target names, as `String`.
    SyntaxIdentSpelling,
    /// Reinterprets a `String` as a syntax identifier's spelling parameter.
    SyntaxSpellingValue,
    NeedsDrop,
    GcAllocate,
    GcRelease,
    GcPin,
    GcUnpin,
    GcFinalizeWith,
    Trap,
    /// Whether integer operators check for overflow: true while a constant
    /// is computed, false in macros and in ordinary programs.
    OverflowChecks,
    CheckedMul,
    PointerRead,
    PointerDropInPlace,
    PointerAdd,
    PointerCopyNonoverlapping,
    SharedBufferLength,
    BufferWithCapacity,
    BufferLength,
    BufferCapacity,
    BufferPush,
    BufferPop,
    BufferGet,
    BufferIntoShared,
    BufferFromArray,
    BufferTransfer,
    BufferClone,
    ReactiveScope,
    Reaction,
    Batch,
    Snapshot,
    /// Synchronous coroutine driver: runs a `Coroutine{E}<T>` to
    /// completion and yields `T`. Scheduler-driven tasks advance through `pump`.
    CoroutineBlockOn,
    SchedulerCreate,
    TaskScope,
    Spawn,
    Pump,
    YieldNow,
    TaskIsFinished,
    TaskCancel,
    Completion,
    CompletionWithCancel,
    CompletionToken,
    CompletionTokenResolve,
    CompletionTokenCancel,
    ResolverComplete,
    ResolverCancel,
    Until,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NumericType {
    Integer(IntegerType),
    Float(FloatType),
}

impl NumericType {
    pub const ALL: [Self; 12] = [
        Self::Integer(IntegerType::I8),
        Self::Integer(IntegerType::I16),
        Self::Integer(IntegerType::I32),
        Self::Integer(IntegerType::I64),
        Self::Integer(IntegerType::U8),
        Self::Integer(IntegerType::U16),
        Self::Integer(IntegerType::U32),
        Self::Integer(IntegerType::U64),
        Self::Integer(IntegerType::ISize),
        Self::Integer(IntegerType::USize),
        Self::Float(FloatType::F32),
        Self::Float(FloatType::F64),
    ];

    pub fn intrinsic_name(self) -> &'static str {
        match self {
            Self::Integer(integer) => integer.intrinsic_name(),
            Self::Float(float) => float.intrinsic_name(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedFunction {
    pub id: FunctionId,
    pub name: String,
    pub binding_syntax: Option<SyntaxId>,
    pub pattern: Pattern,
    pub generics: Option<staple_syntax::GenericParameters>,
    pub effect_lower_bound: Option<staple_syntax::EffectSet>,
    pub result_annotation: Option<Type>,
    pub binding_annotation: Option<Type>,
    /// Whether `binding_annotation` supplies parameter markers the pattern
    /// omits, as for a `let`-bound function. A `def` or trait member must
    /// repeat its annotation's markers.
    pub markers_from_annotation: bool,
    pub companion_target: Option<Type>,
    pub type_parameters: Vec<TypeParameterPattern>,
    pub trait_bounds: Vec<staple_syntax::TraitBound>,
    pub subtype_bounds: Vec<staple_syntax::SubtypeBound>,
    pub equality_bounds: Vec<staple_syntax::EqualityBound>,
    pub captures: Vec<SymbolId>,
    /// Set on the outermost function stage of a `@track_caller` binding. Its
    /// closure environment carries the caller's source location.
    pub track_caller: bool,
    pub body: Expression,
}

/// A resolver-owned symbol declaration record, ordered by `SymbolId`.
///
/// `module_symbol` distinguishes a module-level symbol (whose owner entry is
/// `None`) from a macro quote placeholder, which has no owner entry at all.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedSymbolInfo {
    pub id: SymbolId,
    pub declaration: SyntaxId,
    pub span: Span,
    pub module: ModuleId,
    pub owner: Option<FunctionId>,
    pub module_symbol: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedModule {
    program: Program,
    functions: Vec<ResolvedFunction>,
    symbols: HashMap<SyntaxId, SymbolId>,
    namespace_references: HashMap<SyntaxId, ModuleId>,
    function_expressions: HashMap<SyntaxId, FunctionId>,
    named_types: HashMap<SyntaxId, TypeId>,
    nominal_patterns: HashMap<SyntaxId, TypeId>,
    type_parameters: HashMap<SyntaxId, TypeParameterId>,
    type_parameter_sized: HashMap<TypeParameterId, bool>,
    effect_parameters: HashSet<TypeParameterId>,
    type_parameter_declarations: HashMap<TypeParameterId, SyntaxId>,
    type_parameter_modules: HashMap<TypeParameterId, ModuleId>,
    type_declarations: HashMap<TypeId, TypeDeclaration>,
    type_names: HashMap<TypeId, String>,
    syntax_modules: HashMap<SyntaxId, ModuleId>,
    builtin_types: HashMap<TypeId, BuiltinType>,
    /// The inverse of `builtin_types`, for finding a builtin type's companion.
    builtin_type_ids: HashMap<BuiltinType, TypeId>,
    recursive_constructions: HashMap<TypeId, RecursiveConstruction>,
    intrinsic_functions: HashMap<SymbolId, IntrinsicFunction>,
    external_symbols: HashSet<SymbolId>,
    macro_calls: HashMap<SyntaxId, PrimitiveMacro>,
    macro_definitions: HashMap<SyntaxId, ResolvedMacro>,
    macro_invocations: HashMap<SyntaxId, ResolvedMacro>,
    macro_declarations: HashMap<MacroId, SyntaxId>,
    macro_modules: HashMap<MacroId, ModuleId>,
    quote_macros: HashMap<SyntaxId, MacroId>,
    constructors: HashMap<SymbolId, TypeId>,
    singleton_values: HashMap<SymbolId, TypeId>,
    type_modules: HashMap<TypeId, ModuleId>,
    traits: HashMap<TraitId, ResolvedTrait>,
    trait_methods: HashMap<TraitMethodId, staple_syntax::TraitMember>,
    trait_method_traits: HashMap<TraitMethodId, TraitId>,
    trait_references: HashMap<SyntaxId, TraitId>,
    associated_type_references: HashMap<SyntaxId, (TraitId, usize)>,
    trait_method_references: HashMap<SyntaxId, Vec<TraitMethodId>>,
    pipe_local_references: HashMap<SyntaxId, SymbolId>,
    trait_implementations: Vec<ResolvedTraitImplementation>,
    standard_traits: HashMap<String, TraitId>,
    /// The types `std.syntax` declares.
    standard_syntax_types: HashSet<TypeId>,
    /// `Unique`, `Shared`, `Gc` and `Buffer`, the standard library's handles
    /// to memory.
    standard_memory_handles: HashSet<TypeId>,
    checked_initialization_symbols: HashSet<SymbolId>,
    checked_initialization_reads: HashSet<SyntaxId>,
    mutable_symbols: HashSet<SymbolId>,
    signal_symbols: HashSet<SymbolId>,
    const_symbols: HashSet<SymbolId>,
    /// Symbols whose binding carries a `mut` marker in source, regardless of
    /// whether the resolver later treats that marker as ordinary mutable
    /// local storage. A `mut` function parameter is stripped from
    /// `mutable_symbols` (see the comment at its removal site) because it
    /// denotes a by-address write effect, not an ordinary mutable local -
    /// but it should still read and highlight as `mut` everywhere it's
    /// named, so this set is never pruned the way `mutable_symbols` is.
    mutable_annotations: HashSet<SymbolId>,
    function_parents: HashMap<FunctionId, Option<FunctionId>>,
    expression_function_owners: HashMap<SyntaxId, Option<FunctionId>>,
    caller_location_spans: HashMap<SyntaxId, Span>,
    ordinary_syntax_types: bool,
    symbol_owners: HashMap<SymbolId, Option<FunctionId>>,
    symbol_modules: HashMap<SymbolId, ModuleId>,
    symbol_declarations: HashMap<SymbolId, SyntaxId>,
    symbol_declaration_spans: HashMap<SymbolId, Span>,
    trait_modules: HashMap<TraitId, ModuleId>,
    import_definitions: HashMap<(SyntaxId, String), Vec<DefinitionId>>,
    visible_module_definitions: Vec<HashMap<String, Vec<DefinitionId>>>,
    exported_module_definitions: Vec<HashMap<String, Vec<DefinitionId>>>,
    compile_time_bindings: HashMap<SyntaxId, CompileTimeBindingInfo>,
    companion_members: HashMap<TypeId, HashMap<String, ResolvedCompanionMember>>,
    companion_type_for_module: HashMap<ModuleId, TypeId>,
    blanket_companion_members: HashMap<String, Vec<ResolvedBlanketMember>>,
    blanket_companion_references: HashMap<SyntaxId, (TypeId, Vec<SymbolId>)>,
    detached_companion_members: HashMap<String, Vec<ResolvedDetachedMember>>,
    binding_companion_targets: HashMap<SyntaxId, Type>,
    warning_facts: crate::warnings::WarningFacts,
}

#[derive(Debug, Clone, Copy)]
struct ResolvedCompanionMember {
    symbol: SymbolId,
    declaring_module: ModuleId,
    public: bool,
}

/// A member of a blanket `companion<T where Bound T> T` block, which belongs
/// to every type satisfying the block's bounds.
#[derive(Debug, Clone, Copy)]
struct ResolvedBlanketMember {
    symbol: SymbolId,
    declaring_module: ModuleId,
    public: bool,
    /// The member's own copy of the block's blanket parameter.
    parameter: Option<TypeParameterId>,
}

/// A `Type.member` reference awaiting the targets of detached companions.
#[derive(Debug, Clone)]
struct TypeMemberReference {
    span: Span,
    module: ModuleId,
    head: String,
    member: String,
}

/// A member of a detached companion block: one whose target is structural.
/// It belongs to its target by identity rather than through a namespace.
#[derive(Debug, Clone, Copy)]
struct ResolvedDetachedMember {
    symbol: SymbolId,
    declaring_module: ModuleId,
    public: bool,
}

impl ResolvedModule {
    pub fn syntax(&self) -> &Module {
        &self.program.module(self.program.entry()).syntax
    }

    pub fn program(&self) -> &Program {
        &self.program
    }

    pub fn functions(&self) -> &[ResolvedFunction] {
        &self.functions
    }

    /// Whether the function is the outermost stage of a `@track_caller`
    /// binding. Inner stages of a curried definition, closures and implicit
    /// thunks are never track-caller functions.
    pub fn is_track_caller(&self, function: FunctionId) -> bool {
        self.functions
            .binary_search_by_key(&function.0, |function| function.id.0)
            .is_ok_and(|index| self.functions[index].track_caller)
    }

    /// For a reference produced by macro expansion, the span of the outermost
    /// macro invocation that generated it. A reference to a `@track_caller`
    /// function reports the position of this span, like the `std.source`
    /// macros do, instead of the macro definition's own text. `None` for
    /// references written directly in source and for references that lie
    /// inside the outermost invocation (such as macro arguments).
    pub fn caller_location_span(&self, syntax_id: SyntaxId) -> Option<&Span> {
        self.caller_location_spans.get(&syntax_id)
    }

    /// Whether the syntax data types are checked as ordinary types, which is
    /// how macro code is checked.
    pub fn ordinary_syntax_types(&self) -> bool {
        self.ordinary_syntax_types
    }

    pub(crate) fn symbols_in_id_order(&self) -> Vec<ResolvedSymbolInfo> {
        let mut symbols = self
            .symbol_declarations
            .iter()
            .filter_map(|(id, declaration)| {
                Some(ResolvedSymbolInfo {
                    id: *id,
                    declaration: *declaration,
                    span: self.symbol_declaration_spans.get(id)?.clone(),
                    module: *self.symbol_modules.get(id)?,
                    owner: self.symbol_owners.get(id).copied().flatten(),
                    module_symbol: self.symbol_owners.get(id) == Some(&None),
                })
            })
            .collect::<Vec<_>>();
        symbols.sort_by_key(|symbol| symbol.id.0);
        symbols
    }

    pub(crate) fn types_in_id_order(&self) -> Vec<(TypeId, &TypeDeclaration)> {
        let mut types = self
            .type_declarations
            .iter()
            .map(|(id, declaration)| (*id, declaration))
            .collect::<Vec<_>>();
        types.sort_by_key(|(id, _)| id.0);
        types
    }

    pub(crate) fn traits_in_id_order(&self) -> Vec<(TraitId, &ResolvedTrait)> {
        let mut traits = self
            .traits
            .iter()
            .map(|(id, trait_)| (*id, trait_))
            .collect::<Vec<_>>();
        traits.sort_by_key(|(id, _)| id.0);
        traits
    }

    pub(crate) fn trait_methods_in_id_order(
        &self,
    ) -> Vec<(TraitMethodId, &staple_syntax::TraitMember)> {
        let mut methods = self
            .trait_methods
            .iter()
            .map(|(id, method)| (*id, method))
            .collect::<Vec<_>>();
        methods.sort_by_key(|(id, _)| id.0);
        methods
    }

    pub(crate) fn warning_facts(&self) -> &crate::warnings::WarningFacts {
        &self.warning_facts
    }

    /// The symbols that something refers to.
    pub(crate) fn referenced_symbols(&self) -> HashSet<SymbolId> {
        self.symbols
            .iter()
            .filter(|(syntax, symbol)| self.symbol_declarations.get(symbol) != Some(syntax))
            .map(|(_, symbol)| *symbol)
            .chain(self.pipe_local_references.values().copied())
            .chain(
                self.blanket_companion_references
                    .values()
                    .flat_map(|(_, symbols)| symbols.iter().copied()),
            )
            .collect()
    }

    pub fn symbol_for(&self, syntax_id: SyntaxId) -> Option<SymbolId> {
        self.symbols.get(&syntax_id).copied()
    }

    /// The module a segment of a qualified access chain refers to, e.g. the
    /// `std`/`io` segments of `std.io.println` or the `List` segment of
    /// `List.push` (where `List`'s companion block is registered as a
    /// module). Populated only for segments that are part of a chain that
    /// resolved as a qualified path, not for ordinary field access.
    pub fn namespace_for(&self, syntax_id: SyntaxId) -> Option<ModuleId> {
        self.namespace_references.get(&syntax_id).copied()
    }

    /// The type whose `companion { ... }` block a given module is, if any.
    pub fn companion_type_for_module(&self, module: ModuleId) -> Option<TypeId> {
        self.companion_type_for_module.get(&module).copied()
    }

    pub fn macro_definition_for(&self, syntax_id: SyntaxId) -> Option<&ResolvedMacro> {
        self.macro_definitions.get(&syntax_id)
    }

    pub fn macro_invocation_for(&self, syntax_id: SyntaxId) -> Option<&ResolvedMacro> {
        self.macro_invocations.get(&syntax_id)
    }

    pub fn compile_time_binding_for(&self, syntax_id: SyntaxId) -> Option<&CompileTimeBindingInfo> {
        self.compile_time_bindings.get(&syntax_id)
    }

    pub fn companion_member(
        &self,
        ty: TypeId,
        name: &str,
        accessing_module: Option<ModuleId>,
    ) -> Option<SymbolId> {
        let member = self.companion_members.get(&ty)?.get(name)?;
        (member.public || accessing_module == Some(member.declaring_module))
            .then_some(member.symbol)
    }

    /// The blanket companion members named `name` that are accessible from
    /// `accessing_module`, in declaration order. Each applies to the types
    /// satisfying its own bounds.
    pub fn blanket_companion_members_named(
        &self,
        name: &str,
        accessing_module: Option<ModuleId>,
    ) -> Vec<SymbolId> {
        self.blanket_companion_members
            .get(name)
            .into_iter()
            .flatten()
            .filter(|member| member.public || accessing_module == Some(member.declaring_module))
            .map(|member| member.symbol)
            .collect()
    }

    /// Every blanket companion member, by name, with its blanket parameter.
    pub fn blanket_companion_members(
        &self,
    ) -> impl Iterator<Item = (&str, SymbolId, Option<TypeParameterId>)> {
        self.blanket_companion_members
            .iter()
            .flat_map(|(name, members)| {
                members
                    .iter()
                    .map(move |member| (name.as_str(), member.symbol, member.parameter))
            })
    }

    /// The blanket parameter of `symbol`, if it is a blanket companion member.
    pub fn blanket_companion_parameter(&self, symbol: SymbolId) -> Option<TypeParameterId> {
        self.blanket_companion_members
            .values()
            .flatten()
            .find(|member| member.symbol == symbol)
            .and_then(|member| member.parameter)
    }

    /// The members named `name` of companions with a structural target that
    /// are accessible from `accessing_module`, in declaration order. Each
    /// applies to the types its target matches.
    pub fn structural_companion_members_named(
        &self,
        name: &str,
        accessing_module: Option<ModuleId>,
    ) -> Vec<SymbolId> {
        self.detached_companion_members
            .get(name)
            .into_iter()
            .flatten()
            .filter(|member| member.public || accessing_module == Some(member.declaring_module))
            .map(|member| member.symbol)
            .collect()
    }

    /// Every member of a companion with a structural target, by name.
    pub fn structural_companion_members(&self) -> impl Iterator<Item = (&str, SymbolId)> {
        self.detached_companion_members
            .iter()
            .flat_map(|(name, members)| {
                members
                    .iter()
                    .map(move |member| (name.as_str(), member.symbol))
            })
    }

    /// Whether `symbol` is a member of a companion with a structural target.
    pub fn is_structural_companion_member(&self, symbol: SymbolId) -> bool {
        self.detached_companion_members
            .values()
            .flatten()
            .any(|member| member.symbol == symbol)
    }

    /// The resolved target of the companion block declaring member `symbol`.
    pub fn companion_target_of(&self, symbol: SymbolId) -> Option<&Type> {
        self.binding_companion_targets
            .get(self.symbol_declarations.get(&symbol)?)
    }

    /// Every type's companion members, accessible or not.
    pub fn companion_member_entries(&self) -> Vec<(TypeId, &str, SymbolId)> {
        self.companion_members
            .iter()
            .flat_map(|(ty, members)| {
                members
                    .iter()
                    .map(move |(name, member)| (*ty, name.as_str(), member.symbol))
            })
            .collect()
    }

    pub fn symbol_declaration_span(&self, symbol: SymbolId) -> Option<&Span> {
        self.symbol_declaration_spans.get(&symbol)
    }

    /// For `Type.member` naming blanket companion members, the named type
    /// and the members of that name; the checker selects the one whose
    /// bounds `Type` satisfies.
    pub fn blanket_companion_reference(&self, syntax: SyntaxId) -> Option<(TypeId, &[SymbolId])> {
        self.blanket_companion_references
            .get(&syntax)
            .map(|(ty, symbols)| (*ty, symbols.as_slice()))
    }

    pub fn companion_members(
        &self,
        ty: TypeId,
        accessing_module: Option<ModuleId>,
    ) -> Vec<(&str, SymbolId)> {
        self.companion_members
            .get(&ty)
            .into_iter()
            .flat_map(|members| members.iter())
            .filter_map(|(name, member)| {
                (member.public || accessing_module == Some(member.declaring_module))
                    .then_some((name.as_str(), member.symbol))
            })
            .collect()
    }

    pub fn macro_for(&self, id: MacroId) -> Option<&ResolvedMacro> {
        self.macro_declarations
            .get(&id)
            .and_then(|syntax| self.macro_definitions.get(syntax))
    }

    pub fn definitions_for(&self, syntax_id: SyntaxId) -> Vec<DefinitionId> {
        let mut definitions = Vec::new();
        if let Some(symbol) = self.symbol_for(syntax_id) {
            if let Some(ty) = self
                .constructor_type(symbol)
                .or_else(|| self.singleton_type(symbol))
            {
                definitions.push(DefinitionId::Type(ty));
            } else {
                definitions.push(DefinitionId::Symbol(symbol));
            }
        }
        if let Some(ty) = self
            .type_for(syntax_id)
            .or_else(|| self.type_for_pattern(syntax_id))
        {
            definitions.push(DefinitionId::Type(ty));
        }
        if let Some(parameter) = self.type_parameter_for(syntax_id) {
            definitions.push(DefinitionId::TypeParameter(parameter));
        }
        if let Some(trait_id) = self.trait_for(syntax_id) {
            definitions.push(DefinitionId::Trait(trait_id));
        }
        definitions.extend(
            self.trait_methods_for_expression(syntax_id)
                .iter()
                .copied()
                .map(DefinitionId::TraitMethod),
        );
        for (id, declaration) in &self.type_declarations {
            if declaration.syntax.id == syntax_id {
                definitions.push(DefinitionId::Type(*id));
            }
        }
        for (id, resolved_trait) in &self.traits {
            if resolved_trait.declaration.syntax.id == syntax_id {
                definitions.push(DefinitionId::Trait(*id));
            }
        }
        for (id, member) in &self.trait_methods {
            if member.syntax.id == syntax_id {
                definitions.push(DefinitionId::TraitMethod(*id));
            }
        }
        for (id, declaration) in &self.macro_declarations {
            if *declaration == syntax_id {
                definitions.push(DefinitionId::Macro(*id));
            }
        }
        if let Some(info) = self.compile_time_binding_for(syntax_id) {
            definitions.push(
                info.definition
                    .unwrap_or(DefinitionId::CompileTime(info.declaration)),
            );
        }
        if let Some(id) = self.quote_macros.get(&syntax_id) {
            definitions.push(DefinitionId::Macro(*id));
        }
        let mut seen = HashSet::new();
        definitions.retain(|definition| seen.insert(*definition));
        definitions
    }

    pub fn import_definitions(&self, syntax: SyntaxId, name: &str) -> &[DefinitionId] {
        self.import_definitions
            .get(&(syntax, name.to_owned()))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn visible_definitions(
        &self,
        module: ModuleId,
    ) -> Option<&HashMap<String, Vec<DefinitionId>>> {
        self.visible_module_definitions.get(module.0)
    }

    pub fn exported_definitions(
        &self,
        module: ModuleId,
    ) -> Option<&HashMap<String, Vec<DefinitionId>>> {
        self.exported_module_definitions.get(module.0)
    }

    pub fn trait_methods(&self, trait_id: TraitId) -> Vec<TraitMethodId> {
        self.trait_method_traits
            .iter()
            .filter_map(|(method, owner)| (*owner == trait_id).then_some(*method))
            .collect()
    }

    pub fn declaration_syntax(&self, definition: DefinitionId) -> Option<SyntaxId> {
        match definition {
            DefinitionId::Symbol(symbol) => self.symbol_declarations.get(&symbol).copied(),
            DefinitionId::Type(id) => self.type_declarations.get(&id).map(|value| value.syntax.id),
            DefinitionId::TypeParameter(id) => self.type_parameter_declarations.get(&id).copied(),
            DefinitionId::Trait(id) => self
                .traits
                .get(&id)
                .map(|value| value.declaration.syntax.id),
            DefinitionId::TraitMethod(id) => {
                self.trait_methods.get(&id).map(|value| value.syntax.id)
            }
            DefinitionId::Macro(id) => self.macro_declarations.get(&id).copied(),
            DefinitionId::Module(id) => self.program.modules().iter().find_map(|module| {
                module.syntax.items.iter().find_map(|item| {
                    let Item::Submodule(submodule) = item else {
                        return None;
                    };
                    (self.program.child_module(submodule.syntax.id) == Some(id))
                        .then_some(submodule.syntax.id)
                })
            }),
            DefinitionId::CompileTime(syntax) => Some(syntax),
        }
    }

    pub fn definition_module(&self, definition: DefinitionId) -> Option<ModuleId> {
        match definition {
            DefinitionId::Symbol(symbol) => self.symbol_module(symbol),
            DefinitionId::Type(id) => self.type_modules.get(&id).copied(),
            DefinitionId::TypeParameter(id) => self.type_parameter_modules.get(&id).copied(),
            DefinitionId::Trait(id) => self.trait_modules.get(&id).copied(),
            DefinitionId::TraitMethod(id) => self
                .trait_for_method(id)
                .and_then(|trait_id| self.trait_modules.get(&trait_id).copied()),
            DefinitionId::Macro(id) => self.macro_modules.get(&id).copied(),
            DefinitionId::Module(id) => Some(id),
            DefinitionId::CompileTime(syntax) => self
                .compile_time_bindings
                .get(&syntax)
                .map(|info| info.module),
        }
    }

    pub fn function_for(&self, syntax_id: SyntaxId) -> Option<FunctionId> {
        self.function_expressions.get(&syntax_id).copied()
    }

    pub fn type_for(&self, syntax_id: SyntaxId) -> Option<TypeId> {
        self.named_types.get(&syntax_id).copied()
    }

    /// The type whose companion items apply to `ty`: `ty` itself, or for an
    /// alias the nominal type at the head of its underlying type. Aliases
    /// are transparent, so they never own companion items themselves.
    pub fn companion_owner(&self, ty: TypeId) -> Option<TypeId> {
        fn head(module: &ResolvedModule, ty: &Type) -> Option<TypeId> {
            match ty {
                Type::Named(named) => module.type_for(named.syntax.id),
                Type::Application(application) => head(module, &application.callee),
                Type::EffectApplication(application) => head(module, &application.callee),
                _ => None,
            }
        }
        let mut current = ty;
        let mut seen = HashSet::new();
        while self.type_declarations.get(&current)?.kind()
            == staple_syntax::TypeDeclarationKind::Alias
        {
            if !seen.insert(current) {
                return None;
            }
            current = head(self, self.type_declarations[&current].underlying()?)?;
        }
        Some(current)
    }

    pub fn type_for_pattern(&self, syntax_id: SyntaxId) -> Option<TypeId> {
        self.nominal_patterns.get(&syntax_id).copied()
    }

    pub fn representation_visible_from(&self, id: TypeId, module: ModuleId) -> bool {
        let declaration = &self.type_declarations[&id];
        let visibility = if declaration.kind() == staple_syntax::TypeDeclarationKind::Singleton {
            declaration.visibility
        } else {
            declaration.representation_visibility()
        };
        if visibility == Visibility::Public {
            return true;
        }
        let Some(defining_module) = self.type_modules.get(&id).copied() else {
            return false;
        };
        if visibility == Visibility::Package
            && self
                .program
                .package_of(defining_module)
                .zip(self.program.package_of(module))
                .is_some_and(|(left, right)| left == right)
        {
            return true;
        }
        let mut current = Some(module);
        while let Some(candidate) = current {
            if candidate == defining_module {
                return true;
            }
            current = self.program.parent_module(candidate);
        }
        false
    }

    pub fn type_parameter_for(&self, syntax_id: SyntaxId) -> Option<TypeParameterId> {
        self.type_parameters.get(&syntax_id).copied()
    }

    pub fn type_parameter_is_sized(&self, id: TypeParameterId) -> bool {
        self.type_parameter_sized.get(&id).copied().unwrap_or(true)
    }
    pub fn is_effect_parameter(&self, id: TypeParameterId) -> bool {
        self.effect_parameters.contains(&id)
    }

    pub fn type_declarations(&self) -> &HashMap<TypeId, TypeDeclaration> {
        &self.type_declarations
    }

    pub fn type_name(&self, id: TypeId) -> Option<&str> {
        self.type_names.get(&id).map(String::as_str)
    }

    pub fn module_for_syntax(&self, syntax_id: SyntaxId) -> Option<ModuleId> {
        self.syntax_modules.get(&syntax_id).copied()
    }

    pub fn builtin_type(&self, id: TypeId) -> Option<BuiltinType> {
        self.builtin_types.get(&id).copied()
    }

    /// The declaration of a compiler-provided type, when the standard library
    /// declares it.
    pub fn type_for_builtin(&self, builtin: BuiltinType) -> Option<TypeId> {
        self.builtin_type_ids.get(&builtin).copied()
    }

    pub fn recursive_construction(&self, id: TypeId) -> Option<RecursiveConstruction> {
        self.recursive_constructions.get(&id).copied()
    }

    pub fn intrinsic_function(&self, symbol: SymbolId) -> Option<IntrinsicFunction> {
        self.intrinsic_functions.get(&symbol).copied()
    }

    pub fn intrinsic_functions(&self) -> &HashMap<SymbolId, IntrinsicFunction> {
        &self.intrinsic_functions
    }

    pub fn is_external_symbol(&self, symbol: SymbolId) -> bool {
        self.external_symbols.contains(&symbol)
    }

    pub fn primitive_macro_for(&self, syntax: SyntaxId) -> Option<PrimitiveMacro> {
        self.macro_calls.get(&syntax).copied()
    }

    pub fn constructor_type(&self, symbol: SymbolId) -> Option<TypeId> {
        self.constructors.get(&symbol).copied()
    }

    pub fn constructors(&self) -> &HashMap<SymbolId, TypeId> {
        &self.constructors
    }

    pub fn singleton_type(&self, symbol: SymbolId) -> Option<TypeId> {
        self.singleton_values.get(&symbol).copied()
    }

    pub fn singleton_values(&self) -> &HashMap<SymbolId, TypeId> {
        &self.singleton_values
    }

    pub fn traits(&self) -> &HashMap<TraitId, ResolvedTrait> {
        &self.traits
    }

    pub fn trait_method(&self, id: TraitMethodId) -> Option<&staple_syntax::TraitMember> {
        self.trait_methods.get(&id)
    }

    /// Whether the trait member is `@track_caller`: every call to it passes
    /// the caller location to the selected implementation or default.
    pub fn is_track_caller_method(&self, id: TraitMethodId) -> bool {
        self.trait_methods
            .get(&id)
            .is_some_and(|member| member.track_caller)
    }

    pub fn trait_for_method(&self, id: TraitMethodId) -> Option<TraitId> {
        self.trait_method_traits.get(&id).copied()
    }

    /// The trait and associated-type index named by a `Trait.Name` projection.
    pub fn associated_type_for(&self, syntax: SyntaxId) -> Option<(TraitId, usize)> {
        self.associated_type_references.get(&syntax).copied()
    }

    pub fn trait_for(&self, syntax: SyntaxId) -> Option<TraitId> {
        self.trait_references.get(&syntax).copied()
    }

    /// The lexically visible value a bare `|> name` stage may also select.
    pub fn pipe_local_for_expression(&self, syntax: SyntaxId) -> Option<SymbolId> {
        self.pipe_local_references.get(&syntax).copied()
    }

    pub fn trait_methods_for_expression(&self, syntax: SyntaxId) -> &[TraitMethodId] {
        self.trait_method_references
            .get(&syntax)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn trait_implementations(&self) -> &[ResolvedTraitImplementation] {
        &self.trait_implementations
    }

    pub fn standard_trait(&self, name: &str) -> Option<TraitId> {
        self.standard_traits.get(name).copied()
    }

    /// Whether `std.syntax` declares the type `id`.
    pub fn is_standard_syntax_type(&self, id: TypeId) -> bool {
        self.standard_syntax_types.contains(&id)
    }

    /// Whether `id` is `Unique`, `Shared`, `Gc` or `Buffer`.
    pub fn is_standard_memory_handle(&self, id: TypeId) -> bool {
        self.standard_memory_handles.contains(&id)
    }

    pub fn requires_initialization_state(&self, symbol: SymbolId) -> bool {
        self.checked_initialization_symbols.contains(&symbol)
    }

    pub fn requires_initialization_check(&self, syntax: SyntaxId) -> bool {
        self.checked_initialization_reads.contains(&syntax)
    }

    pub fn is_mutable_symbol(&self, symbol: SymbolId) -> bool {
        self.mutable_symbols.contains(&symbol)
    }

    pub fn is_signal_symbol(&self, symbol: SymbolId) -> bool {
        self.signal_symbols.contains(&symbol)
    }

    pub fn is_const_symbol(&self, symbol: SymbolId) -> bool {
        self.const_symbols.contains(&symbol)
    }

    /// Whether `symbol`'s binding carries a `mut` marker in source. Unlike
    /// [`is_mutable_symbol`](Self::is_mutable_symbol), this stays true for a
    /// `mut` function parameter even though that marker denotes a by-address
    /// write effect rather than ordinary mutable local storage - it's meant
    /// for callers that only care how the binding reads in source (e.g.
    /// hover text, highlighting), not how it's compiled.
    pub fn has_mutable_annotation(&self, symbol: SymbolId) -> bool {
        self.mutable_annotations.contains(&symbol)
    }

    pub fn is_module_symbol(&self, symbol: SymbolId) -> bool {
        self.symbol_owners.get(&symbol) == Some(&None)
    }

    pub fn is_top_level_symbol(&self, symbol: SymbolId) -> bool {
        fn pattern_contains(module: &ResolvedModule, pattern: &Pattern, symbol: SymbolId) -> bool {
            match pattern {
                Pattern::Binding(value) => module.symbol_for(value.syntax.id) == Some(symbol),
                Pattern::At(value) => {
                    module.symbol_for(value.binding.syntax.id) == Some(symbol)
                        || pattern_contains(module, &value.pattern, symbol)
                }
                Pattern::Product(value) => value
                    .elements
                    .iter()
                    .any(|element| pattern_contains(module, element, symbol)),
                Pattern::Nominal(value) => pattern_contains(module, &value.argument, symbol),
                Pattern::Wildcard(_)
                | Pattern::StringLiteral(_)
                | Pattern::CharLiteral(_)
                | Pattern::Splice(_) => false,
            }
        }
        self.program.modules().iter().any(|source| {
            source.syntax.items.iter().any(|item| match item {
                Item::Binding(value) => self.symbol_for(value.syntax.id) == Some(symbol),
                Item::ExternBlock(block) => block
                    .bindings
                    .iter()
                    .any(|binding| self.symbol_for(binding.syntax.id) == Some(symbol)),
                Item::PatternBinding(value) => pattern_contains(self, &value.pattern, symbol),
                _ => false,
            })
        })
    }

    pub(crate) fn expression_function_owner(&self, syntax: SyntaxId) -> Option<FunctionId> {
        self.expression_function_owners
            .get(&syntax)
            .copied()
            .flatten()
    }

    pub(crate) fn function_parent(&self, function: FunctionId) -> Option<FunctionId> {
        self.function_parents.get(&function).copied().flatten()
    }

    pub(crate) fn symbol_owner(&self, symbol: SymbolId) -> Option<FunctionId> {
        self.symbol_owners.get(&symbol).copied().flatten()
    }

    pub(crate) fn function_for_symbol(&self, symbol: SymbolId) -> Option<FunctionId> {
        self.functions.iter().find_map(|function| {
            function
                .binding_syntax
                .and_then(|syntax| (self.symbol_for(syntax) == Some(symbol)).then_some(function.id))
        })
    }

    pub fn has_mutable_storage(&self, symbol: SymbolId) -> bool {
        self.is_mutable_symbol(symbol) || self.is_signal_symbol(symbol)
    }

    pub fn symbol_module(&self, symbol: SymbolId) -> Option<ModuleId> {
        self.symbol_modules.get(&symbol).copied()
    }
}

#[derive(Clone, Default)]
struct Interface {
    values: HashMap<String, SymbolId>,
    types: HashMap<String, TypeId>,
    macros: HashMap<String, Vec<MacroId>>,
    traits: HashMap<String, TraitId>,
    namespaces: HashMap<String, ModuleId>,
}

/// Adds `other`'s items to `into`, keeping `into`'s on a name both define.
fn merge_interface(into: &mut Interface, other: &Interface) {
    for (name, symbol) in &other.values {
        into.values.entry(name.clone()).or_insert(*symbol);
    }
    for (name, ty) in &other.types {
        into.types.entry(name.clone()).or_insert(*ty);
    }
    for (name, macros) in &other.macros {
        let into = into.macros.entry(name.clone()).or_default();
        for id in macros {
            if !into.contains(id) {
                into.push(*id);
            }
        }
    }
    for (name, id) in &other.traits {
        into.traits.entry(name.clone()).or_insert(*id);
    }
    for (name, module) in &other.namespaces {
        into.namespaces.entry(name.clone()).or_insert(*module);
    }
}

fn add_private_candidate(candidates: &mut HashMap<String, Vec<String>>, name: &str, module: &str) {
    let modules = candidates.entry(name.to_owned()).or_default();
    if !modules.iter().any(|candidate| candidate == module) {
        modules.push(module.to_owned());
    }
}

fn unknown_item_message(
    kind: &str,
    name: &str,
    candidates: &HashMap<String, Vec<String>>,
) -> String {
    let base = format!("unknown {kind} `{name}`");
    let Some(modules) = candidates.get(name) else {
        return base;
    };
    if let [module] = modules.as_slice() {
        format!("{base}; `{name}` exists in module `{module}`, but it is private")
    } else {
        let modules = modules
            .iter()
            .map(|module| format!("`{module}`"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{base}; private items named `{name}` exist in modules {modules}")
    }
}

fn item_uses_package_visibility(item: &Item) -> bool {
    let is_package = |visibility| visibility == Visibility::Package;
    match item {
        Item::ExternBlock(item) => {
            is_package(item.visibility)
                || item
                    .bindings
                    .iter()
                    .any(|binding| is_package(binding.visibility))
        }
        Item::TypeDeclaration(item) => {
            is_package(item.visibility) || is_package(item.representation_visibility())
        }
        Item::MacroDeclaration(item) => is_package(item.visibility),
        Item::TraitDeclaration(item) => is_package(item.visibility),
        Item::Binding(item) => is_package(item.visibility),
        Item::Submodule(item) => is_package(item.visibility),
        Item::UseDeclaration(item) => is_package(item.visibility),
        Item::Modified(item) => item_uses_package_visibility(&item.item),
        Item::VisibilitySplice(item) => item_uses_package_visibility(&item.item),
        Item::VisibilityMacroInvocation(item) => {
            item.visibility.kind == staple_syntax::VisibilityKind::Package
        }
        _ => false,
    }
}

fn extend_interface(exported: &mut Interface, imported: &Interface) -> bool {
    let mut changed = false;
    for name in imported.values.keys() {
        changed |= export_interface_item(exported, imported, name, name);
    }
    for name in imported.types.keys() {
        changed |= export_interface_item(exported, imported, name, name);
    }
    for name in imported.macros.keys() {
        changed |= export_interface_item(exported, imported, name, name);
    }
    for name in imported.traits.keys() {
        changed |= export_interface_item(exported, imported, name, name);
    }
    for name in imported.namespaces.keys() {
        changed |= export_interface_item(exported, imported, name, name);
    }
    changed
}

fn export_interface_item(
    exported: &mut Interface,
    imported: &Interface,
    item: &str,
    alias: &str,
) -> bool {
    let mut changed = false;
    if let Some(symbol) = imported.values.get(item) {
        changed |= exported.values.insert(alias.to_owned(), *symbol).is_none();
    }
    if let Some(ty) = imported.types.get(item) {
        changed |= exported.types.insert(alias.to_owned(), *ty).is_none();
    }
    if let Some(macro_ids) = imported.macros.get(item) {
        changed |= exported
            .macros
            .insert(alias.to_owned(), macro_ids.clone())
            .is_none();
    }
    if let Some(trait_id) = imported.traits.get(item) {
        changed |= exported
            .traits
            .insert(alias.to_owned(), *trait_id)
            .is_none();
    }
    if let Some(module) = imported.namespaces.get(item) {
        changed |= exported
            .namespaces
            .insert(alias.to_owned(), *module)
            .is_none();
    }
    changed
}

fn reexport_declaration(
    program: &Program,
    declaration: &UseDeclaration,
    interfaces: &[Interface],
    exported: &mut Interface,
    is_type_value: &dyn Fn(SymbolId) -> bool,
) -> bool {
    let Some(imported_module) = program.imported_module(declaration.syntax.id) else {
        return false;
    };
    let imported = &interfaces[imported_module.0];
    match &declaration.kind {
        UseKind::Dotted => {
            let Some(candidates) = program.dotted_import(declaration.syntax.id) else {
                return false;
            };
            let Some(item_module) = candidates.item_module else {
                return false;
            };
            let item = declaration
                .path
                .last()
                .expect("dotted import has a final component");
            let imported = &interfaces[item_module.0];
            if let Some(namespace) = candidates.namespace {
                let different_namespace = imported
                    .namespaces
                    .get(item)
                    .is_some_and(|module| *module != namespace);
                let compatible_item =
                    imported.types.contains_key(item) || imported.traits.contains_key(item);
                // A type's own constructor or singleton value travels with
                // the type rather than competing with its namespace.
                let value_conflicts = imported.values.get(item).is_some_and(|symbol| {
                    !(imported.types.contains_key(item) && is_type_value(*symbol))
                });
                let conflicts =
                    value_conflicts || imported.macros.contains_key(item) || different_namespace;
                if compatible_item && !conflicts {
                    return export_interface_item(exported, imported, item, item)
                        | exported
                            .namespaces
                            .insert(item.clone(), namespace)
                            .is_none();
                }
                false
            } else {
                export_interface_item(exported, imported, item, item)
            }
        }
        UseKind::Namespace => false,
        UseKind::Glob => extend_interface(exported, imported),
        UseKind::Selected(names) => names.iter().fold(false, |changed, import| {
            export_interface_item(exported, imported, &import.name, import.alias()) | changed
        }),
        UseKind::Renamed { item, alias } => export_interface_item(exported, imported, item, alias),
    }
}

#[derive(Default)]
pub struct NameResolver {
    resource_symbols: HashMap<SymbolId, Type>,
    scopes: Vec<HashMap<String, SymbolId>>,
    shadowable: Vec<HashMap<String, bool>>,
    namespaces: Vec<HashMap<String, ModuleId>>,
    submodule_ids: HashMap<SyntaxId, ModuleId>,
    block_types: Vec<HashMap<String, TypeId>>,
    type_ids_by_syntax: HashMap<SyntaxId, TypeId>,
    imported_module_ids: HashMap<SyntaxId, ModuleId>,
    resolved_use_kinds: HashMap<SyntaxId, UseKind>,
    additional_imported_namespaces: HashMap<SyntaxId, ModuleId>,
    module_parents: HashMap<ModuleId, ModuleId>,
    imported_types: Vec<HashMap<String, TypeId>>,
    imported_macros: Vec<HashMap<String, Vec<MacroId>>>,
    imported_traits: Vec<HashMap<String, TraitId>>,
    private_glob_values: HashMap<String, Vec<String>>,
    private_glob_types: HashMap<String, Vec<String>>,
    private_glob_traits: HashMap<String, Vec<String>>,
    visible_trait_methods: HashMap<String, Vec<TraitMethodId>>,
    type_parameter_scopes: Vec<HashMap<String, TypeParameterId>>,
    annotation_parameter_hints: Vec<Vec<(String, Option<String>)>>,
    prelude_values: HashMap<String, SymbolId>,
    prelude_types: HashMap<String, TypeId>,
    prelude_macros: HashMap<String, Vec<MacroId>>,
    prelude_traits: HashMap<String, TraitId>,
    prelude_namespaces: HashMap<String, ModuleId>,
    /// The standard `Index` and `MutateIndex` traits, kept apart from
    /// `prelude_traits` so a local item that shadows one of those names does
    /// not change how the index sugar's methods are recognized.
    standard_index_traits: Vec<TraitId>,
    symbols: HashMap<SyntaxId, SymbolId>,
    namespace_references: HashMap<SyntaxId, ModuleId>,
    function_expressions: HashMap<SyntaxId, FunctionId>,
    symbol_owners: HashMap<SymbolId, Option<FunctionId>>,
    function_parents: HashMap<FunctionId, Option<FunctionId>>,
    expression_function_owners: HashMap<SyntaxId, Option<FunctionId>>,
    function_captures: HashMap<FunctionId, Vec<SymbolId>>,
    warning_facts: crate::warnings::WarningFacts,
    /// Module-level bindings marked `@track_caller`.
    track_caller_bindings: HashSet<SyntaxId>,
    /// `let` bindings. A function bound by one takes omitted parameter
    /// markers from the binding's annotation.
    let_bindings: HashSet<SyntaxId>,
    /// Set while resolving the curried body of a function that may omit
    /// markers, so that stage may too.
    curried_markers_from_annotation: bool,
    /// Functions that are the outermost stage of a `@track_caller` binding.
    track_caller_functions: HashSet<FunctionId>,
    function_stack: Vec<FunctionId>,
    /// The `function_stack` depth at each open `coro` body.
    coro_function_depths: Vec<usize>,
    loop_depth: usize,
    builtin_types: HashMap<TypeId, BuiltinType>,
    recursive_constructions: HashMap<TypeId, RecursiveConstruction>,
    intrinsic_functions: HashMap<SymbolId, IntrinsicFunction>,
    primitive_macros: HashMap<MacroId, PrimitiveMacro>,
    macro_calls: HashMap<SyntaxId, PrimitiveMacro>,
    macro_declarations: HashMap<MacroId, SyntaxId>,
    macro_modules: HashMap<MacroId, ModuleId>,
    quote_macros: HashMap<SyntaxId, MacroId>,
    constructors: HashMap<SymbolId, TypeId>,
    singleton_values: HashMap<SymbolId, TypeId>,
    nominal_patterns: HashMap<SyntaxId, TypeId>,
    type_modules: HashMap<TypeId, ModuleId>,
    type_constructor_symbols: HashMap<TypeId, SymbolId>,
    functions: Vec<ResolvedFunction>,
    named_types: HashMap<SyntaxId, TypeId>,
    type_parameters: HashMap<SyntaxId, TypeParameterId>,
    type_parameter_sized: HashMap<TypeParameterId, bool>,
    effect_parameters: HashSet<TypeParameterId>,
    type_parameter_declarations: HashMap<TypeParameterId, SyntaxId>,
    type_parameter_modules: HashMap<TypeParameterId, ModuleId>,
    type_declarations: HashMap<TypeId, TypeDeclaration>,
    type_names: HashMap<TypeId, String>,
    traits: HashMap<TraitId, ResolvedTrait>,
    trait_methods: HashMap<TraitMethodId, staple_syntax::TraitMember>,
    trait_method_traits: HashMap<TraitMethodId, TraitId>,
    trait_member_ids: HashMap<(TraitId, String), TraitMethodId>,
    trait_modules: HashMap<TraitId, ModuleId>,
    trait_references: HashMap<SyntaxId, TraitId>,
    associated_type_references: HashMap<SyntaxId, (TraitId, usize)>,
    trait_method_references: HashMap<SyntaxId, Vec<TraitMethodId>>,
    pipe_local_references: HashMap<SyntaxId, SymbolId>,
    blanket_companion_members: HashMap<String, Vec<ResolvedBlanketMember>>,
    blanket_companion_references: HashMap<SyntaxId, (TypeId, Vec<SymbolId>)>,
    detached_companion_members: HashMap<String, Vec<ResolvedDetachedMember>>,
    /// `Type.member` references that may name a detached companion member,
    /// settled once every detached block's target is resolved.
    type_member_references: HashMap<SyntaxId, TypeMemberReference>,
    /// The module declaring each companion block, whose access the block's
    /// body shares.
    companion_parents: HashMap<ModuleId, ModuleId>,
    /// The companion blocks of each type namespace.
    namespace_blocks: HashMap<ModuleId, Vec<ModuleId>>,
    /// Every type namespace module.
    type_namespaces: HashSet<ModuleId>,
    /// The resolved target of each detached companion block without members.
    memberless_companion_targets: HashMap<ModuleId, Type>,
    trait_implementations: Vec<ResolvedTraitImplementation>,
    syntax_modules: HashMap<SyntaxId, ModuleId>,
    mutable_symbols: HashSet<SymbolId>,
    signal_symbols: HashSet<SymbolId>,
    const_symbols: HashSet<SymbolId>,
    mutable_annotations: HashSet<SymbolId>,
    symbol_modules: HashMap<SymbolId, ModuleId>,
    import_definitions: HashMap<(SyntaxId, String), Vec<DefinitionId>>,
    visible_module_definitions: Vec<HashMap<String, Vec<DefinitionId>>>,
    interfaces: Vec<Interface>,
    package_interfaces: Vec<Interface>,
    module_packages: Vec<Option<staple_project::PackageId>>,
    /// Stable per-module symbol-mangling prefix, indexed by `ModuleId.0`.
    /// See [`Program::mangled_module_prefix`].
    module_symbol_prefixes: Vec<String>,
    declared_symbols: HashMap<SyntaxId, SymbolId>,
    symbol_declarations: HashMap<SymbolId, SyntaxId>,
    symbol_declaration_spans: HashMap<SymbolId, Span>,
    module_values: Vec<HashMap<String, SymbolId>>,
    definition_context_values: Vec<HashMap<String, SymbolId>>,
    definition_context_types: Vec<HashMap<String, TypeId>>,
    /// The traits each module's own body sees, for resolving a trait name
    /// that macro-generated syntax carries from its defining module.
    definition_context_traits: Vec<HashMap<String, TraitId>>,
    definition_context_namespaces: Vec<HashMap<String, ModuleId>>,
    binding_companion_targets: HashMap<SyntaxId, Type>,
    /// The scope layers beneath the current module's own: one for a
    /// `companion` block, holding what its defining module sees.
    inherited_layers: usize,
    /// The representation product of the `wrap`/`from` declaration being
    /// resolved and the products nested in its fields: the only products
    /// whose fields may declare defaults.
    field_default_products: HashSet<SyntaxId>,
    binding_type_parameters: HashMap<SyntaxId, Vec<TypeParameterPattern>>,
    binding_trait_bounds: HashMap<SyntaxId, Vec<staple_syntax::TraitBound>>,
    binding_subtype_bounds: HashMap<SyntaxId, Vec<staple_syntax::SubtypeBound>>,
    binding_equality_bounds: HashMap<SyntaxId, Vec<staple_syntax::EqualityBound>>,
    declared_types: Vec<HashMap<String, TypeId>>,
    declared_macros: Vec<HashMap<String, Vec<MacroId>>>,
    declared_traits: Vec<HashMap<String, TraitId>>,
    diagnostics: Vec<Diagnostic>,
    next_symbol_id: usize,
    next_function_id: usize,
    next_macro_id: usize,
    next_trait_id: usize,
    next_trait_method_id: usize,
    next_type_parameter_id: usize,
    next_syntax_id: usize,
    current_module: ModuleId,
    multiple_modules: bool,
    standard_library_core: Option<ModuleId>,
    standard_library_ops: Option<ModuleId>,
    standard_library_cmp: Option<ModuleId>,
    /// The standard modules whose traits desugared operator syntax names.
    standard_library_operator_modules: Vec<ModuleId>,
    standard_library_prelude: Option<ModuleId>,
    standard_library_syntax: Option<ModuleId>,
    /// Imports of these names are accepted without binding anything: they
    /// exist only while macros expand.
    compile_time_items: HashSet<(ModuleId, String)>,
    standard_library_cinterop: Option<ModuleId>,
    standard_library_io: Option<ModuleId>,
    /// Set for a program whose macros are already expanded, with the next free
    /// syntax identity.
    pre_expanded: Option<usize>,
    /// Whether the syntax data types are checked as ordinary types.
    ordinary_syntax_types: bool,
    /// Where macro libraries are built, when this resolver starts a backend.
    macro_build: Option<crate::macro_build::MacroBuildConfig>,
}

impl NameResolver {
    /// A resolver that runs macro calls through the installed backend, or
    /// else through a backend of its own.
    pub fn new() -> Self {
        Self::default()
    }

    /// Where a backend this resolver starts finds its server and caches its
    /// libraries. Without it,
    /// [`MacroBuildConfig::for_embedding`](crate::macro_build::MacroBuildConfig::for_embedding).
    pub fn with_macro_build(mut self, config: crate::macro_build::MacroBuildConfig) -> Self {
        self.macro_build = Some(config);
        self
    }

    /// A resolver for a program that macro expansion has already run over.
    /// Resolves a program whose macros have already been expanded (such as a
    /// closure check program), skipping macro expansion and treating
    /// `std.syntax` types as ordinary types.
    pub fn pre_expanded(next_syntax_id: usize) -> Self {
        Self {
            pre_expanded: Some(next_syntax_id),
            ..Self::default()
        }
    }

    pub fn resolve(self, module: &Module) -> Result<ResolvedModule, Vec<Diagnostic>> {
        self.resolve_program(Program::single(module.clone()))
    }

    /// Resolves on a dedicated thread with a generous stack size: this is a
    /// deep recursive-descent walk over the whole program (standard library
    /// included), and some callers (notably test harnesses) run on threads
    /// with a smaller default stack than a typical `main` thread provides.
    pub fn resolve_program(self, program: Program) -> Result<ResolvedModule, Vec<Diagnostic>> {
        self.resolve_on_thread(program, false)
            .expect("name resolution should not panic")
            .map(|(resolved, _)| resolved)
    }

    /// Resolves `program` past its errors, for tooling that wants semantic
    /// facts about code that does not compile. The diagnostics are the ones
    /// [`Self::resolve_program`] reports; errors that only follow from them
    /// are not repeated. Returns no module if recovery fails, in which case
    /// the diagnostics come from a fail-fast resolution.
    pub fn resolve_program_recovering(
        self,
        program: Program,
    ) -> (Option<ResolvedModule>, Vec<Diagnostic>) {
        let fallback = program.clone();
        // The program is what it was, so retrying must not expand it again.
        let pre_expanded = self.pre_expanded;
        let macro_build = self.macro_build.clone();
        let retry = crate::macro_expand::compiled_call::retry_backend();
        let resolved = self.resolve_on_thread(program, true).or_else(|_| {
            if retry.is_some() {
                crate::macro_expand::compiled_call::restore_backend(retry);
            }
            Self {
                pre_expanded,
                macro_build,
                ..Self::default()
            }
            .resolve_on_thread(fallback, false)
        });
        match resolved {
            Ok(Ok((resolved, diagnostics))) => (Some(resolved), diagnostics),
            Ok(Err(diagnostics)) => (None, diagnostics),
            Err(_) => (None, Vec::new()),
        }
    }

    fn resolve_on_thread(
        self,
        program: Program,
        recovering: bool,
    ) -> std::thread::Result<RecoveredResolution> {
        let backend = crate::macro_expand::compiled_call::take_backend();
        // With no backend installed, one is started for this resolution
        // alone. A program whose macros are expanded needs none.
        let own_backend = if backend.is_none() && self.pre_expanded.is_none() {
            let config = match self.macro_build.clone() {
                Some(config) => Ok(config),
                None => crate::macro_build::MacroBuildConfig::for_embedding(),
            };
            match config.and_then(crate::macro_build::CompiledMacroBackend::new) {
                Ok(backend) => Some(backend),
                Err(message) => {
                    crate::macro_expand::compiled_call::restore_backend(backend);
                    return Ok(Err(vec![Diagnostic::new(Span::Compiler, message)]));
                }
            }
        } else {
            None
        };
        let joined = std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn(move || {
                crate::macro_expand::compiled_call::restore_backend(backend);
                let result = match own_backend {
                    Some(own) => crate::with_macro_backend(Box::new(own), || {
                        self.resolve_program_inner(program, recovering)
                    }),
                    None => self.resolve_program_inner(program, recovering),
                };
                let backend = crate::macro_expand::compiled_call::take_backend();
                (result, backend)
            })
            .expect("name resolution thread should spawn")
            .join();
        match joined {
            Ok((result, backend)) => {
                crate::macro_expand::compiled_call::restore_backend(backend);
                Ok(result)
            }
            Err(payload) => Err(payload),
        }
    }

    /// Resolves `program`, returning the module with the diagnostics of the
    /// first phase that reported any. Without `recovering`, that phase's
    /// diagnostics are returned as `Err` instead.
    fn resolve_program_inner(
        mut self,
        program: Program,
        recovering: bool,
    ) -> Result<(ResolvedModule, Vec<Diagnostic>), Vec<Diagnostic>> {
        let (mut program, mut macro_analysis, expansion_diagnostics) =
            match self.pre_expanded.take() {
                Some(next_syntax_id) => {
                    self.ordinary_syntax_types = true;
                    (
                        program,
                        crate::macro_expand::MacroAnalysis::expanded(next_syntax_id),
                        Vec::new(),
                    )
                }
                None => crate::macro_expand::expand_program_recovering(program, recovering)?,
            };
        let mut reported = None;
        if !expansion_diagnostics.is_empty() {
            if !recovering {
                return Err(expansion_diagnostics);
            }
            reported = Some(expansion_diagnostics);
        }
        let mut next_syntax_id = macro_analysis.next_syntax_id;
        self.compile_time_items = std::mem::take(&mut macro_analysis.compile_time_items);
        let find_module = |dotted: &str| {
            program
                .modules()
                .iter()
                .find(|module| program.module_dotted_name(module.id).as_deref() == Some(dotted))
                .map(|module| module.id)
        };
        let ops_module = crate::macro_expand::StdModules {
            ops: find_module("std.ops"),
            try_: find_module("std.try"),
            result: find_module("std.result"),
            cmp: find_module("std.cmp"),
            convert: find_module("std.convert"),
            range: find_module("std.range"),
            boolean: find_module("std.boolean"),
            fmt: find_module("std.fmt"),
            index: find_module("std.index"),
            syntax: find_module("std.syntax"),
            drop: find_module("std.drop"),
            coroutine: find_module("std.coroutine"),
        };
        let memory_handle_modules = [
            (find_module("std.unique"), "Unique"),
            (find_module("std.shared"), "Shared"),
            (find_module("std.alloc"), "Gc"),
            (find_module("std.buffer"), "Buffer"),
        ];
        self.standard_library_ops = ops_module.ops;
        self.standard_library_cmp = ops_module.cmp;
        self.standard_library_operator_modules = [
            ops_module.ops,
            ops_module.try_,
            ops_module.cmp,
            ops_module.convert,
        ]
        .into_iter()
        .flatten()
        .collect();
        crate::macro_expand::desugar_program(&mut program, &mut next_syntax_id, ops_module);
        crate::macro_expand::desugar_macro_analysis(
            &mut macro_analysis,
            &mut next_syntax_id,
            ops_module,
        );
        self.standard_library_core = program.standard_library_core();
        self.standard_library_prelude = program.standard_library_prelude();
        self.standard_library_syntax = program.standard_library_syntax();
        self.standard_library_cinterop = program.standard_library_cinterop();
        self.standard_library_io = program.standard_library_io();
        self.module_packages = program
            .modules()
            .iter()
            .map(|module| program.package_of(module.id))
            .collect();
        self.module_symbol_prefixes = program
            .modules()
            .iter()
            .map(|module| program.mangled_module_prefix(module.id))
            .collect();
        self.warning_facts.set_reported(&program);
        for module in program.modules() {
            for item in &module.syntax.items {
                if item_uses_package_visibility(item) && program.package_of(module.id).is_none() {
                    self.diagnostics.push(Diagnostic::new(
                        item.syntax().span.clone(),
                        "package visibility requires a package manifest",
                    ));
                }
            }
        }
        let standard_library_directory = self
            .standard_library_core
            .and_then(|core| program.module(core).path.parent());
        self.multiple_modules = program
            .modules()
            .iter()
            .filter(|module| {
                standard_library_directory
                    .is_none_or(|directory| !module.path.starts_with(directory))
            })
            .count()
            > 1;
        self.next_syntax_id = next_syntax_id;
        self.collect_interfaces(&program);
        for span in program.resolve_dotted_imports(|module, name, namespace| {
            let interface = &self.interfaces[module.0];
            let different_namespace = interface
                .namespaces
                .get(name)
                .is_some_and(|item_module| Some(*item_module) != namespace);
            let any_item = interface.values.contains_key(name)
                || interface.types.contains_key(name)
                || interface.macros.contains_key(name)
                || interface.traits.contains_key(name)
                || different_namespace;
            // A type's own constructor or singleton value travels with the
            // type and its companion namespace rather than competing with it.
            let value_conflicts = interface.values.get(name).is_some_and(|symbol| {
                !(interface.types.contains_key(name)
                    && (self.constructors.contains_key(symbol)
                        || self.singleton_values.contains_key(symbol)))
            });
            let conflicts =
                value_conflicts || interface.macros.contains_key(name) || different_namespace;
            (any_item, conflicts)
        }) {
            self.diagnostics.push(Diagnostic::new(
                span,
                "ambiguous dotted import: the final component is both a module and a public item",
            ));
        }
        self.submodule_ids = program.child_modules().clone();
        self.imported_module_ids = program.imported_modules().clone();
        self.resolved_use_kinds = program.resolved_use_kinds().clone();
        self.additional_imported_namespaces = program.additional_imported_namespaces().clone();
        self.module_parents = program
            .modules()
            .iter()
            .filter_map(|module| module.parent.map(|parent| (module.id, parent)))
            .collect();
        self.visible_module_definitions = vec![HashMap::new(); program.modules().len()];
        self.build_definition_context_values(&program);
        self.collect_standard_library_contract(&program);
        for source_module in program.modules() {
            // A type namespace has no source; its blocks are resolved as
            // modules of their own.
            if source_module.namespace {
                continue;
            }
            self.current_module = source_module.id;
            self.scopes.clear();
            self.shadowable.clear();
            self.namespaces.clear();
            self.block_types.clear();
            self.imported_types.clear();
            self.imported_macros.clear();
            self.imported_traits.clear();
            self.private_glob_values.clear();
            self.private_glob_types.clear();
            self.private_glob_traits.clear();
            self.visible_trait_methods.clear();
            self.prelude_values.clear();
            self.prelude_types.clear();
            self.prelude_macros.clear();
            self.prelude_traits.clear();
            self.prelude_namespaces.clear();
            self.push_scope();
            self.namespaces.push(HashMap::new());
            self.imported_types.push(HashMap::new());
            self.imported_macros.push(HashMap::new());
            self.imported_traits.push(HashMap::new());
            self.install_root_namespaces(&program, source_module.id);
            self.install_child_namespaces(&program, source_module.id);
            self.install_prelude(&program, source_module.id);
            // A companion block sees what its defining module sees: the
            // module's declarations and imports, beneath a scope layer of
            // its own for the block's imports, so a block may import a name
            // again and its imports reach no other block. Names its defining
            // module only sees implicitly do not shadow the block's own
            // implicit items.
            let mut own_namespaces = self
                .namespaces
                .iter()
                .flat_map(HashMap::keys)
                .cloned()
                .collect::<HashSet<_>>();
            let inherits_parent = source_module.companion && source_module.parent.is_some();
            self.inherited_layers = 0;
            if source_module.companion
                && let Some(parent) = source_module.parent
            {
                let diagnostics = self.diagnostics.len();
                let import_definitions = self.import_definitions.clone();
                self.install_imports(&program, parent);
                self.diagnostics.truncate(diagnostics);
                self.import_definitions = import_definitions;
                own_namespaces.extend(
                    self.namespaces
                        .last()
                        .expect("resolver namespace scope")
                        .keys()
                        .cloned(),
                );
                let values = self.module_values[parent.0].clone();
                let types = self.declared_types[parent.0].clone();
                let traits = self.declared_traits[parent.0].clone();
                self.scopes
                    .last_mut()
                    .expect("resolver value scope")
                    .extend(values);
                self.imported_types
                    .last_mut()
                    .expect("resolver type scope")
                    .extend(types);
                self.imported_traits
                    .last_mut()
                    .expect("resolver trait scope")
                    .extend(traits);
                let inherited = self.namespaces.pop().expect("resolver namespace scope");
                let mut namespaces = self.definition_context_namespaces[parent.0].clone();
                namespaces.extend(inherited);
                self.namespaces.push(namespaces);
                self.push_scope();
                self.namespaces.push(HashMap::new());
                self.imported_types.push(HashMap::new());
                self.imported_macros.push(HashMap::new());
                self.imported_traits.push(HashMap::new());
                self.inherited_layers = 1;
            }
            self.install_imports(&program, source_module.id);
            self.install_local_traits(source_module.id);
            if source_module.detached {
                self.resolve_memberless_companion_target(&program, source_module);
            }
            if inherits_parent {
                own_namespaces.extend(
                    self.namespaces
                        .last()
                        .expect("resolver namespace scope")
                        .keys()
                        .cloned(),
                );
            }
            self.predeclare_items(&source_module.syntax.items);
            self.shadow_prelude(own_namespaces);
            self.record_visible_module_definitions(source_module.id);
            for item in &source_module.syntax.items {
                self.resolve_item(item);
            }
            for (_, helper) in macro_analysis
                .helpers
                .iter()
                .filter(|(module, _)| *module == source_module.id)
            {
                self.resolve_compile_time_helper_annotations(helper);
                self.warning_facts.add_unresolved(&helper.syntax.span);
            }
            for _ in 0..if inherits_parent { 2 } else { 1 } {
                self.imported_traits.pop();
                self.imported_macros.pop();
                self.imported_types.pop();
                self.namespaces.pop();
                self.pop_scope();
            }
            self.inherited_layers = 0;
        }

        self.validate_trait_prerequisite_cycles();
        self.validate_resource_dependency_cycles();
        self.validate_companion_targets(&program);
        self.validate_blanket_companions(&program);

        if !self.diagnostics.is_empty() {
            if !recovering {
                return Err(self.diagnostics);
            }
            reported.get_or_insert(std::mem::take(&mut self.diagnostics));
        }
        self.functions.sort_by_key(|function| function.id.0);
        // A `staple-intrinsic` declaration is a compiler intrinsic when the
        // compiler maps it; the syntax runtime's entries stay external so
        // lowering calls the host symbol.
        let external_symbols = program
            .modules()
            .iter()
            .flat_map(|module| module.syntax.items.iter())
            .filter_map(|item| match item {
                Item::ExternBlock(block) => Some(block),
                _ => None,
            })
            .flat_map(|block| block.bindings.iter())
            .filter_map(|binding| self.declared_symbols.get(&binding.syntax.id).copied())
            .filter(|symbol| !self.intrinsic_functions.contains_key(symbol))
            .collect();
        let mut standard_traits = self
            .standard_library_core
            .map(|core| self.interfaces[core.0].traits.clone())
            .unwrap_or_default();
        if let Some(ops) = self.standard_library_ops {
            standard_traits.extend(self.interfaces[ops.0].traits.clone());
        }
        if let Some(cmp) = self.standard_library_cmp {
            standard_traits.extend(self.interfaces[cmp.0].traits.clone());
        }
        if let Some(prelude) = self.standard_library_prelude {
            standard_traits.extend(self.interfaces[prelude.0].traits.clone());
        }
        if let Some(syntax) = self.standard_library_syntax {
            standard_traits.extend(self.interfaces[syntax.0].traits.clone());
        }
        let standard_syntax_types = self
            .standard_library_syntax
            .map(|syntax| self.interfaces[syntax.0].types.values().copied().collect())
            .unwrap_or_default();
        let standard_memory_handles = memory_handle_modules
            .into_iter()
            .filter_map(|(module, name)| self.interfaces[module?.0].types.get(name).copied())
            .collect();
        let mut compile_time_bindings =
            analyze_compile_time_bindings(&program, &macro_analysis.helpers);
        for info in compile_time_bindings.values_mut() {
            let checked = match &info.declaration_span {
                Span::User {
                    source: Some(source),
                    range,
                    ..
                } => macro_analysis.checked_binding_types.get(&(
                    source.to_string(),
                    range.start,
                    range.end,
                )),
                _ => None,
            };
            if let Some(inferred) = checked {
                info.type_display = Some(inferred.clone());
            }
            if info.kind == CompileTimeBindingKind::Builtin {
                info.definition = self
                    .definition_context_types
                    .get(info.module.0)
                    .and_then(|types| types.get(&info.name))
                    .copied()
                    .map(DefinitionId::Type);
            }
        }
        // Each nominal type with companion items has one namespace, holding
        // the members of every block for the type wherever it is written.
        let mut companion_type_for_module = HashMap::new();
        let mut companion_members = HashMap::<TypeId, HashMap<_, _>>::new();
        for namespace in program.modules().iter().filter(|module| module.namespace) {
            let (Some(owner), Some(name)) = (namespace.parent, namespace.name.as_deref()) else {
                continue;
            };
            let Some(ty) = self.declared_types[owner.0].get(name).copied() else {
                continue;
            };
            for block in program.companion_blocks(namespace.id) {
                companion_type_for_module.insert(block, ty);
                if block == namespace.id {
                    continue;
                }
                let declaring_module = program.module(block).parent.unwrap_or(owner);
                companion_members.entry(ty).or_default().extend(
                    self.module_values[block.0].iter().map(|(name, symbol)| {
                        (
                            name.clone(),
                            ResolvedCompanionMember {
                                symbol: *symbol,
                                declaring_module,
                                public: self.interfaces[block.0].values.contains_key(name),
                            },
                        )
                    }),
                );
            }
        }
        // Outside the defining module, handle construction is a normal call
        // to the library's allocator. Inside it, `Handle pointer` remains the
        // private wrap constructor. Pattern resolution uses ordinary privacy.
        for (syntax, symbol) in &mut self.symbols {
            let Some(id) = self.constructors.get(symbol) else {
                continue;
            };
            if !matches!(
                self.builtin_types.get(id),
                Some(BuiltinType::Unique | BuiltinType::Shared)
            ) {
                continue;
            }
            let Some(from) = self.syntax_modules.get(syntax) else {
                continue;
            };
            let defining = self.type_modules[id];
            let mut current = Some(*from);
            let mut visible = false;
            while let Some(module) = current {
                if module == defining {
                    visible = true;
                    break;
                }
                current = self.module_parents.get(&module).copied();
            }
            if !visible
                && let Some(new) = companion_members
                    .get(id)
                    .and_then(|members| members.get("new"))
            {
                *symbol = new.symbol;
            }
        }
        let exported_module_definitions = self
            .interfaces
            .iter()
            .map(|interface| {
                let mut definitions = HashMap::<String, Vec<DefinitionId>>::new();
                for (name, symbol) in &interface.values {
                    definitions
                        .entry(name.clone())
                        .or_default()
                        .extend(vec![*symbol].into_iter().map(DefinitionId::Symbol));
                }
                for (name, ty) in &interface.types {
                    definitions
                        .entry(name.clone())
                        .or_default()
                        .push(DefinitionId::Type(*ty));
                }
                for (name, trait_id) in &interface.traits {
                    definitions
                        .entry(name.clone())
                        .or_default()
                        .push(DefinitionId::Trait(*trait_id));
                }
                for (name, macros) in &interface.macros {
                    definitions
                        .entry(name.clone())
                        .or_default()
                        .extend(macros.iter().copied().map(DefinitionId::Macro));
                }
                for (name, module) in &interface.namespaces {
                    definitions
                        .entry(name.clone())
                        .or_default()
                        .push(DefinitionId::Module(*module));
                }
                definitions
            })
            .collect();
        // Canonicalize aliases after lexical resolution, so every compiler phase
        // sees exactly the same resource expression as an explicit `resource T`.
        let resource_references: HashMap<_, _> = self
            .symbols
            .iter()
            .filter_map(|(syntax, symbol)| {
                self.resource_symbols
                    .get(symbol)
                    .map(|ty| (*syntax, ty.clone()))
            })
            .collect();
        if !resource_references.is_empty() {
            for module in program.modules_mut() {
                resource_bindings::rewrite_items(&mut module.syntax.items, &resource_references);
            }
            for function in &mut self.functions {
                resource_bindings::rewrite_expression(&mut function.body, &resource_references);
            }
            for trait_ in self.traits.values_mut() {
                for member in &mut trait_.declaration.members {
                    if let Some(default) = &mut member.default {
                        resource_bindings::rewrite_expression(default, &resource_references);
                    }
                }
            }
            for member in self.trait_methods.values_mut() {
                if let Some(default) = &mut member.default {
                    resource_bindings::rewrite_expression(default, &resource_references);
                }
            }
        }
        // Aliases have no independent value storage. Their temporary lexical
        // symbols must not make resource expressions look like ordinary places
        // or enter the runtime symbol catalog.
        self.symbols
            .retain(|_, symbol| !self.resource_symbols.contains_key(symbol));
        for symbol in self.resource_symbols.keys() {
            self.symbol_declarations.remove(symbol);
            self.symbol_declaration_spans.remove(symbol);
            self.symbol_modules.remove(symbol);
            self.symbol_owners.remove(symbol);
            self.mutable_annotations.remove(symbol);
        }
        let mut resolved = ResolvedModule {
            program,
            functions: self.functions,
            symbols: self.symbols,
            namespace_references: self.namespace_references,
            function_expressions: self.function_expressions,
            named_types: self.named_types,
            nominal_patterns: self.nominal_patterns,
            type_parameters: self.type_parameters,
            type_parameter_sized: self.type_parameter_sized,
            effect_parameters: self.effect_parameters,
            type_parameter_declarations: self.type_parameter_declarations,
            type_parameter_modules: self.type_parameter_modules,
            type_declarations: self.type_declarations,
            type_names: self.type_names,
            syntax_modules: self.syntax_modules,
            builtin_type_ids: self
                .builtin_types
                .iter()
                .map(|(id, builtin)| (*builtin, *id))
                .collect(),
            builtin_types: self.builtin_types,
            recursive_constructions: self.recursive_constructions,
            intrinsic_functions: self.intrinsic_functions,
            external_symbols,
            macro_calls: self.macro_calls,
            macro_definitions: macro_analysis.definitions,
            macro_invocations: macro_analysis.invocations,
            macro_declarations: self.macro_declarations,
            macro_modules: self.macro_modules,
            quote_macros: self.quote_macros,
            constructors: self.constructors,
            singleton_values: self.singleton_values,
            type_modules: self.type_modules,
            traits: self.traits,
            trait_methods: self.trait_methods,
            trait_method_traits: self.trait_method_traits,
            trait_modules: self.trait_modules,
            trait_references: self.trait_references,
            associated_type_references: self.associated_type_references,
            trait_method_references: self.trait_method_references,
            pipe_local_references: self.pipe_local_references,
            trait_implementations: self.trait_implementations,
            standard_traits,
            standard_syntax_types,
            standard_memory_handles,
            checked_initialization_symbols: HashSet::new(),
            checked_initialization_reads: HashSet::new(),
            mutable_symbols: self.mutable_symbols,
            signal_symbols: self.signal_symbols,
            const_symbols: self.const_symbols,
            mutable_annotations: self.mutable_annotations,
            symbol_owners: self.symbol_owners,
            function_parents: self.function_parents,
            expression_function_owners: self.expression_function_owners,
            caller_location_spans: macro_analysis.caller_location_spans,
            warning_facts: self.warning_facts.with_notes(macro_analysis.notes),
            ordinary_syntax_types: self.ordinary_syntax_types,
            symbol_modules: self.symbol_modules,
            symbol_declarations: self.symbol_declarations,
            symbol_declaration_spans: self.symbol_declaration_spans,
            import_definitions: self.import_definitions,
            visible_module_definitions: self.visible_module_definitions,
            exported_module_definitions,
            compile_time_bindings,
            companion_members,
            companion_type_for_module,
            blanket_companion_members: self.blanket_companion_members,
            blanket_companion_references: self.blanket_companion_references,
            detached_companion_members: self.detached_companion_members,
            binding_companion_targets: self.binding_companion_targets,
        };
        let analysis = InitializationAnalyzer::new(&resolved).analyze();
        if !analysis.diagnostics.is_empty() {
            if !recovering {
                return Err(analysis.diagnostics);
            }
            reported.get_or_insert(analysis.diagnostics);
        }
        resolved.checked_initialization_symbols = analysis.checked_symbols;
        resolved.checked_initialization_reads = analysis.checked_reads;
        Ok((resolved, reported.unwrap_or_default()))
    }

    /// Rejects a reference to a `std.source` caller intrinsic outside the body
    /// of a `@track_caller` function. A nested closure does not count: only
    /// the tracked function's own closure environment holds the location.
    fn check_intrinsic_reference(&mut self, symbol: SymbolId, span: &Span) {
        if !matches!(
            self.intrinsic_functions.get(&symbol),
            Some(
                IntrinsicFunction::CallerFile
                    | IntrinsicFunction::CallerLine
                    | IntrinsicFunction::CallerColumn
            )
        ) {
            return;
        }
        if self.coro_function_depths.last() == Some(&self.function_stack.len())
            && self
                .function_stack
                .last()
                .is_some_and(|function| self.track_caller_functions.contains(function))
        {
            self.diagnostics.push(Diagnostic::new(
                span.clone(),
                "caller location intrinsics cannot be used inside a `coro` body, which does not share the `@track_caller` function's environment",
            ));
        } else if !self
            .function_stack
            .last()
            .is_some_and(|function| self.track_caller_functions.contains(function))
        {
            self.diagnostics.push(Diagnostic::new(
                span.clone(),
                "caller location intrinsics may only be used directly in the body of a `@track_caller` function",
            ));
        }
    }

    fn collect_standard_library_contract(&mut self, program: &Program) {
        let Some(core) = program.standard_library_core() else {
            return;
        };
        self.register_builtin_type(core, "std.core", "Never", BuiltinType::Never);
        for integer in IntegerType::ALL {
            self.register_builtin_type(
                core,
                "std.core",
                integer.name(),
                BuiltinType::Integer(integer),
            );
        }
        for float in FloatType::ALL {
            self.register_builtin_type(core, "std.core", float.name(), BuiltinType::Float(float));
        }
        for (path, namespace, name, builtin) in [
            (
                "std/shared.sta",
                "std.shared",
                "Shared",
                BuiltinType::Shared,
            ),
            (
                "std/unique.sta",
                "std.unique",
                "Unique",
                BuiltinType::Unique,
            ),
            (
                "std/string.sta",
                "std.string",
                "String",
                BuiltinType::String,
            ),
            ("std/ptr.sta", "std.ptr", "RawPtr", BuiltinType::RawPtr),
            (
                "std/ptr.sta",
                "std.ptr",
                "RawMutPtr",
                BuiltinType::RawMutPtr,
            ),
            (
                "std/ptr.sta",
                "std.ptr",
                "RawOpaqueMutPtr",
                BuiltinType::RawOpaqueMutPtr,
            ),
            (
                "std/ptr.sta",
                "std.ptr",
                "RawOpaquePtr",
                BuiltinType::RawOpaquePtr,
            ),
        ] {
            if let Some(module) = program
                .modules()
                .iter()
                .find(|module| module.path.ends_with(path))
                .map(|module| module.id)
            {
                self.register_builtin_type(module, namespace, name, builtin);
            }
        }
        let Some(syntax) = program.standard_library_syntax() else {
            return;
        };
        for name in [
            "Ident",
            "CallExpr",
            "StringExpr",
            "CharExpr",
            "Sequence",
            "Separated",
            "Comma",
            "Parenthesized",
            "Bracketed",
            "Angled",
            "TypeParameter",
            "TypeParameters",
            "Braced",
            "UnstructuredExpr",
            "Expr",
            "UnstructuredType",
            "Type",
            "Pattern",
            "BindingPattern",
            "NominalPattern",
            "TypeDeclarationItem",
            "TypeBody",
            "AliasBody",
            "WrapperBody",
            "FromBody",
            "OpaqueBody",
            "Modifier",
            "ModifierCall",
            "UnstructuredModifier",
            "ModifiedItem",
            "UnstructuredItem",
            "Item",
            "Syntax",
            "SyntaxNode",
            "ParseStream",
        ] {
            // Checking macro code as ordinary code, only the handle types are
            // opaque; the rest are data types like any other.
            if self.ordinary_syntax_types
                && !matches!(
                    name,
                    "Syntax"
                        | "UnstructuredExpr"
                        | "UnstructuredType"
                        | "UnstructuredModifier"
                        | "UnstructuredItem"
                        | "UnstructuredPattern"
                        | "ParseStream"
                )
            {
                continue;
            }
            self.register_builtin_type(syntax, "std.syntax", name, BuiltinType::Syntax);
        }

        if let Some(char_module) = program
            .modules()
            .iter()
            .find(|m| m.path.ends_with("std/char.sta"))
        {
            self.register_builtin_type(char_module.id, "std.char", "Char", BuiltinType::Char);
        }
        if let Some(cinterop) = program.standard_library_cinterop() {
            self.register_builtin_type(cinterop, "std.cinterop", "CChar", BuiltinType::CChar);
            self.register_builtin_type(cinterop, "std.cinterop", "CString", BuiltinType::CString);
            self.register_primitive_macro(cinterop, "__c_string_literal", PrimitiveMacro::CString);
        }
        if let Some(io) = program.standard_library_io() {
            self.register_builtin_type(io, "std.io", "IO", BuiltinType::IO);
        }
        if let Some(reactive) = program
            .modules()
            .iter()
            .find(|module| module.path.ends_with("std/reactive.sta"))
            .map(|module| module.id)
        {
            self.register_builtin_type(reactive, "std.reactive", "Reactive", BuiltinType::Reactive);
        }
        if let Some(coroutine) = program
            .modules()
            .iter()
            .find(|module| module.path.ends_with("std/coroutine.sta"))
            .map(|module| module.id)
        {
            for (name, builtin) in [
                ("Coroutine", BuiltinType::Coroutine),
                ("Task", BuiltinType::Task),
                ("Completed", BuiltinType::Completed),
                ("Cancelled", BuiltinType::Cancelled),
                ("Scheduler", BuiltinType::Scheduler),
                ("Tasks", BuiltinType::Tasks),
                ("Wait", BuiltinType::Wait),
                ("Resolver", BuiltinType::Resolver),
                ("CompletionToken", BuiltinType::CompletionToken),
            ] {
                self.register_builtin_type(coroutine, "std.coroutine", name, builtin);
            }
        }

        for (id, declaration) in &self.type_declarations {
            if declaration.recursive_constructor
                && !self.ordinary_syntax_types
                && !self.recursive_constructions.contains_key(id)
            {
                self.diagnostics.push(Diagnostic::new(
                    declaration.syntax.span.clone(),
                    "`@recursive_constructor` may only mark a compiler-owned recursive constructor",
                ));
            }
        }

        let mut expected = Vec::new();
        for integer in IntegerType::ALL {
            expected.push((
                format!("__{}_to_string", integer.intrinsic_name()),
                IntrinsicFunction::ToString {
                    value: NumericType::Integer(integer),
                },
            ));
            // `std.number`'s operator implementations check for overflow
            // with these while a constant is computed.
            for (suffix, intrinsic) in integer_companion_intrinsics(integer).into_iter().take(3) {
                expected.push((
                    format!("__{}_{}", integer.intrinsic_name(), suffix),
                    intrinsic,
                ));
            }
            for (suffix, operation) in [
                ("add", IntegerBinaryOperation::Add),
                ("subtract", IntegerBinaryOperation::Subtract),
                ("multiply", IntegerBinaryOperation::Multiply),
                ("divide", IntegerBinaryOperation::Divide),
                ("remainder", IntegerBinaryOperation::Remainder),
            ] {
                expected.push((
                    format!("__{}_{}", integer.intrinsic_name(), suffix),
                    IntrinsicFunction::IntegerBinary { integer, operation },
                ));
            }
            for (suffix, operation) in [
                ("equal", IntegerCompareOperation::Equal),
                ("not_equal", IntegerCompareOperation::NotEqual),
                ("lt", IntegerCompareOperation::LessThan),
                ("gt", IntegerCompareOperation::GreaterThan),
            ] {
                expected.push((
                    format!("__{}_{}", integer.intrinsic_name(), suffix),
                    IntrinsicFunction::IntegerCompare { integer, operation },
                ));
            }
            for (suffix, operation) in [
                ("and", IntegerBitwiseOperation::And),
                ("or", IntegerBitwiseOperation::Or),
                ("xor", IntegerBitwiseOperation::Xor),
                ("shift_left", IntegerBitwiseOperation::ShiftLeft),
                ("shift_right", IntegerBitwiseOperation::ShiftRight),
            ] {
                expected.push((
                    format!("__{}_{}", integer.intrinsic_name(), suffix),
                    IntrinsicFunction::IntegerBitwise { integer, operation },
                ));
            }
            expected.push((
                format!("__{}_not", integer.intrinsic_name()),
                IntrinsicFunction::IntegerNot { integer },
            ));
        }
        for float in FloatType::ALL {
            expected.push((
                format!("__{}_to_string", float.intrinsic_name()),
                IntrinsicFunction::ToString {
                    value: NumericType::Float(float),
                },
            ));
            for (suffix, operation) in [
                ("add", FloatBinaryOperation::Add),
                ("subtract", FloatBinaryOperation::Subtract),
                ("multiply", FloatBinaryOperation::Multiply),
                ("divide", FloatBinaryOperation::Divide),
                ("remainder", FloatBinaryOperation::Remainder),
            ] {
                expected.push((
                    format!("__{}_{}", float.intrinsic_name(), suffix),
                    IntrinsicFunction::FloatBinary { float, operation },
                ));
            }
            for (suffix, operation) in [
                ("equal", IntegerCompareOperation::Equal),
                ("not_equal", IntegerCompareOperation::NotEqual),
                ("lt", IntegerCompareOperation::LessThan),
                ("gt", IntegerCompareOperation::GreaterThan),
            ] {
                expected.push((
                    format!("__{}_{}", float.intrinsic_name(), suffix),
                    IntrinsicFunction::FloatCompare { float, operation },
                ));
            }
        }
        expected.push(("__string_add".to_owned(), IntrinsicFunction::StringAdd));
        // A declaration is identified by its owning module, companion, and name.
        let mut declarations: Vec<(String, Option<&str>, String, IntrinsicFunction)> = expected
            .into_iter()
            .map(|(name, intrinsic)| {
                let module = match intrinsic {
                    IntrinsicFunction::StringAdd => "std.string",
                    _ => "std.number",
                };
                (module.to_owned(), None, name, intrinsic)
            })
            .collect();
        // The float toolbox is declared in each float type's companion, which
        // lives in `std.number.types` next to the type declarations.
        for float in FloatType::ALL {
            for (suffix, intrinsic) in float_companion_intrinsics(float) {
                declarations.push((
                    "std.number.types".to_owned(),
                    Some(float.name()),
                    format!("__{}_{}", float.intrinsic_name(), suffix),
                    intrinsic,
                ));
            }
        }
        // Integer companions declare the operations that cannot be written in
        // Staple without losing width or relying on undefined LLVM behavior.
        for integer in IntegerType::ALL {
            for (suffix, intrinsic) in integer_companion_intrinsics(integer) {
                declarations.push((
                    "std.number.types".to_owned(),
                    Some(integer.name()),
                    format!("__{}_{}", integer.intrinsic_name(), suffix),
                    intrinsic,
                ));
            }
        }
        for from in NumericType::ALL {
            for to in NumericType::ALL {
                if from != to {
                    declarations.push((
                        "std.number".to_owned(),
                        None,
                        format!("__{}_to_{}", from.intrinsic_name(), to.intrinsic_name()),
                        IntrinsicFunction::NumericConvert { from, to },
                    ));
                }
            }
            declarations.push((
                "std.string".to_owned(),
                None,
                format!("__parse_{}", from.intrinsic_name()),
                IntrinsicFunction::ParseNumber { to: from },
            ));
        }
        for (module, name, intrinsic) in [
            ("std.alloc", "__size_of", IntrinsicFunction::SizeOf),
            ("std.alloc", "__align_of", IntrinsicFunction::AlignOf),
            (
                "std.syntax",
                "__ident_type_spelling",
                IntrinsicFunction::SyntaxIdentSpelling,
            ),
            // The same reading of a string literal type, for element labels.
            (
                "std.string",
                "__label_text",
                IntrinsicFunction::SyntaxIdentSpelling,
            ),
            (
                "std.syntax",
                "__ident_spelling_value",
                IntrinsicFunction::SyntaxSpellingValue,
            ),
            ("std.alloc", "__needs_drop", IntrinsicFunction::NeedsDrop),
            ("std.alloc", "__gc_allocate", IntrinsicFunction::GcAllocate),
            ("std.alloc", "__gc_release", IntrinsicFunction::GcRelease),
            ("std.alloc", "__gc_pin", IntrinsicFunction::GcPin),
            ("std.alloc", "__gc_unpin", IntrinsicFunction::GcUnpin),
            (
                "std.alloc",
                "__gc_finalize_with",
                IntrinsicFunction::GcFinalizeWith,
            ),
            ("std.process", "__trap", IntrinsicFunction::Trap),
            (
                "std.number",
                "__overflow_checks",
                IntrinsicFunction::OverflowChecks,
            ),
            ("std.alloc", "__checked_mul", IntrinsicFunction::CheckedMul),
            (
                "std.alloc",
                "__pointer_read",
                IntrinsicFunction::PointerRead,
            ),
            (
                "std.alloc",
                "__pointer_drop_in_place",
                IntrinsicFunction::PointerDropInPlace,
            ),
            ("std.alloc", "__pointer_add", IntrinsicFunction::PointerAdd),
            (
                "std.alloc",
                "__pointer_copy_nonoverlapping",
                IntrinsicFunction::PointerCopyNonoverlapping,
            ),
            (
                "std.ptr",
                "__mut_pointer_to_pointer",
                IntrinsicFunction::PointerCast,
            ),
            (
                "std.ptr",
                "__pointer_to_mut_pointer",
                IntrinsicFunction::PointerCast,
            ),
            (
                "std.ptr",
                "__mut_pointer_to_opaque",
                IntrinsicFunction::PointerCast,
            ),
            (
                "std.ptr",
                "__opaque_to_mut_pointer",
                IntrinsicFunction::PointerCast,
            ),
            (
                "std.ptr",
                "__mut_pointer_to_mut_opaque",
                IntrinsicFunction::PointerCast,
            ),
            (
                "std.ptr",
                "__mut_opaque_to_mut_pointer",
                IntrinsicFunction::PointerCast,
            ),
            (
                "std.ptr",
                "__pointer_to_mut_opaque",
                IntrinsicFunction::PointerCast,
            ),
            (
                "std.ptr",
                "__mut_opaque_to_pointer",
                IntrinsicFunction::PointerCast,
            ),
            (
                "std.ptr",
                "__opaque_to_mut_opaque",
                IntrinsicFunction::PointerCast,
            ),
            (
                "std.ptr",
                "__mut_opaque_to_opaque",
                IntrinsicFunction::PointerCast,
            ),
            ("std.ptr", "__pointer_load", IntrinsicFunction::PointerLoad),
            (
                "std.ptr",
                "__mut_pointer_load",
                IntrinsicFunction::PointerLoad,
            ),
            (
                "std.ptr",
                "__pointer_store",
                IntrinsicFunction::PointerStore,
            ),
            (
                "std.ptr",
                "__mut_pointer_address",
                IntrinsicFunction::PointerAddress,
            ),
            (
                "std.ptr",
                "__address_mut_pointer",
                IntrinsicFunction::AddressPointer,
            ),
            (
                "std.ptr",
                "__mut_opaque_address",
                IntrinsicFunction::PointerAddress,
            ),
            (
                "std.ptr",
                "__address_mut_opaque",
                IntrinsicFunction::AddressPointer,
            ),
            (
                "std.ptr",
                "__mut_pointer_offset",
                IntrinsicFunction::PointerOffset,
            ),
            (
                "std.ptr",
                "__mut_opaque_offset",
                IntrinsicFunction::PointerOffset,
            ),
            (
                "std.ptr",
                "__pointer_offset",
                IntrinsicFunction::PointerOffset,
            ),
            (
                "std.ptr",
                "__opaque_offset",
                IntrinsicFunction::PointerOffset,
            ),
            (
                "std.ptr",
                "__pointer_opaque",
                IntrinsicFunction::PointerCast,
            ),
            (
                "std.ptr",
                "__opaque_pointer",
                IntrinsicFunction::PointerCast,
            ),
            (
                "std.ptr",
                "__opaque_address",
                IntrinsicFunction::PointerAddress,
            ),
            (
                "std.ptr",
                "__address_opaque",
                IntrinsicFunction::AddressPointer,
            ),
            (
                "std.ptr",
                "__pointer_address",
                IntrinsicFunction::PointerAddress,
            ),
            (
                "std.ptr",
                "__address_pointer",
                IntrinsicFunction::AddressPointer,
            ),
            (
                "std.string",
                "__valid_utf8",
                IntrinsicFunction::ValidateUtf8,
            ),
            (
                "std.buffer",
                "__buffer_from_array",
                IntrinsicFunction::BufferFromArray,
            ),
            (
                "std.reactive",
                "__reactive_scope",
                IntrinsicFunction::ReactiveScope,
            ),
            // Call-site-sensitive intrinsics are public API themselves; the
            // rest sit behind ordinary `def` wrappers so they stay first-class.
            ("std.reactive", "reaction", IntrinsicFunction::Reaction),
            ("std.reactive", "batch", IntrinsicFunction::Batch),
            ("std.reactive", "snapshot", IntrinsicFunction::Snapshot),
            (
                "std.coroutine",
                "block_on",
                IntrinsicFunction::CoroutineBlockOn,
            ),
            ("std.coroutine", "spawn", IntrinsicFunction::Spawn),
            ("std.coroutine", "yield_now", IntrinsicFunction::YieldNow),
            ("std.coroutine", "until", IntrinsicFunction::Until),
            (
                "std.coroutine",
                "__scheduler",
                IntrinsicFunction::SchedulerCreate,
            ),
            (
                "std.coroutine",
                "__task_scope",
                IntrinsicFunction::TaskScope,
            ),
            ("std.coroutine", "__pump", IntrinsicFunction::Pump),
            (
                "std.coroutine",
                "__completion",
                IntrinsicFunction::Completion,
            ),
            (
                "std.coroutine",
                "__completion_with_cancel",
                IntrinsicFunction::CompletionWithCancel,
            ),
            (
                "std.coroutine",
                "__completion_token",
                IntrinsicFunction::CompletionToken,
            ),
            (
                "std.coroutine",
                "__task_is_finished",
                IntrinsicFunction::TaskIsFinished,
            ),
            (
                "std.coroutine",
                "__task_cancel",
                IntrinsicFunction::TaskCancel,
            ),
            (
                "std.coroutine",
                "__resolver_complete",
                IntrinsicFunction::ResolverComplete,
            ),
            (
                "std.coroutine",
                "__resolver_cancel",
                IntrinsicFunction::ResolverCancel,
            ),
            (
                "std.coroutine",
                "__completion_token_resolve",
                IntrinsicFunction::CompletionTokenResolve,
            ),
            (
                "std.coroutine",
                "__completion_token_cancel",
                IntrinsicFunction::CompletionTokenCancel,
            ),
            ("std.source", "__caller_file", IntrinsicFunction::CallerFile),
            ("std.source", "__caller_line", IntrinsicFunction::CallerLine),
            (
                "std.source",
                "__caller_column",
                IntrinsicFunction::CallerColumn,
            ),
        ] {
            declarations.push((module.to_owned(), None, name.to_owned(), intrinsic));
        }
        let standard_library_directory = program
            .module(core)
            .path
            .parent()
            .expect("std.core has a parent directory");
        let mut found = HashSet::new();
        let mut loaded = HashSet::new();
        for source_module in program.modules() {
            let in_stdlib = source_module.path.starts_with(standard_library_directory);
            let mut owner = source_module;
            while let Some(parent) = owner.parent {
                owner = program.module(parent);
            }
            let module_name = owner
                .path
                .strip_prefix(standard_library_directory)
                .ok()
                .map(|path| {
                    format!(
                        "std.{}",
                        path.with_extension("").to_string_lossy().replace('/', ".")
                    )
                })
                .unwrap_or_default();
            let companion = source_module
                .companion
                .then_some(source_module.name.as_deref())
                .flatten();
            if in_stdlib {
                loaded.insert(module_name.clone());
            }
            for item in &source_module.syntax.items {
                let Item::ExternBlock(block) = item else {
                    continue;
                };
                if block.abi != "\"staple-intrinsic\"" {
                    continue;
                }
                if !in_stdlib {
                    self.diagnostics.push(Diagnostic::new(
                        block.syntax.span.clone(),
                        "the `staple-intrinsic` ABI is reserved for the standard library",
                    ));
                    continue;
                }
                for binding in &block.bindings {
                    if let Some((index, (_, _, _, intrinsic))) = declarations
                        .iter()
                        .enumerate()
                        .find(|(_, (module, namespace, name, _))| {
                            *module == module_name
                                && *namespace == companion
                                && *name == binding.name
                        })
                        && let Some(symbol) = self.declared_symbols.get(&binding.syntax.id).copied()
                    {
                        found.insert(index);
                        self.intrinsic_functions.insert(symbol, *intrinsic);
                    } else if !(module_name == "std.syntax"
                        && crate::macro_expand::is_macro_runtime_intrinsic(&binding.name))
                    {
                        // The syntax functions are provided by the macro
                        // runtime, not by lowering, so they are only declared.
                        self.diagnostics.push(Diagnostic::new(
                            binding.syntax.span.clone(),
                            format!("unknown Staple intrinsic `{}`", binding.name),
                        ));
                    }
                }
            }
        }
        for (index, (module, companion, name, _)) in declarations.iter().enumerate() {
            if !self.ordinary_syntax_types && loaded.contains(module) && !found.contains(&index) {
                let name = companion
                    .map_or_else(|| name.clone(), |companion| format!("{companion}.{name}"));
                self.diagnostics.push(Diagnostic::new(
                    Span::Compiler,
                    format!("standard library `{module}` does not declare intrinsic `{name}`"),
                ));
            }
        }
    }

    fn collect_reexports(&mut self, program: &Program) {
        loop {
            let previous = self.interfaces.clone();
            let mut changed = false;
            for source_module in program.modules() {
                for item in &source_module.syntax.items {
                    let Item::UseDeclaration(declaration) = item else {
                        continue;
                    };
                    if declaration.visibility != Visibility::Public {
                        continue;
                    }
                    let exported = &mut self.interfaces[source_module.id.0];
                    let is_type_value = |symbol: SymbolId| {
                        self.constructors.contains_key(&symbol)
                            || self.singleton_values.contains_key(&symbol)
                    };
                    changed |= reexport_declaration(
                        program,
                        declaration,
                        &previous,
                        exported,
                        &is_type_value,
                    );
                }
            }
            if !changed {
                break;
            }
        }
        for module in program.modules() {
            extend_interface(
                &mut self.package_interfaces[module.id.0],
                &self.interfaces[module.id.0],
            );
        }
        loop {
            let previous = self.package_interfaces.clone();
            let mut changed = false;
            for source_module in program.modules() {
                for item in &source_module.syntax.items {
                    let Item::UseDeclaration(declaration) = item else {
                        continue;
                    };
                    let Some(imported) = program.imported_module(declaration.syntax.id) else {
                        continue;
                    };
                    let same_package = self.same_package(source_module.id, imported);
                    // A plain `pub use` glob re-exports package-visible items
                    // too, but only through `package_interfaces`: the public
                    // interface never gains them, while other modules in the
                    // same package reach them through the re-export.
                    let exports_package_items = match declaration.visibility {
                        Visibility::Package => true,
                        Visibility::Public => {
                            same_package && self.use_kind(declaration) == UseKind::Glob
                        }
                        Visibility::Private => false,
                    };
                    if !exports_package_items {
                        continue;
                    }
                    let visible = if same_package {
                        &previous
                    } else {
                        &self.interfaces
                    };
                    let is_type_value = |symbol: SymbolId| {
                        self.constructors.contains_key(&symbol)
                            || self.singleton_values.contains_key(&symbol)
                    };
                    changed |= reexport_declaration(
                        program,
                        declaration,
                        visible,
                        &mut self.package_interfaces[source_module.id.0],
                        &is_type_value,
                    );
                }
            }
            if !changed {
                break;
            }
        }
    }

    fn register_primitive_macro(
        &mut self,
        module: ModuleId,
        name: &str,
        primitive: PrimitiveMacro,
    ) {
        let Some(ids) = self.declared_macros[module.0].get(name).cloned() else {
            if !self.ordinary_syntax_types {
                self.diagnostics.push(Diagnostic::new(
                    Span::Compiler,
                    format!("standard library `std.cinterop` does not declare macro `{name}`"),
                ));
            }
            return;
        };
        let [id] = ids.as_slice() else {
            self.diagnostics.push(Diagnostic::new(
                Span::Compiler,
                format!("compiler-provided macro `{name}` cannot be overloaded"),
            ));
            return;
        };
        if !self.interfaces[module.0].macros.contains_key(name) {
            self.diagnostics.push(Diagnostic::new(
                Span::Compiler,
                format!("standard library macro `{name}` must be public"),
            ));
        }
        self.primitive_macros.insert(*id, primitive);
    }

    fn register_builtin_type(
        &mut self,
        module: ModuleId,
        module_name: &str,
        name: &str,
        builtin: BuiltinType,
    ) {
        let Some(id) = self.interfaces[module.0].types.get(name).copied() else {
            if !self.ordinary_syntax_types {
                self.diagnostics.push(Diagnostic::new(
                    Span::Compiler,
                    format!("standard library `{module_name}` does not export `{name}`"),
                ));
            }
            return;
        };
        let declaration = &self.type_declarations[&id];
        if declaration.visibility != Visibility::Public {
            self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                format!("standard library type `{name}` must be public"),
            ));
        }
        if builtin == BuiltinType::String {
            if declaration.kind() != staple_syntax::TypeDeclarationKind::Wrapper {
                self.diagnostics.push(Diagnostic::new(
                    declaration.syntax.span.clone(),
                    "standard library type `String` must be a represented wrapper type",
                ));
            }
            if declaration.representation_visibility() != Visibility::Private {
                self.diagnostics.push(Diagnostic::new(
                    declaration.syntax.span.clone(),
                    "standard library type `String` must keep its representation private",
                ));
            }
            if !declaration.type_parameters.is_empty() {
                self.diagnostics.push(Diagnostic::new(
                    declaration.syntax.span.clone(),
                    "standard library type `String` must not accept compile-time arguments",
                ));
            }
        } else if builtin != BuiltinType::Syntax {
            let valid_kind = if matches!(builtin, BuiltinType::Completed | BuiltinType::Cancelled) {
                // `await Task` yields `Completed<T> | Cancelled`, a sum the body
                // can `match`; both alternatives are represented wrapper types
                // (`Completed<T>` wraps `T`, `Cancelled` wraps `()`).
                declaration.kind() == staple_syntax::TypeDeclarationKind::Wrapper
                    && declaration.representation_visibility() == Visibility::Public
            } else if matches!(
                builtin,
                BuiltinType::CString
                    | BuiltinType::Char
                    | BuiltinType::Buffer
                    | BuiltinType::SharedBuffer
                    | BuiltinType::Unique
                    | BuiltinType::Shared
            ) {
                // `Buffer` and `SharedBuffer` are ordinary library wrappers
                // around their header pointer; only their own modules may
                // destructure the handle.
                declaration.kind() == staple_syntax::TypeDeclarationKind::Wrapper
                    && declaration.representation_visibility() == Visibility::Private
            } else {
                declaration.kind() == staple_syntax::TypeDeclarationKind::Opaque
            };
            if !valid_kind {
                self.diagnostics.push(Diagnostic::new(
                    declaration.syntax.span.clone(),
                    format!("standard library type `{name}` has an invalid representation"),
                ));
            }
        }
        if declaration.kind() == staple_syntax::TypeDeclarationKind::Opaque
            && !declaration.sized_opaque
        {
            self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                format!("standard library type `{name}` must be marked `@sized_opaque`"),
            ));
        }
        if matches!(
            builtin,
            BuiltinType::RawPtr
                | BuiltinType::RawMutPtr
                | BuiltinType::Shared
                | BuiltinType::Unique
                | BuiltinType::SharedBuffer
                | BuiltinType::Buffer
        ) && declaration.type_parameters.len() != 1
        {
            self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                format!("standard library type `{name}` must accept one compile-time argument"),
            ));
        }
        if builtin == BuiltinType::IO && !declaration.type_parameters.is_empty() {
            self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                "standard library type `IO` must not accept compile-time arguments",
            ));
        }
        if builtin == BuiltinType::Coroutine
            && !matches!(
                declaration.type_parameters.as_slice(),
                [
                    TypeParameterPattern::Effect(_),
                    TypeParameterPattern::Binding(_),
                ]
            )
        {
            self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                "standard library type `Coroutine` must accept one effect parameter and one type parameter",
            ));
        }
        if matches!(
            builtin,
            BuiltinType::Task | BuiltinType::Completed | BuiltinType::Wait | BuiltinType::Resolver
        ) && declaration.type_parameters.len() != 1
        {
            self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                format!("standard library type `{name}` must accept one compile-time argument"),
            ));
        }
        if matches!(
            builtin,
            BuiltinType::RawOpaquePtr
                | BuiltinType::RawOpaqueMutPtr
                | BuiltinType::Cancelled
                | BuiltinType::Scheduler
                | BuiltinType::Tasks
                | BuiltinType::CompletionToken
        ) && !declaration.type_parameters.is_empty()
        {
            self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                format!("standard library type `{name}` must not accept compile-time arguments"),
            ));
        }
        if matches!(builtin, BuiltinType::Shared | BuiltinType::Unique)
            && !matches!(
                declaration.type_parameters.as_slice(),
                [TypeParameterPattern::Binding(binding)]
                    if declaration
                        .sized_relaxations
                        .iter()
                        .any(|relaxation| relaxation.parameter.name == binding.name)
            )
        {
            self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                format!("standard library type `{name}` must relax its parameter with `?Sized`"),
            ));
        }
        let recursive_construction = match builtin {
            BuiltinType::Syntax
                if declaration.kind() == staple_syntax::TypeDeclarationKind::Wrapper =>
            {
                Some(RecursiveConstruction::Syntax)
            }
            _ => None,
        };
        match (declaration.recursive_constructor, recursive_construction) {
            (true, Some(construction)) => {
                self.recursive_constructions.insert(id, construction);
            }
            (false, Some(_)) => self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                format!("standard library type `{name}` must be marked `@recursive_constructor`"),
            )),
            (true, None) => self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                format!("standard library type `{name}` cannot be marked `@recursive_constructor`"),
            )),
            (false, None) => {}
        }
        let path = match builtin {
            BuiltinType::Shared => "std.shared.Shared",
            BuiltinType::Unique => "std.unique.Unique",
            BuiltinType::CString => "std.cinterop.CString",
            BuiltinType::Char => "std.char.Char",
            _ => name,
        };
        self.type_names.insert(id, path.to_owned());
        self.builtin_types.insert(id, builtin);
    }

    fn collect_interfaces(&mut self, program: &Program) {
        self.interfaces = (0..program.modules().len())
            .map(|_| Interface::default())
            .collect();
        self.package_interfaces = (0..program.modules().len())
            .map(|_| Interface::default())
            .collect();
        self.declared_types = (0..program.modules().len())
            .map(|_| HashMap::new())
            .collect();
        self.declared_macros = (0..program.modules().len())
            .map(|_| HashMap::new())
            .collect();
        self.declared_traits = (0..program.modules().len())
            .map(|_| HashMap::new())
            .collect();
        self.module_values = (0..program.modules().len())
            .map(|_| HashMap::new())
            .collect();
        for source_module in program.modules() {
            self.current_module = source_module.id;
            for item in &source_module.syntax.items {
                match item {
                    Item::ExternBlock(block) => {
                        for binding in &block.bindings {
                            let symbol = self.allocate_symbol(binding);
                            self.module_values[source_module.id.0]
                                .insert(binding.name.clone(), symbol);
                            let visibility = if binding.visibility == Visibility::Private {
                                block.visibility
                            } else {
                                binding.visibility
                            };
                            if visibility != Visibility::Private {
                                self.insert_visible_value(
                                    source_module.id,
                                    &binding.name,
                                    symbol,
                                    visibility,
                                    binding.syntax.span.clone(),
                                );
                            }
                        }
                    }
                    Item::TypeDeclaration(declaration) => {
                        self.register_type_declaration(
                            source_module.id,
                            declaration,
                            true,
                            matches!(
                                (
                                    program.module_dotted_name(source_module.id).as_deref(),
                                    declaration.name.as_str()
                                ),
                                (Some("std.unique"), "Unique") | (Some("std.shared"), "Shared")
                            ),
                        );
                    }
                    Item::MacroDeclaration(declaration) => {
                        let id = MacroId(self.next_macro_id);
                        self.next_macro_id += 1;
                        self.macro_declarations.insert(id, declaration.syntax.id);
                        self.macro_modules.insert(id, source_module.id);
                        self.declared_macros[source_module.id.0]
                            .entry(declaration.name.clone())
                            .or_default()
                            .push(id);
                        if declaration.visibility != Visibility::Private {
                            self.package_interfaces[source_module.id.0]
                                .macros
                                .entry(declaration.name.clone())
                                .or_default()
                                .push(id);
                            if declaration.visibility == Visibility::Public {
                                self.interfaces[source_module.id.0]
                                    .macros
                                    .entry(declaration.name.clone())
                                    .or_default()
                                    .push(id);
                            }
                        }
                    }
                    Item::TraitDeclaration(declaration) => {
                        let id = TraitId(self.next_trait_id);
                        self.next_trait_id += 1;
                        self.trait_modules.insert(id, source_module.id);
                        if self.declared_traits[source_module.id.0]
                            .insert(declaration.name.clone(), id)
                            .is_some()
                        {
                            self.diagnostics.push(Diagnostic::new(
                                declaration.syntax.span.clone(),
                                format!("duplicate trait definition of `{}`", declaration.name),
                            ));
                        }
                        let mut parameters = Vec::new();
                        for pattern in &declaration.type_parameters {
                            self.allocate_type_parameter_pattern(pattern, &mut parameters);
                        }
                        self.apply_sized_relaxations(
                            &declaration.type_parameters,
                            &declaration.sized_relaxations,
                        );
                        let mut methods = Vec::new();
                        for member in &declaration.members {
                            let method = TraitMethodId(self.next_trait_method_id);
                            self.next_trait_method_id += 1;
                            if self
                                .trait_member_ids
                                .insert((id, member.name.clone()), method)
                                .is_some()
                            {
                                self.diagnostics.push(Diagnostic::new(
                                    member.syntax.span.clone(),
                                    format!("duplicate trait member `{}`", member.name),
                                ));
                            }
                            self.trait_methods.insert(method, member.clone());
                            self.trait_method_traits.insert(method, id);
                            methods.push(method);
                        }
                        // Associated types are hidden trailing parameters
                        // determined by the explicit parameters.
                        let explicit_count = parameters
                            .len()
                            .saturating_sub(declaration.associated_types.len());
                        let functional_dependencies = if explicit_count == 0 {
                            Vec::new()
                        } else {
                            parameters[explicit_count..]
                                .iter()
                                .map(|dependent| ResolvedFunctionalDependency {
                                    determinants: parameters[..explicit_count].to_vec(),
                                    dependent: *dependent,
                                })
                                .collect()
                        };
                        self.traits.insert(
                            id,
                            ResolvedTrait {
                                id,
                                declaration: *declaration.clone(),
                                parameters,
                                functional_dependencies,
                                methods,
                                default_methods: HashMap::new(),
                            },
                        );
                        if declaration.visibility != Visibility::Private {
                            self.package_interfaces[source_module.id.0]
                                .traits
                                .insert(declaration.name.clone(), id);
                            if declaration.visibility == Visibility::Public {
                                self.interfaces[source_module.id.0]
                                    .traits
                                    .insert(declaration.name.clone(), id);
                            }
                        }
                    }
                    Item::TraitImplementation(_) => {}
                    Item::Binding(binding) => {
                        let symbol = self.allocate_symbol(binding);
                        self.module_values[source_module.id.0].insert(binding.name.clone(), symbol);
                        if binding.visibility != Visibility::Private {
                            self.insert_visible_value(
                                source_module.id,
                                &binding.name,
                                symbol,
                                binding.visibility,
                                binding.syntax.span.clone(),
                            );
                        }
                    }
                    Item::PatternBinding(binding) => {
                        self.allocate_pattern_symbols(&binding.pattern);
                    }
                    Item::Assignment(_)
                    | Item::Return(_)
                    | Item::Break(_)
                    | Item::Continue(_)
                    | Item::Expression(_) => {}
                    Item::Submodule(submodule) => {
                        if submodule.visibility != Visibility::Private
                            && let Some(child) = namespace_child(program, submodule)
                        {
                            self.package_interfaces[source_module.id.0]
                                .namespaces
                                .insert(submodule.name.clone(), child);
                            if submodule.visibility == Visibility::Public {
                                self.interfaces[source_module.id.0]
                                    .namespaces
                                    .insert(submodule.name.clone(), child);
                            }
                        }
                    }
                    Item::Modified(_)
                    | Item::VisibilityMacroInvocation(_)
                    | Item::VisibilitySplice(_)
                    | Item::ItemSplice(_)
                    | Item::UseDeclaration(_) => {}
                }
            }
            // A type's namespace is offered by name with the type, wherever
            // its companion blocks are written.
            for (name, namespace, visibility) in program.type_namespaces(source_module.id) {
                if visibility != Visibility::Private {
                    self.package_interfaces[source_module.id.0]
                        .namespaces
                        .insert(name.clone(), namespace);
                    if visibility == Visibility::Public {
                        self.interfaces[source_module.id.0]
                            .namespaces
                            .insert(name, namespace);
                    }
                }
            }
            let mut block_type_declarations = Vec::new();
            find_block_type_declarations(&source_module.syntax.items, &mut block_type_declarations);
            for declaration in block_type_declarations {
                self.register_type_declaration(source_module.id, declaration, false, false);
            }
            for item in &source_module.syntax.items {
                if let Item::Submodule(submodule) = item
                    && !submodule.companion
                    && self.declared_types[source_module.id.0].contains_key(&submodule.name)
                {
                    self.diagnostics.push(Diagnostic::new(
                        submodule.syntax.span.clone(),
                        format!(
                            "module `{}` conflicts with a type of the same name; use `companion` to add type items",
                            submodule.name
                        ),
                    ));
                }
            }
        }
        self.merge_companion_blocks(program);
        self.collect_blanket_companions(program);
        self.collect_detached_companions(program);
        self.collect_reexports(program);
    }

    /// Resolves the target of a detached companion block with no members, in
    /// the block's scope. A member carries a resolved copy of the target, so
    /// a block with members needs none.
    fn resolve_memberless_companion_target(
        &mut self,
        program: &Program,
        block: &crate::SourceModule,
    ) {
        if !blanket_member_bindings(&block.syntax.items).is_empty() {
            return;
        }
        let Some(submodule) = block.parent.and_then(|parent| {
            find_submodule(&program.module(parent).syntax.items, |submodule| {
                program.child_module(submodule.syntax.id) == Some(block.id)
            })
        }) else {
            return;
        };
        let Some(target) = &submodule.companion_target else {
            return;
        };
        let generics = staple_syntax::GenericParameters {
            syntax: submodule
                .generics_syntax
                .clone()
                .unwrap_or_else(staple_syntax::Syntax::compiler),
            parameters: submodule.type_parameters.clone(),
            trait_bounds: submodule.trait_bounds.clone(),
            subtype_bounds: submodule.subtype_bounds.clone(),
            equality_bounds: submodule.equality_bounds.clone(),
            sized_relaxations: submodule.sized_relaxations.clone(),
        };
        self.push_type_parameter_scope();
        self.resolve_value_generics(&generics, true);
        self.resolve_type(target);
        self.pop_type_parameter_scope();
        self.memberless_companion_targets
            .insert(block.id, target.clone());
    }

    /// Collects the members of every detached companion block. Which type
    /// each belongs to is known once the blocks' targets are resolved.
    fn collect_detached_companions(&mut self, program: &Program) {
        for module in program.modules().iter().filter(|module| module.companion) {
            if module.namespace {
                self.type_namespaces.insert(module.id);
            }
            if let Some(parent) = module.parent {
                self.companion_parents.insert(module.id, parent);
            }
            if let Some(namespace) = module.companion_namespace {
                self.namespace_blocks
                    .entry(namespace)
                    .or_default()
                    .push(module.id);
            }
        }
        for block in program.modules().iter().filter(|module| module.detached) {
            let declaring_module = block.parent.expect("a companion block has a parent");
            let mut values = self.module_values[block.id.0]
                .iter()
                .map(|(name, symbol)| (name.clone(), *symbol))
                .collect::<Vec<_>>();
            values.sort_by_key(|(_, symbol)| symbol.0);
            for (name, symbol) in values {
                let public = self.interfaces[block.id.0].values.contains_key(&name);
                self.detached_companion_members
                    .entry(name)
                    .or_default()
                    .push(ResolvedDetachedMember {
                        symbol,
                        declaring_module,
                        public,
                    });
            }
        }
    }

    /// Collects the members of every blanket companion block. Several blocks
    /// may declare the same name; the checker rejects any two whose bounds a
    /// type could satisfy at once.
    fn collect_blanket_companions(&mut self, program: &Program) {
        for block in program.modules().iter().filter(|module| module.blanket) {
            let declaring_module = block.parent.expect("a companion block has a parent");
            let mut values = self.module_values[block.id.0]
                .iter()
                .map(|(name, symbol)| (name.clone(), *symbol))
                .collect::<Vec<_>>();
            values.sort_by_key(|(_, symbol)| symbol.0);
            for (name, symbol) in values {
                let public = self.interfaces[block.id.0].values.contains_key(&name);
                self.blanket_companion_members
                    .entry(name)
                    .or_default()
                    .push(ResolvedBlanketMember {
                        symbol,
                        declaring_module,
                        public,
                        parameter: None,
                    });
            }
        }
    }

    /// A blanket companion needs a trait bound on its parameter, and obeys
    /// the trait implementation orphan rule: its package must declare one of
    /// those traits, so packages cannot add competing members to the same
    /// external types. Also records each member's blanket parameter, which
    /// is known once the members' headers are resolved.
    fn validate_blanket_companions(&mut self, program: &Program) {
        for module in program.modules() {
            for item in &module.syntax.items {
                let Item::Submodule(submodule) = item else {
                    continue;
                };
                let Some(parameter) = submodule.blanket_parameter() else {
                    continue;
                };
                let Some(block) = program.child_module(submodule.syntax.id) else {
                    continue;
                };
                let on_parameter = |bound: &staple_syntax::TraitBound| {
                    bound.arguments.iter().any(|argument| {
                        matches!(argument, Type::Named(named) if named.namespace.is_none() && named.name == parameter)
                    })
                };
                if !submodule.trait_bounds.iter().any(on_parameter) {
                    self.diagnostics.push(Diagnostic::new(
                        submodule.syntax.span.clone(),
                        format!(
                            "a blanket companion needs a trait bound on `{parameter}`, such as `companion<{parameter} where Trait {parameter}> {parameter}`"
                        ),
                    ));
                    continue;
                }
                let members = blanket_member_bindings(&program.module(block).syntax.items);
                for binding in &members {
                    let Some(generics) = &binding.companion_generics else {
                        continue;
                    };
                    let id = generics
                        .parameters
                        .iter()
                        .find_map(|pattern| match pattern {
                            TypeParameterPattern::Binding(binding) if binding.name == parameter => {
                                self.type_parameters.get(&binding.syntax.id).copied()
                            }
                            _ => None,
                        });
                    let symbol = self.declared_symbols.get(&binding.syntax.id).copied();
                    if let Some(member) = self
                        .blanket_companion_members
                        .values_mut()
                        .flatten()
                        .find(|member| Some(member.symbol) == symbol)
                    {
                        member.parameter = id;
                    }
                }
                // Members carry resolved copies of the block's bounds.
                let Some(generics) = members
                    .iter()
                    .find_map(|binding| binding.companion_generics.as_ref())
                else {
                    continue;
                };
                let package = program.package_of(block);
                let local = generics
                    .trait_bounds
                    .iter()
                    .filter(|bound| on_parameter(bound))
                    .filter_map(|bound| self.trait_references.get(&bound.trait_name.syntax.id))
                    .filter_map(|trait_id| self.trait_modules.get(trait_id))
                    .any(|trait_module| program.package_of(*trait_module) == package);
                if !local {
                    self.diagnostics.push(Diagnostic::new(
                        submodule.syntax.span.clone(),
                        format!(
                            "a blanket companion must bound `{parameter}` by a trait defined in the current package"
                        ),
                    ));
                }
            }
        }
    }

    /// A type's `companion` blocks are separate modules, so each keeps its
    /// imports to itself, but together they form the type's one namespace:
    /// every block's members are reachable through the type, and a name may
    /// be declared by only one of them.
    fn merge_companion_blocks(&mut self, program: &Program) {
        let mut groups = BTreeMap::<ModuleId, Vec<ModuleId>>::new();
        for module in program.modules().iter().filter(|module| module.companion) {
            groups
                .entry(program.companion_primary(module.id))
                .or_default()
                .push(module.id);
        }
        for blocks in groups.into_values().filter(|blocks| blocks.len() > 1) {
            let mut declared = HashSet::new();
            for block in &blocks {
                let mut values = self.module_values[block.0]
                    .iter()
                    .map(|(name, symbol)| (name.clone(), *symbol))
                    .collect::<Vec<_>>();
                values.sort_by_key(|(_, symbol)| symbol.0);
                for (name, symbol) in values {
                    if !declared.insert(name.clone()) {
                        self.diagnostics.push(Diagnostic::new(
                            self.symbol_declaration_spans[&symbol].clone(),
                            format!("duplicate definition of `{name}`"),
                        ));
                    }
                }
            }
            let mut interface = Interface::default();
            let mut package_interface = Interface::default();
            for block in &blocks {
                merge_interface(&mut interface, &self.interfaces[block.0]);
                merge_interface(&mut package_interface, &self.package_interfaces[block.0]);
            }
            for block in &blocks {
                self.interfaces[block.0] = interface.clone();
                self.package_interfaces[block.0] = package_interface.clone();
            }
        }
    }

    fn register_type_declaration(
        &mut self,
        module: ModuleId,
        declaration: &TypeDeclaration,
        top_level: bool,
        allocating_handle: bool,
    ) -> TypeId {
        let id = TypeId(self.type_declarations.len());
        self.type_ids_by_syntax.insert(declaration.syntax.id, id);
        // A block-scoped type's name is only ever looked up through
        // `block_types` (installed by `declare_block_type`), never through
        // this module-wide map — inserting it here too would make sibling
        // blocks reusing the same type name collide with each other, the
        // same way block-scoped `mod` avoids `children[parent]`.
        if top_level
            && self.declared_types[module.0]
                .insert(declaration.name.clone(), id)
                .is_some()
        {
            self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                format!("duplicate type definition of `{}`", declaration.name),
            ));
        }
        self.type_declarations.insert(id, declaration.clone());
        self.type_modules.insert(id, module);
        if (declaration.kind().is_wrapper() && declaration.underlying().is_some())
            || declaration.kind() == staple_syntax::TypeDeclarationKind::Singleton
            || allocating_handle
        {
            let symbol = SymbolId(self.next_symbol_id);
            self.next_symbol_id += 1;
            self.symbol_owners.insert(symbol, None);
            self.symbol_modules.insert(symbol, module);
            self.symbol_declarations
                .insert(symbol, declaration.syntax.id);
            self.symbol_declaration_spans
                .insert(symbol, declaration.syntax.span.clone());
            self.type_constructor_symbols.insert(id, symbol);
            if top_level {
                self.module_values[module.0].insert(declaration.name.clone(), symbol);
            }
            if declaration.kind() == staple_syntax::TypeDeclarationKind::Singleton {
                self.singleton_values.insert(symbol, id);
            } else {
                self.constructors.insert(symbol, id);
            }
            // Calling a `from` type's constructor is the same introduction
            // its implicit conversion performs, so it shares the type's
            // visibility; destructuring still requires the representation.
            let constructor_visibility = match declaration.kind() {
                staple_syntax::TypeDeclarationKind::Singleton
                | staple_syntax::TypeDeclarationKind::From => declaration.visibility,
                _ if allocating_handle => declaration.visibility,
                _ => declaration.representation_visibility(),
            };
            if constructor_visibility != Visibility::Private {
                self.insert_visible_value(
                    module,
                    &declaration.name,
                    symbol,
                    constructor_visibility,
                    declaration.syntax.span.clone(),
                );
            }
        }
        let qualified = if self.multiple_modules {
            format!(
                "{}.{}",
                self.module_symbol_prefixes[module.0], declaration.name
            )
        } else {
            declaration.name.clone()
        };
        self.type_names.insert(id, qualified);
        if declaration.visibility != Visibility::Private {
            self.package_interfaces[module.0]
                .types
                .insert(declaration.name.clone(), id);
            if declaration.visibility == Visibility::Public {
                self.interfaces[module.0]
                    .types
                    .insert(declaration.name.clone(), id);
            }
        }
        id
    }

    fn build_definition_context_values(&mut self, program: &Program) {
        self.definition_context_values = self.module_values.clone();
        self.definition_context_types = self.declared_types.clone();
        self.definition_context_traits = self.declared_traits.clone();
        self.definition_context_namespaces = (0..program.modules().len())
            .map(|_| HashMap::new())
            .collect();
        let mut explicit_names = vec![HashSet::<String>::new(); program.modules().len()];
        // Unlike an ordinary inline module, a companion block sees the
        // declarations of the module it is written in without spelling
        // `use super.*`. The type's other blocks are reached through the
        // type, like any other module's.
        for module in program.modules() {
            if module.companion
                && let Some(parent) = module.parent
            {
                {
                    let source = parent;
                    self.definition_context_values[module.id.0]
                        .extend(self.module_values[source.0].clone());
                    self.definition_context_types[module.id.0]
                        .extend(self.declared_types[source.0].clone());
                    self.definition_context_traits[module.id.0]
                        .extend(self.declared_traits[source.0].clone());
                }
            }
        }
        for module in program.modules() {
            for (namespace, target) in program.root_qualified_modules(module.id) {
                self.definition_context_namespaces[module.id.0]
                    .insert(namespace.to_owned(), target);
            }
            for item in &module.syntax.items {
                if let Item::Submodule(submodule) = item
                    && let Some(child) = namespace_child(program, submodule)
                {
                    self.definition_context_namespaces[module.id.0]
                        .insert(submodule.name.clone(), child);
                }
            }
            for (name, namespace, _) in program.type_namespaces(module.id) {
                self.definition_context_namespaces[module.id.0].insert(name, namespace);
            }
        }
        // A companion also sees the parent's submodule namespaces, the same
        // as it sees the parent's values and types above. The companion's
        // own namespaces take priority over the parent's on a name clash.
        for module in program.modules() {
            if module.companion
                && let Some(parent) = module.parent
            {
                let own = std::mem::take(&mut self.definition_context_namespaces[module.id.0]);
                let mut namespaces = self.definition_context_namespaces[parent.0].clone();
                namespaces.extend(own);
                self.definition_context_namespaces[module.id.0] = namespaces;
            }
        }
        for module in program.modules() {
            for item in &module.syntax.items {
                let Item::UseDeclaration(use_) = item else {
                    continue;
                };
                let Some(imported) = program.imported_module(use_.syntax.id) else {
                    continue;
                };
                let interface = self.visible_interface(module.id, imported, use_.visibility);
                let explicit = &mut explicit_names[module.id.0];
                match self.use_kind(use_) {
                    UseKind::Dotted => {}
                    UseKind::Glob => {
                        explicit.extend(interface.traits.keys().cloned());
                        explicit.extend(interface.macros.keys().cloned());
                        self.definition_context_values[module.id.0]
                            .extend(interface.values.clone());
                        self.definition_context_types[module.id.0].extend(interface.types.clone());
                        self.definition_context_traits[module.id.0]
                            .extend(interface.traits.clone());
                        self.definition_context_namespaces[module.id.0]
                            .extend(interface.namespaces.clone());
                    }
                    UseKind::Selected(names) => {
                        for import in names {
                            let alias = import.alias().to_owned();
                            explicit.insert(alias.clone());
                            if let Some(symbol) = interface.values.get(&import.name) {
                                self.definition_context_values[module.id.0]
                                    .insert(alias.clone(), *symbol);
                            }
                            if let Some(ty) = interface.types.get(&import.name) {
                                self.definition_context_types[module.id.0]
                                    .insert(alias.clone(), *ty);
                            }
                            if let Some(id) = interface.traits.get(&import.name) {
                                self.definition_context_traits[module.id.0]
                                    .insert(alias.clone(), *id);
                            }
                            if let Some(namespace) = interface.namespaces.get(&import.name) {
                                self.definition_context_namespaces[module.id.0]
                                    .insert(alias, *namespace);
                            }
                        }
                    }
                    UseKind::Renamed { item, alias } => {
                        explicit.insert(alias.clone());
                        if let Some(symbol) = interface.values.get(&item) {
                            self.definition_context_values[module.id.0]
                                .insert(alias.clone(), *symbol);
                        }
                        if let Some(ty) = interface.types.get(&item) {
                            self.definition_context_types[module.id.0].insert(alias.clone(), *ty);
                        }
                        if let Some(id) = interface.traits.get(&item) {
                            self.definition_context_traits[module.id.0].insert(alias.clone(), *id);
                        }
                        if let Some(namespace) = interface.namespaces.get(&item) {
                            self.definition_context_namespaces[module.id.0]
                                .insert(alias.clone(), *namespace);
                        }
                    }
                    UseKind::Namespace => {
                        if let Some(name) = use_.path.last() {
                            self.definition_context_namespaces[module.id.0]
                                .insert(name.clone(), imported);
                        }
                    }
                }
            }
        }
        // A companion block also sees its defining module's imports, beneath
        // its own. Parents precede their children in module order.
        for module in program.modules() {
            if module.companion
                && let Some(parent) = module.parent
            {
                let (id, parent) = (module.id.0, parent.0);
                let mut values = self.definition_context_values[parent].clone();
                values.extend(std::mem::take(&mut self.definition_context_values[id]));
                self.definition_context_values[id] = values;
                let mut types = self.definition_context_types[parent].clone();
                types.extend(std::mem::take(&mut self.definition_context_types[id]));
                self.definition_context_types[id] = types;
                let mut traits = self.definition_context_traits[parent].clone();
                traits.extend(std::mem::take(&mut self.definition_context_traits[id]));
                self.definition_context_traits[id] = traits;
                let mut namespaces = self.definition_context_namespaces[parent].clone();
                namespaces.extend(std::mem::take(&mut self.definition_context_namespaces[id]));
                self.definition_context_namespaces[id] = namespaces;
                let inherited = explicit_names[parent].clone();
                explicit_names[id].extend(inherited);
            }
        }
        // Core and prelude items come last and only fill names the module
        // neither defines nor imports explicitly, in any namespace, matching
        // how the module's own body resolves them.
        let mut implicit = Vec::new();
        if let Some(core) = program.standard_library_core() {
            implicit.push((core, false));
        }
        if let Some(prelude) = program.standard_library_prelude() {
            implicit.push((prelude, true));
        }
        for module in program.modules() {
            let id = module.id.0;
            let mut bound = std::mem::take(&mut explicit_names[id]);
            bound.extend(self.definition_context_values[id].keys().cloned());
            bound.extend(self.definition_context_types[id].keys().cloned());
            bound.extend(self.definition_context_namespaces[id].keys().cloned());
            bound.extend(self.declared_traits[id].keys().cloned());
            bound.extend(self.declared_macros[id].keys().cloned());
            if module.companion
                && let Some(parent) = module.parent
            {
                bound.extend(self.declared_traits[parent.0].keys().cloned());
                bound.extend(self.declared_macros[parent.0].keys().cloned());
            }
            for &(source, needs_prelude) in &implicit {
                if module.id == source || (needs_prelude && !program.module_uses_prelude(module.id))
                {
                    continue;
                }
                let interface = &self.interfaces[source.0];
                for (name, symbol) in &interface.values {
                    if !bound.contains(name) {
                        self.definition_context_values[id].insert(name.clone(), *symbol);
                    }
                }
                for (name, ty) in &interface.types {
                    if !bound.contains(name) {
                        self.definition_context_types[id].insert(name.clone(), *ty);
                    }
                }
                for (name, namespace) in &interface.namespaces {
                    if !bound.contains(name) {
                        self.definition_context_namespaces[id].insert(name.clone(), *namespace);
                    }
                }
                for (name, trait_id) in &interface.traits {
                    if !bound.contains(name) {
                        self.definition_context_traits[id].insert(name.clone(), *trait_id);
                    }
                }
            }
        }
    }

    fn allocate_symbol(&mut self, binding: &Binding) -> SymbolId {
        let symbol = SymbolId(self.next_symbol_id);
        self.next_symbol_id += 1;
        self.declared_symbols.insert(binding.syntax.id, symbol);
        self.symbol_declarations.insert(symbol, binding.syntax.id);
        self.symbol_declaration_spans
            .insert(symbol, binding.syntax.span.clone());
        self.binding_type_parameters
            .insert(binding.syntax.id, binding.all_type_parameters());
        self.binding_trait_bounds
            .insert(binding.syntax.id, binding.all_trait_bounds());
        self.binding_subtype_bounds
            .insert(binding.syntax.id, binding.all_subtype_bounds());
        self.binding_equality_bounds
            .insert(binding.syntax.id, binding.all_equality_bounds());
        self.symbols.insert(binding.syntax.id, symbol);
        self.symbol_owners.insert(symbol, None);
        self.symbol_modules.insert(symbol, self.current_module);
        if binding.mutable {
            self.mutable_symbols.insert(symbol);
            self.mutable_annotations.insert(symbol);
        }
        if binding.signal {
            self.signal_symbols.insert(symbol);
        }
        if binding.kind == BindingKind::Const {
            self.const_symbols.insert(symbol);
        }
        symbol
    }

    fn allocate_pattern_symbols(&mut self, pattern: &Pattern) {
        match pattern {
            Pattern::Wildcard(_)
            | Pattern::StringLiteral(_)
            | Pattern::CharLiteral(_)
            | Pattern::Splice(_) => {}
            Pattern::Binding(binding) => {
                let symbol = SymbolId(self.next_symbol_id);
                self.next_symbol_id += 1;
                self.declared_symbols.insert(binding.syntax.id, symbol);
                self.symbol_declarations.insert(symbol, binding.syntax.id);
                self.symbol_declaration_spans
                    .insert(symbol, binding.syntax.span.clone());
                self.symbols.insert(binding.syntax.id, symbol);
                self.symbol_owners.insert(symbol, None);
                self.symbol_modules.insert(symbol, self.current_module);
                if binding.mutable {
                    self.mutable_symbols.insert(symbol);
                    self.mutable_annotations.insert(symbol);
                }
            }
            Pattern::At(at) => {
                let binding = &at.binding;
                let symbol = SymbolId(self.next_symbol_id);
                self.next_symbol_id += 1;
                self.declared_symbols.insert(binding.syntax.id, symbol);
                self.symbol_declarations.insert(symbol, binding.syntax.id);
                self.symbol_declaration_spans
                    .insert(symbol, binding.syntax.span.clone());
                self.symbols.insert(binding.syntax.id, symbol);
                self.symbol_owners.insert(symbol, None);
                self.symbol_modules.insert(symbol, self.current_module);
                if binding.mutable {
                    self.mutable_symbols.insert(symbol);
                    self.mutable_annotations.insert(symbol);
                }
                self.allocate_pattern_symbols(&at.pattern);
            }
            Pattern::Product(product) => {
                for element in &product.elements {
                    self.allocate_pattern_symbols(element);
                }
            }
            Pattern::Nominal(pattern) => self.allocate_pattern_symbols(&pattern.argument),
        }
    }

    fn insert_visible_value(
        &mut self,
        module: ModuleId,
        name: &str,
        symbol: SymbolId,
        visibility: Visibility,
        span: Span,
    ) {
        self.package_interfaces[module.0]
            .values
            .insert(name.to_owned(), symbol);
        if visibility != Visibility::Public {
            return;
        }
        self.insert_public_value(module, name, symbol, span);
    }

    fn insert_public_value(&mut self, module: ModuleId, name: &str, symbol: SymbolId, span: Span) {
        let previous = self.interfaces[module.0]
            .values
            .insert(name.to_owned(), symbol);
        if previous.is_some() {
            self.diagnostics.push(Diagnostic::new(
                span.clone(),
                format!("duplicate definition of `{name}`"),
            ));
        }
    }

    fn install_imports(&mut self, program: &Program, module: ModuleId) {
        for item in &program.module(module).syntax.items {
            if let Item::UseDeclaration(declaration) = item {
                self.install_import(declaration);
            }
        }
    }

    fn is_ancestor(&self, ancestor: ModuleId, mut module: ModuleId) -> bool {
        while let Some(&parent) = self.module_parents.get(&module) {
            if parent == ancestor {
                return true;
            }
            module = parent;
        }
        false
    }

    fn same_package(&self, left: ModuleId, right: ModuleId) -> bool {
        self.module_packages[left.0]
            .zip(self.module_packages[right.0])
            .is_some_and(|(left, right)| left == right)
    }

    fn representation_visible(&self, id: TypeId, from: ModuleId) -> bool {
        let declaration = &self.type_declarations[&id];
        let visibility = if declaration.kind() == staple_syntax::TypeDeclarationKind::Singleton {
            declaration.visibility
        } else {
            declaration.representation_visibility()
        };
        let Some(defining) = self.type_modules.get(&id).copied() else {
            return false;
        };
        visibility == Visibility::Public
            || (visibility == Visibility::Package && self.same_package(defining, from))
            || defining == from
            || self.is_ancestor(defining, from)
    }

    fn visible_interface(
        &self,
        importing: ModuleId,
        imported: ModuleId,
        import_visibility: Visibility,
    ) -> Interface {
        if import_visibility == Visibility::Public {
            self.interfaces[imported.0].clone()
        } else if self.is_ancestor(imported, importing) {
            self.local_interface(imported)
        } else if self.same_package(importing, imported) {
            self.package_interfaces[imported.0].clone()
        } else {
            self.interfaces[imported.0].clone()
        }
    }

    fn qualified_interface(&self, module: ModuleId) -> &Interface {
        if self.same_package(self.current_module, module) {
            &self.package_interfaces[module.0]
        } else {
            &self.interfaces[module.0]
        }
    }

    fn install_import(&mut self, declaration: &UseDeclaration) {
        let Some(imported) = self
            .imported_module_ids
            .get(&declaration.syntax.id)
            .copied()
        else {
            return;
        };
        let interface =
            self.visible_interface(self.current_module, imported, declaration.visibility);
        if self.use_kind(declaration) == UseKind::Glob {
            self.record_private_glob_items(imported, declaration, &interface);
        }
        // Only a namespace import's final path component actually names the
        // imported module (`io` in `use std.io`). For selected, renamed, and
        // dotted item imports the final component is an item name (`println`
        // in `use std.io.println`), so associating it with the containing
        // module would make go-to-definition on the item also jump to that
        // module's `pub mod` line.
        if self.use_kind(declaration) == UseKind::Namespace
            && let Some(name) = declaration.path.last()
        {
            self.import_definitions
                .entry((declaration.syntax.id, name.clone()))
                .or_default()
                .push(DefinitionId::Module(imported));
        }
        match self.use_kind(declaration) {
            UseKind::Dotted => {}
            UseKind::Namespace => {
                let name = declaration
                    .path
                    .last()
                    .expect("use path is nonempty")
                    .clone();
                if self
                    .namespaces
                    .last_mut()
                    .expect("resolver namespace scope")
                    .insert(name.clone(), imported)
                    .is_some()
                    || self.current_scope().contains_key(&name)
                {
                    self.duplicate_import(&name, declaration.syntax.span.clone());
                }
            }
            UseKind::Glob => {
                for (name, symbol) in interface.values.clone() {
                    self.insert_imported_value(name, symbol, declaration.syntax.span.clone());
                }
                for (name, ty) in interface.types.clone() {
                    self.insert_imported_type(name, ty, declaration.syntax.span.clone());
                }
                for (name, macro_id) in interface.macros.clone() {
                    self.insert_imported_macro(name, macro_id, declaration.syntax.span.clone());
                }
                for (name, trait_id) in interface.traits.clone() {
                    self.insert_imported_trait(name, trait_id, declaration.syntax.span.clone());
                }
                for (name, namespace) in interface.namespaces.clone() {
                    if interface.types.contains_key(&name) {
                        if self
                            .namespaces
                            .last_mut()
                            .expect("resolver namespace scope")
                            .insert(name.clone(), namespace)
                            .is_some()
                        {
                            self.duplicate_import(&name, declaration.syntax.span.clone());
                        }
                    } else {
                        self.insert_imported_namespace(
                            name,
                            namespace,
                            declaration.syntax.span.clone(),
                        );
                    }
                }
            }
            UseKind::Selected(names) => {
                for import in names {
                    if self
                        .compile_time_items
                        .contains(&(imported, import.name.clone()))
                    {
                        continue;
                    }
                    let alias = import.alias().to_owned();
                    self.record_import_definitions(
                        declaration.syntax.id,
                        &import.name,
                        &alias,
                        &interface,
                    );
                    self.install_selected(
                        &interface,
                        &import.name,
                        &alias,
                        declaration.syntax.span.clone(),
                    );
                    if let Some(namespace) = self
                        .additional_imported_namespaces
                        .get(&declaration.syntax.id)
                        .copied()
                        && interface.namespaces.get(&import.name) != Some(&namespace)
                    {
                        self.insert_imported_namespace(
                            alias.clone(),
                            namespace,
                            declaration.syntax.span.clone(),
                        );
                        self.import_definitions
                            .entry((declaration.syntax.id, alias))
                            .or_default()
                            .push(DefinitionId::Module(namespace));
                    }
                }
            }
            UseKind::Renamed { item, alias } => {
                if self.compile_time_items.contains(&(imported, item.clone())) {
                    return;
                }
                self.record_import_definitions(declaration.syntax.id, &item, &alias, &interface);
                self.install_selected(&interface, &item, &alias, declaration.syntax.span.clone());
            }
        }
    }

    fn use_kind(&self, declaration: &UseDeclaration) -> UseKind {
        self.resolved_use_kinds
            .get(&declaration.syntax.id)
            .cloned()
            .unwrap_or_else(|| declaration.kind.clone())
    }

    fn record_import_definitions(
        &mut self,
        syntax: SyntaxId,
        item: &str,
        alias: &str,
        interface: &Interface,
    ) {
        let mut definitions = Vec::new();
        if let Some(symbol) = interface.values.get(item).copied() {
            for member in [symbol] {
                if let Some(ty) = self
                    .constructors
                    .get(&member)
                    .or_else(|| self.singleton_values.get(&member))
                    .copied()
                {
                    definitions.push(DefinitionId::Type(ty));
                } else {
                    definitions.push(DefinitionId::Symbol(member));
                }
            }
        }
        if let Some(ty) = interface.types.get(item).copied() {
            definitions.push(DefinitionId::Type(ty));
        }
        if let Some(trait_id) = interface.traits.get(item).copied() {
            definitions.push(DefinitionId::Trait(trait_id));
        }
        if let Some(macros) = interface.macros.get(item) {
            definitions.extend(macros.iter().copied().map(DefinitionId::Macro));
        }
        if let Some(module) = interface.namespaces.get(item).copied() {
            definitions.push(DefinitionId::Module(module));
        }
        let mut seen = HashSet::new();
        definitions.retain(|definition| seen.insert(*definition));
        for name in [item, alias] {
            self.import_definitions
                .entry((syntax, name.to_owned()))
                .or_default()
                .extend(definitions.iter().copied());
        }
    }

    fn install_child_namespaces(&mut self, program: &Program, module: ModuleId) {
        for item in &program.module(module).syntax.items {
            let Item::Submodule(submodule) = item else {
                continue;
            };
            let Some(child) = namespace_child(program, submodule) else {
                continue;
            };
            let previous = self
                .namespaces
                .last_mut()
                .expect("resolver namespace scope")
                .insert(submodule.name.clone(), child);
            if previous.is_some_and(|previous| previous != child) {
                self.duplicate_import(&submodule.name, submodule.syntax.span.clone());
            }
        }
        for (name, namespace, _) in program.type_namespaces(module) {
            self.namespaces
                .last_mut()
                .expect("resolver namespace scope")
                .insert(name, namespace);
        }
    }

    fn install_root_namespaces(&mut self, program: &Program, module: ModuleId) {
        for (namespace, target) in program.root_qualified_modules(module) {
            self.namespaces
                .last_mut()
                .expect("resolver namespace scope")
                .insert(namespace.to_owned(), target);
        }
    }

    fn local_interface(&self, module: ModuleId) -> Interface {
        Interface {
            values: self.module_values[module.0].clone(),
            types: self.declared_types[module.0].clone(),
            macros: self.declared_macros[module.0].clone(),
            traits: self.declared_traits[module.0].clone(),
            namespaces: self.interfaces[module.0].namespaces.clone(),
        }
    }

    fn record_private_glob_items(
        &mut self,
        module: ModuleId,
        declaration: &staple_syntax::UseDeclaration,
        imported: &Interface,
    ) {
        let local = self.local_interface(module);
        let module_name = declaration.path.join(".");
        for name in local.values.keys() {
            if !imported.values.contains_key(name) {
                add_private_candidate(&mut self.private_glob_values, name, &module_name);
            }
        }
        for name in local.macros.keys() {
            if !imported.macros.contains_key(name) {
                add_private_candidate(&mut self.private_glob_values, name, &module_name);
            }
        }
        for name in local.types.keys() {
            if !imported.types.contains_key(name) {
                add_private_candidate(&mut self.private_glob_types, name, &module_name);
            }
        }
        for name in local.traits.keys() {
            if !imported.traits.contains_key(name) {
                add_private_candidate(&mut self.private_glob_traits, name, &module_name);
            }
        }
    }

    fn install_prelude(&mut self, program: &Program, module: ModuleId) {
        let Some(core) = program.standard_library_core() else {
            return;
        };
        if module == core {
            return;
        }
        self.prelude_values = self.interfaces[core.0].values.clone();
        self.prelude_types = self.interfaces[core.0].types.clone();
        self.prelude_macros = self.interfaces[core.0].macros.clone();
        self.prelude_traits = self.interfaces[core.0].traits.clone();
        self.prelude_namespaces = self.interfaces[core.0].namespaces.clone();
        if program.module_uses_prelude(module)
            && let Some(prelude) = program.standard_library_prelude()
            && module != prelude
        {
            self.prelude_values
                .extend(self.interfaces[prelude.0].values.clone());
            self.prelude_types
                .extend(self.interfaces[prelude.0].types.clone());
            self.prelude_macros
                .extend(self.interfaces[prelude.0].macros.clone());
            self.prelude_traits
                .extend(self.interfaces[prelude.0].traits.clone());
            self.prelude_namespaces
                .extend(self.interfaces[prelude.0].namespaces.clone());
        }
        self.standard_index_traits = ["Index", "MutateIndex"]
            .iter()
            .filter_map(|name| self.prelude_traits.get(*name).copied())
            .collect();
    }

    /// Drops every implicitly imported (core and prelude) item whose name the
    /// module defines itself or imports explicitly, in any namespace. A local
    /// `type List` therefore hides the prelude's `List` type, constructor, and
    /// companion namespace together, rather than only the item of the same
    /// kind. Runs once the module's own items and imports are installed, and
    /// only then makes the surviving prelude traits' methods visible.
    fn shadow_prelude(&mut self, namespaces: HashSet<String>) {
        let module = self.current_module.0;
        let mut bound = namespaces;
        bound.extend(
            self.scopes
                .iter()
                .flat_map(HashMap::keys)
                .chain(self.declared_types[module].keys())
                .chain(self.imported_types.iter().flat_map(HashMap::keys))
                .chain(self.declared_traits[module].keys())
                .chain(self.imported_traits.iter().flat_map(HashMap::keys))
                .chain(self.declared_macros[module].keys())
                .chain(self.imported_macros.iter().flat_map(HashMap::keys))
                .cloned(),
        );
        self.prelude_values.retain(|name, _| !bound.contains(name));
        self.prelude_types.retain(|name, _| !bound.contains(name));
        self.prelude_macros.retain(|name, _| !bound.contains(name));
        self.prelude_traits.retain(|name, _| !bound.contains(name));
        self.prelude_namespaces
            .retain(|name, _| !bound.contains(name));
        for trait_id in self.prelude_traits.values().copied().collect::<Vec<_>>() {
            self.add_visible_trait_methods(trait_id);
        }
    }

    fn install_selected(&mut self, interface: &Interface, item: &str, local: &str, span: Span) {
        // Report a clash with this module's own definition once, and install
        // no part of the import, so the local item keeps its name intact.
        if self.defined_locally(local) {
            self.duplicate_import(local, span);
            return;
        }
        let mut found = false;
        if let Some(symbol) = interface.values.get(item).copied() {
            found = true;
            self.insert_imported_value(local.to_owned(), symbol, span.clone());
        }
        if let Some(ty) = interface.types.get(item).copied() {
            found = true;
            self.insert_imported_type(local.to_owned(), ty, span.clone());
        }
        if let Some(macro_id) = interface.macros.get(item).cloned() {
            found = true;
            self.insert_imported_macro(local.to_owned(), macro_id, span.clone());
        }
        if let Some(trait_id) = interface.traits.get(item).copied() {
            found = true;
            self.insert_imported_trait(local.to_owned(), trait_id, span.clone());
        }
        if let Some(namespace) = interface.namespaces.get(item).copied() {
            found = true;
            if interface.types.contains_key(item) {
                if self
                    .namespaces
                    .last_mut()
                    .expect("resolver namespace scope")
                    .insert(local.to_owned(), namespace)
                    .is_some()
                {
                    self.duplicate_import(local, span.clone());
                }
            } else {
                self.insert_imported_namespace(local.to_owned(), namespace, span.clone());
            }
        }
        if !found {
            self.diagnostics.push(Diagnostic::new(
                span,
                format!("module has no public item named `{item}`"),
            ));
        }
    }

    fn insert_imported_value(&mut self, name: String, symbol: SymbolId, span: Span) {
        if self.current_scope().contains_key(&name)
            || self
                .namespaces
                .iter()
                .skip(self.inherited_layers)
                .any(|frame| frame.contains_key(&name))
        {
            self.duplicate_import(&name, span);
        } else {
            self.current_scope_mut().insert(name, symbol);
        }
    }

    fn insert_imported_type(&mut self, name: String, ty: TypeId, span: Span) {
        if self.declared_types[self.current_module.0].contains_key(&name)
            || self
                .block_types
                .last()
                .is_some_and(|frame| frame.contains_key(&name))
            || self
                .imported_types
                .last_mut()
                .expect("resolver type import scope")
                .insert(name.clone(), ty)
                .is_some()
        {
            self.duplicate_import(&name, span);
        }
    }

    fn insert_imported_macro(&mut self, name: String, id: Vec<MacroId>, span: Span) {
        if self.current_scope().contains_key(&name)
            || self
                .namespaces
                .iter()
                .skip(self.inherited_layers)
                .any(|frame| frame.contains_key(&name))
            || self
                .imported_macros
                .last_mut()
                .expect("resolver macro import scope")
                .insert(name.clone(), id)
                .is_some()
        {
            self.duplicate_import(&name, span);
        }
    }

    fn insert_imported_trait(&mut self, name: String, id: TraitId, span: Span) {
        if self.declared_traits[self.current_module.0].contains_key(&name)
            || self
                .imported_traits
                .last_mut()
                .expect("resolver trait import scope")
                .insert(name.clone(), id)
                .is_some()
        {
            self.duplicate_import(&name, span);
        } else {
            self.add_visible_trait_methods(id);
        }
    }

    fn insert_imported_namespace(&mut self, name: String, module: ModuleId, span: Span) {
        if self
            .namespaces
            .last_mut()
            .expect("resolver namespace scope")
            .insert(name.clone(), module)
            .is_some()
            || self.current_scope().contains_key(&name)
        {
            self.duplicate_import(&name, span);
        }
    }

    fn install_local_traits(&mut self, module: ModuleId) {
        for trait_id in self.declared_traits[module.0]
            .values()
            .copied()
            .collect::<Vec<_>>()
        {
            self.add_visible_trait_methods(trait_id);
        }
    }

    fn add_visible_trait_methods(&mut self, trait_id: TraitId) {
        let methods = self.traits[&trait_id].methods.clone();
        for method in methods {
            let name = self.trait_methods[&method].name.clone();
            let candidates = self.visible_trait_methods.entry(name).or_default();
            if !candidates.contains(&method) {
                candidates.push(method);
            }
        }
    }

    fn duplicate_import(&mut self, name: &str, span: Span) {
        let message = if self.defined_locally(name) {
            format!(
                "import of `{name}` conflicts with a definition of the same name in this module"
            )
        } else {
            format!("duplicate import of `{name}`")
        };
        self.diagnostics.push(Diagnostic::new(span, message));
    }

    /// Whether an import being installed at module level clashes with an
    /// item the current module itself defines. Block-level imports may still
    /// shadow module-level values.
    fn defined_locally(&self, name: &str) -> bool {
        let module = self.current_module.0;
        self.scopes.len() == 1 + self.inherited_layers
            && (self.module_values[module].contains_key(name)
                || self.declared_types[module].contains_key(name)
                || self.declared_traits[module].contains_key(name)
                || self.declared_macros[module].contains_key(name))
    }

    fn predeclare_items(&mut self, items: &[Item]) {
        for item in items {
            match item {
                Item::ExternBlock(block) => {
                    for binding in &block.bindings {
                        self.declare_allocated(binding, None);
                    }
                }
                Item::Binding(binding)
                    if matches!(binding.kind, BindingKind::Def | BindingKind::Const) =>
                {
                    self.declare_allocated(binding, None);
                }
                Item::UseDeclaration(_)
                | Item::Modified(_)
                | Item::VisibilityMacroInvocation(_)
                | Item::VisibilitySplice(_)
                | Item::ItemSplice(_)
                | Item::Submodule(_)
                | Item::TypeDeclaration(_)
                | Item::MacroDeclaration(_)
                | Item::TraitDeclaration(_)
                | Item::TraitImplementation(_)
                | Item::Binding(_)
                | Item::PatternBinding(_)
                | Item::Assignment(_)
                | Item::Return(_)
                | Item::Break(_)
                | Item::Continue(_)
                | Item::Expression(_) => {}
            }
        }
        for item in items {
            let Item::TypeDeclaration(declaration) = item else {
                continue;
            };
            let Some(id) = self.declared_types[self.current_module.0]
                .get(&declaration.name)
                .copied()
            else {
                continue;
            };
            let Some(symbol) = self.type_constructor_symbols.get(&id).copied() else {
                continue;
            };
            if self.current_scope().contains_key(&declaration.name) {
                self.diagnostics.push(Diagnostic::new(
                    declaration.syntax.span.clone(),
                    format!("duplicate definition of `{}`", declaration.name),
                ));
            } else {
                self.current_scope_mut()
                    .insert(declaration.name.clone(), symbol);
            }
        }
    }

    fn record_visible_module_definitions(&mut self, module: ModuleId) {
        let mut visible = HashMap::<String, Vec<DefinitionId>>::new();
        let mut insert = |name: &str, definition: DefinitionId| {
            let definitions = visible.entry(name.to_owned()).or_default();
            if !definitions.contains(&definition) {
                definitions.push(definition);
            }
        };
        for (name, symbol) in self
            .current_scope()
            .iter()
            .chain(self.prelude_values.iter())
        {
            {
                let member = *symbol;
                insert(name, DefinitionId::Symbol(member));
            }
        }
        for (name, id) in self.declared_types[module.0]
            .iter()
            .chain(self.prelude_types.iter())
        {
            insert(name, DefinitionId::Type(*id));
        }
        for (name, id) in self.imported_types.iter().flatten() {
            insert(name, DefinitionId::Type(*id));
        }
        for (name, id) in self.declared_traits[module.0]
            .iter()
            .chain(self.prelude_traits.iter())
        {
            insert(name, DefinitionId::Trait(*id));
        }
        for (name, id) in self.imported_traits.iter().flatten() {
            insert(name, DefinitionId::Trait(*id));
        }
        for (name, ids) in self.declared_macros[module.0]
            .iter()
            .chain(self.prelude_macros.iter())
        {
            for id in ids {
                insert(name, DefinitionId::Macro(*id));
            }
        }
        for (name, ids) in self.imported_macros.iter().flatten() {
            for id in ids {
                insert(name, DefinitionId::Macro(*id));
            }
        }
        for (name, id) in &self.prelude_namespaces {
            insert(name, DefinitionId::Module(*id));
        }
        for (name, id) in self.namespaces.iter().flatten() {
            insert(name, DefinitionId::Module(*id));
        }
        for (name, ids) in &self.visible_trait_methods {
            for id in ids {
                insert(name, DefinitionId::TraitMethod(*id));
            }
        }
        self.visible_module_definitions[module.0] = visible;
    }

    fn resolve_type_declaration_body(&mut self, declaration: &TypeDeclaration) {
        self.push_type_parameter_scope();
        if declaration.representation_visibility() != Visibility::Private
            && !declaration
                .visibility
                .meets(declaration.representation_visibility())
        {
            self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                "representation visibility cannot exceed the type's visibility",
            ));
        }
        for parameter in &declaration.type_parameters {
            self.declare_type_parameter_pattern(parameter);
        }
        self.apply_sized_relaxations(&declaration.type_parameters, &declaration.sized_relaxations);
        for bound in &declaration.trait_bounds {
            if let Some(trait_id) = self.resolve_trait_name(&bound.trait_name) {
                self.trait_references.insert(bound.syntax.id, trait_id);
            }
            for argument in &bound.arguments {
                self.resolve_type(argument);
            }
        }
        for bound in &declaration.subtype_bounds {
            if let Some(id) = self.lookup_type_parameter(&bound.parameter.name) {
                self.type_parameters.insert(bound.syntax.id, id);
            } else {
                self.diagnostics.push(Diagnostic::new(
                    bound.parameter.syntax.span.clone(),
                    format!(
                        "unknown compile-time parameter `{}` in subtype bound",
                        bound.parameter.name
                    ),
                ));
            }
            self.resolve_type(&bound.supertype);
        }
        for bound in &declaration.equality_bounds {
            self.resolve_type(&bound.left);
            self.resolve_type(&bound.right);
        }
        if let Some(dependencies) = &declaration.resource_dependencies {
            if declaration.kind() == staple_syntax::TypeDeclarationKind::Alias {
                self.diagnostics.push(Diagnostic::new(
                    dependencies.syntax.span.clone(),
                    "a transparent alias cannot declare resource dependencies; declare them on the target type",
                ));
            }
            for resource in &dependencies.resources {
                if let Type::Named(named) = &resource.value_type
                    && named.namespace.is_none()
                    && self
                        .lookup_type_parameter(&named.name)
                        .is_some_and(|id| self.effect_parameters.contains(&id))
                {
                    self.diagnostics.push(Diagnostic::new(
                        resource.syntax.span.clone(),
                        "an effect variable cannot be a resource dependency",
                    ));
                    continue;
                }
                self.resolve_type(&resource.value_type);
                if declaration.visibility != Visibility::Private {
                    self.validate_type_visibility(
                        &resource.value_type,
                        declaration.visibility,
                        "resource dependency",
                    );
                }
            }
        }
        let mut defaulted_parameters = HashSet::new();
        for bound in &declaration.default_bounds {
            if let Some(id) = self.lookup_type_parameter(&bound.parameter.name) {
                self.type_parameters.insert(bound.syntax.id, id);
                if !defaulted_parameters.insert(id) {
                    self.diagnostics.push(Diagnostic::new(
                        bound.parameter.syntax.span.clone(),
                        format!(
                            "duplicate default type bound for compile-time parameter `{}`",
                            bound.parameter.name
                        ),
                    ));
                }
            } else {
                self.diagnostics.push(Diagnostic::new(
                    bound.parameter.syntax.span.clone(),
                    format!(
                        "unknown compile-time parameter `{}` in default type bound",
                        bound.parameter.name
                    ),
                ));
            }
            self.resolve_type(&bound.default);
        }
        if let Some(underlying) = declaration.underlying() {
            let previous = std::mem::take(&mut self.field_default_products);
            if declaration.kind().is_wrapper() {
                collect_field_default_products(underlying, &mut self.field_default_products);
            }
            self.resolve_type(underlying);
            self.field_default_products = previous;
            if declaration.representation_visibility() != Visibility::Private {
                self.validate_representation(underlying, declaration.representation_visibility());
            }
            // The implicit `Source -> Type` introduction is usable wherever
            // the type is, so its source must be at least as visible.
            if declaration.kind() == staple_syntax::TypeDeclarationKind::From
                && declaration.visibility != Visibility::Private
            {
                self.validate_type_visibility(underlying, declaration.visibility, "`from` source");
            }
        }
        if declaration.kind() == staple_syntax::TypeDeclarationKind::From
            && declaration.recursive_constructor
        {
            self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                "`@recursive_constructor` types must use `wrap`, not `from`",
            ));
        }
        self.pop_type_parameter_scope();
    }

    fn resolve_item(&mut self, item: &Item) {
        match item {
            Item::Modified(_)
            | Item::VisibilityMacroInvocation(_)
            | Item::VisibilitySplice(_)
            | Item::ItemSplice(_)
            | Item::UseDeclaration(_)
            | Item::Submodule(_) => {}
            Item::ExternBlock(block) => {
                for binding in &block.bindings {
                    self.resolve_binding(binding);
                }
            }
            Item::TypeDeclaration(declaration) => {
                self.resolve_type_declaration_body(declaration);
            }
            Item::MacroDeclaration(declaration) => {
                self.warning_facts.add_unresolved(&declaration.syntax.span);
                self.resolve_macro_declaration(declaration);
            }
            Item::TraitDeclaration(declaration) => {
                let Some(trait_id) = self.declared_traits[self.current_module.0]
                    .get(&declaration.name)
                    .copied()
                else {
                    return;
                };
                self.push_type_parameter_scope();
                for parameter in &declaration.type_parameters {
                    self.scope_allocated_type_parameter_pattern(parameter);
                }
                for prerequisite in &declaration.prerequisites {
                    if let Some(trait_id) = self.resolve_trait_name(&prerequisite.trait_name) {
                        self.trait_references
                            .insert(prerequisite.syntax.id, trait_id);
                    }
                    for argument in &prerequisite.arguments {
                        self.resolve_type(argument);
                    }
                }
                for bound in &declaration.equality_bounds {
                    self.resolve_type(&bound.left);
                    self.resolve_type(&bound.right);
                }
                let mut defaulted_parameters = HashSet::new();
                for bound in &declaration.default_bounds {
                    if let Some(id) = self.lookup_type_parameter(&bound.parameter.name) {
                        self.type_parameters.insert(bound.syntax.id, id);
                        if !defaulted_parameters.insert(id) {
                            self.diagnostics.push(Diagnostic::new(
                                bound.parameter.syntax.span.clone(),
                                format!(
                                    "duplicate default type bound for compile-time parameter `{}`",
                                    bound.parameter.name
                                ),
                            ));
                        }
                    } else {
                        self.diagnostics.push(Diagnostic::new(
                            bound.parameter.syntax.span.clone(),
                            format!(
                                "unknown compile-time parameter `{}` in default type bound",
                                bound.parameter.name
                            ),
                        ));
                    }
                    self.resolve_type(&bound.default);
                }
                let mut default_methods = HashMap::new();
                for member in &declaration.members {
                    self.push_type_parameter_scope();
                    let mut parameters = declaration.type_parameters.clone();
                    if let Type::Forall(ty) = &member.annotation {
                        // A member parameter named like a trait parameter or
                        // associated type would hide it for the whole member,
                        // which then could not mention the trait's own.
                        for parameter in &ty.generics.parameters {
                            for name in parameter.names() {
                                if self.lookup_type_parameter(name).is_some() {
                                    self.diagnostics.push(Diagnostic::new(
                                        parameter.syntax().span.clone(),
                                        format!(
                                            "trait member `{}` cannot declare parameter `{name}`: the trait already declares `{name}`",
                                            member.name
                                        ),
                                    ));
                                }
                            }
                        }
                        for parameter in &ty.generics.parameters {
                            self.declare_type_parameter_pattern(parameter);
                        }
                        self.apply_sized_relaxations(
                            &ty.generics.parameters,
                            &ty.generics.sized_relaxations,
                        );
                        parameters.extend(ty.generics.parameters.clone());
                        for bound in &ty.generics.trait_bounds {
                            if let Some(id) = self.resolve_trait_name(&bound.trait_name) {
                                self.trait_references.insert(bound.syntax.id, id);
                            }
                            for argument in &bound.arguments {
                                self.resolve_type(argument);
                            }
                        }
                        for bound in &ty.generics.subtype_bounds {
                            if let Some(id) = self.lookup_type_parameter(&bound.parameter.name) {
                                self.type_parameters.insert(bound.syntax.id, id);
                            }
                            self.resolve_type(&bound.supertype);
                        }
                        for bound in &ty.generics.equality_bounds {
                            self.resolve_type(&bound.left);
                            self.resolve_type(&bound.right);
                        }
                        self.resolve_type(&ty.body);
                        self.binding_trait_bounds
                            .insert(member.syntax.id, ty.generics.trait_bounds.clone());
                        self.binding_subtype_bounds
                            .insert(member.syntax.id, ty.generics.subtype_bounds.clone());
                        self.binding_equality_bounds
                            .insert(member.syntax.id, ty.generics.equality_bounds.clone());
                    } else {
                        self.resolve_type(&member.annotation);
                    }
                    if declaration.visibility == Visibility::Public {
                        self.validate_representation(&member.annotation, Visibility::Public);
                    }
                    let Some(default) = &member.default else {
                        self.pop_type_parameter_scope();
                        continue;
                    };
                    self.pop_type_parameter_scope();
                    self.push_type_parameter_scope();
                    parameters = declaration.type_parameters.clone();
                    if let Expression::Function(f) = default
                        && let Some(g) = &f.generics
                    {
                        parameters.extend(g.parameters.clone());
                        self.binding_trait_bounds
                            .insert(member.syntax.id, g.trait_bounds.clone());
                        self.binding_subtype_bounds
                            .insert(member.syntax.id, g.subtype_bounds.clone());
                        self.binding_equality_bounds
                            .insert(member.syntax.id, g.equality_bounds.clone());
                    }
                    self.binding_type_parameters
                        .insert(member.syntax.id, parameters);
                    let function_name = format!("trait.default.{}.{}", trait_id.0, member.name);
                    if member.track_caller {
                        self.track_caller_bindings.insert(member.syntax.id);
                    }
                    self.resolve_expression(
                        default,
                        Some(&member.annotation),
                        Some((&function_name, member.syntax.id)),
                    );
                    let method = self.trait_member_ids[&(trait_id, member.name.clone())];
                    if let Some(function) =
                        self.function_expressions.get(&default.syntax().id).copied()
                    {
                        default_methods.insert(method, function);
                    } else {
                        self.diagnostics.push(Diagnostic::new(
                            default.syntax().span.clone(),
                            "default trait member implementations must be function values",
                        ));
                    }
                    self.pop_type_parameter_scope();
                }
                self.traits
                    .get_mut(&trait_id)
                    .expect("resolved trait")
                    .default_methods = default_methods;
                self.pop_type_parameter_scope();
            }
            Item::TraitImplementation(implementation) => {
                self.syntax_modules
                    .insert(implementation.syntax.id, self.current_module);
                self.push_type_parameter_scope();
                let mut parameters = Vec::new();
                for parameter in &implementation.type_parameters {
                    self.declare_type_parameter_pattern(parameter);
                    self.collect_declared_type_parameter_pattern(parameter, &mut parameters);
                }
                self.apply_sized_relaxations(
                    &implementation.type_parameters,
                    &implementation.sized_relaxations,
                );
                let trait_id = self.resolve_trait_name(&implementation.trait_name);
                for argument in &implementation.arguments {
                    self.resolve_type(argument);
                }
                for bound in &implementation.trait_bounds {
                    if let Some(bound_trait_id) = self.resolve_trait_name(&bound.trait_name) {
                        self.trait_references
                            .insert(bound.syntax.id, bound_trait_id);
                    }
                    for argument in &bound.arguments {
                        self.resolve_type(argument);
                    }
                }
                for bound in &implementation.subtype_bounds {
                    if let Some(id) = self.lookup_type_parameter(&bound.parameter.name) {
                        self.type_parameters.insert(bound.syntax.id, id);
                    } else {
                        self.diagnostics.push(Diagnostic::new(
                            bound.parameter.syntax.span.clone(),
                            format!(
                                "unknown compile-time parameter `{}` in subtype bound",
                                bound.parameter.name
                            ),
                        ));
                    }
                    self.resolve_type(&bound.supertype);
                }
                for bound in &implementation.equality_bounds {
                    self.resolve_type(&bound.left);
                    self.resolve_type(&bound.right);
                }
                let mut associated_arguments = Vec::new();
                for binding in &implementation.associated_types {
                    self.resolve_type(&binding.value);
                }
                if let Some(trait_id) = trait_id {
                    let declared = self.traits[&trait_id]
                        .declaration
                        .associated_types
                        .iter()
                        .map(|associated| associated.name.clone())
                        .collect::<Vec<_>>();
                    let mut bound = HashSet::new();
                    for binding in &implementation.associated_types {
                        if !declared.contains(&binding.name) {
                            self.diagnostics.push(Diagnostic::new(
                                binding.syntax.span.clone(),
                                format!("trait has no associated type named `{}`", binding.name),
                            ));
                        } else if !bound.insert(binding.name.clone()) {
                            self.diagnostics.push(Diagnostic::new(
                                binding.syntax.span.clone(),
                                format!("duplicate associated type `{}`", binding.name),
                            ));
                        }
                    }
                    if !implementation.negative {
                        for name in &declared {
                            if let Some(binding) = implementation
                                .associated_types
                                .iter()
                                .find(|binding| &binding.name == name)
                            {
                                associated_arguments.push(binding.value.clone());
                            } else {
                                self.diagnostics.push(Diagnostic::new(
                                    implementation.syntax.span.clone(),
                                    format!("implementation is missing associated type `{name}`"),
                                ));
                            }
                        }
                    }
                }
                let mut methods = HashMap::new();
                for member in &implementation.members {
                    let method = trait_id.and_then(|trait_id| {
                        self.trait_member_ids
                            .get(&(trait_id, member.name.clone()))
                            .copied()
                    });
                    if trait_id.is_some() && method.is_none() {
                        self.diagnostics.push(Diagnostic::new(
                            member.syntax.span.clone(),
                            format!("trait has no member named `{}`", member.name),
                        ));
                    }
                    if let Some(method) = method {
                        self.trait_method_references
                            .insert(member.syntax.id, vec![method]);
                        // Implementations inherit `@track_caller` from the
                        // trait member, so every trait call passes a location.
                        if self.trait_methods[&method].track_caller {
                            self.track_caller_bindings.insert(member.syntax.id);
                        }
                    }
                    let function_name = trait_id
                        .map(|id| {
                            format!(
                                "impl.{}.{}.{}",
                                id.0, implementation.syntax.id.0, member.name
                            )
                        })
                        .unwrap_or_else(|| format!("impl.unknown.{}", member.name));
                    self.binding_type_parameters
                        .insert(member.syntax.id, implementation.type_parameters.clone());
                    self.binding_trait_bounds
                        .insert(member.syntax.id, implementation.trait_bounds.clone());
                    self.binding_subtype_bounds
                        .insert(member.syntax.id, implementation.subtype_bounds.clone());
                    self.binding_equality_bounds
                        .insert(member.syntax.id, implementation.equality_bounds.clone());
                    self.resolve_expression(
                        &member.value,
                        None,
                        Some((&function_name, member.syntax.id)),
                    );
                    if let Some(method) = method {
                        if let Some(function) = self
                            .function_expressions
                            .get(&member.value.syntax().id)
                            .copied()
                        {
                            if methods.insert(method, function).is_some() {
                                self.diagnostics.push(Diagnostic::new(
                                    member.syntax.span.clone(),
                                    format!("duplicate implementation member `{}`", member.name),
                                ));
                            }
                        } else {
                            self.diagnostics.push(Diagnostic::new(
                                member.value.syntax().span.clone(),
                                "trait implementation members must be function values",
                            ));
                        }
                    }
                }
                if let Some(trait_id) = trait_id {
                    self.trait_implementations
                        .push(ResolvedTraitImplementation {
                            syntax: implementation.syntax.id,
                            span: implementation.syntax.span.clone(),
                            trait_id,
                            parameters,
                            arguments: implementation.arguments.clone(),
                            associated_arguments,
                            trait_bounds: implementation.trait_bounds.clone(),
                            subtype_bounds: implementation.subtype_bounds.clone(),
                            equality_bounds: implementation.equality_bounds.clone(),
                            negative: implementation.negative,
                            methods,
                        });
                }
                self.pop_type_parameter_scope();
            }
            item @ (Item::Binding(_)
            | Item::PatternBinding(_)
            | Item::Assignment(_)
            | Item::Return(_)
            | Item::Break(_)
            | Item::Continue(_)
            | Item::Expression(_)) => self.resolve_block_item(item),
        }
    }

    fn resolve_block_item(&mut self, item: &Item) {
        match item {
            Item::Binding(binding) => self.resolve_binding(binding),
            Item::PatternBinding(binding) => {
                if binding.kind != PatternBindingKind::Irrefutable {
                    if binding.kind == PatternBindingKind::Propagating
                        && self.function_stack.is_empty()
                    {
                        self.diagnostics.push(Diagnostic::new(
                            binding.syntax.span.clone(),
                            "propagating bindings are only allowed inside a function",
                        ));
                    }
                    let mut root = &binding.pattern;
                    while let Pattern::At(at) = root {
                        root = &at.pattern;
                    }
                    if !matches!(root, Pattern::Nominal(_)) {
                        self.diagnostics.push(Diagnostic::new(
                            binding.pattern.syntax().span.clone(),
                            "a propagating binding requires a nominal pattern",
                        ));
                    }
                }
                self.resolve_pattern_types(&binding.pattern);
                self.resolve_expression(&binding.value, None, None);
                self.declare_pattern(&binding.pattern, Some(false), &mut HashSet::new());
                self.note_unused_pattern(&binding.pattern, false);
            }
            Item::Assignment(assignment) => {
                self.syntax_modules
                    .insert(assignment.syntax.id, self.current_module);
                self.resolve_expression(&assignment.target, None, None);
                self.resolve_expression(&assignment.value, None, None);
            }
            Item::Return(item) => {
                if self.function_stack.is_empty() {
                    self.diagnostics.push(Diagnostic::new(
                        item.syntax.span.clone(),
                        "`return` is only allowed inside a function",
                    ));
                }
                self.resolve_expression(&item.value, None, None);
            }
            Item::Break(item) => {
                if self.loop_depth == 0 {
                    self.diagnostics.push(Diagnostic::new(
                        item.syntax.span.clone(),
                        "`break` is only allowed inside a loop",
                    ));
                }
                if let Some(value) = &item.value {
                    self.resolve_expression(value, None, None);
                }
            }
            Item::Continue(item) => {
                if self.loop_depth == 0 {
                    self.diagnostics.push(Diagnostic::new(
                        item.syntax.span.clone(),
                        "`continue` is only allowed inside a loop",
                    ));
                }
            }
            Item::Expression(expression) => self.resolve_expression(expression, None, None),
            Item::Submodule(_) => {}
            Item::TypeDeclaration(declaration) => {
                self.resolve_type_declaration_body(declaration);
            }
            Item::MacroDeclaration(declaration) => {
                self.warning_facts.add_unresolved(&declaration.syntax.span);
                self.resolve_macro_declaration(declaration);
            }
            Item::UseDeclaration(_) => {}
            _ => {}
        }
    }

    fn resolve_binding(&mut self, binding: &Binding) {
        if binding.kind == BindingKind::Let {
            self.let_bindings.insert(binding.syntax.id);
        }
        if binding.track_caller {
            if self.block_types.is_empty() {
                self.track_caller_bindings.insert(binding.syntax.id);
            } else {
                self.diagnostics.push(Diagnostic::new(
                    binding.syntax.span.clone(),
                    "`@track_caller` is only allowed on a module-level or companion `def`, not a local one",
                ));
            }
        }
        self.binding_type_parameters
            .entry(binding.syntax.id)
            .or_insert_with(|| binding.all_type_parameters());
        self.binding_trait_bounds
            .entry(binding.syntax.id)
            .or_insert_with(|| binding.all_trait_bounds());
        self.binding_subtype_bounds
            .entry(binding.syntax.id)
            .or_insert_with(|| binding.all_subtype_bounds());
        self.binding_equality_bounds
            .entry(binding.syntax.id)
            .or_insert_with(|| binding.all_equality_bounds());
        self.push_type_parameter_scope();
        if let Some(generics) = &binding.companion_generics {
            self.resolve_value_generics(generics, true);
        }
        if let Some(target) = &binding.companion_target {
            self.resolve_type(target);
            self.binding_companion_targets
                .insert(binding.syntax.id, target.clone());
        }
        if let Some(annotation) = &binding.annotation {
            self.resolve_type(annotation);
        }
        if let Some(value) = &binding.value {
            let annotation_names = binding
                .annotation_generics()
                .map(|g| {
                    g.parameters
                        .iter()
                        .flat_map(|p| p.names())
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let value_names = match value {
                Expression::Function(f) => f
                    .generics
                    .as_ref()
                    .map(|g| {
                        g.parameters
                            .iter()
                            .flat_map(|p| p.names())
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            self.annotation_parameter_hints.push(
                annotation_names
                    .into_iter()
                    .enumerate()
                    .map(|(i, name)| (name, value_names.get(i).cloned()))
                    .collect(),
            );
            self.resolve_expression(
                value,
                binding.annotation.as_ref(),
                Some((&binding.name, binding.syntax.id)),
            );
            self.annotation_parameter_hints.pop();
        }
        if binding.kind == BindingKind::Let {
            self.declare_allocated(binding, Some(binding.visibility == Visibility::Public));
        }
        self.pop_type_parameter_scope();
        self.note_unused_binding(binding);
    }

    /// Records a binding that is worth a warning if nothing refers to it.
    fn note_unused_binding(&mut self, binding: &Binding) {
        self.warning_facts
            .account_for(self.current_module, &binding.syntax, &binding.name, false);
        let kind = match binding.kind {
            BindingKind::Let => crate::warnings::UnusedKind::Variable,
            BindingKind::Def => crate::warnings::UnusedKind::Definition,
            BindingKind::Const => {
                // Its value may have replaced its initializer.
                self.warning_facts.add_unresolved(&binding.syntax.span);
                crate::warnings::UnusedKind::Constant
            }
            BindingKind::Extern => return,
        };
        if binding.value.is_some()
            && binding.visibility == Visibility::Private
            && let Some(symbol) = self.symbols.get(&binding.syntax.id).copied()
        {
            self.note_unused(symbol, &binding.syntax, &binding.name, kind);
        }
    }

    /// [`Self::note_unused_binding`] for each name in a pattern.
    fn note_unused_pattern(&mut self, pattern: &Pattern, arm: bool) {
        let kind = if arm {
            crate::warnings::UnusedKind::ArmVariable
        } else {
            crate::warnings::UnusedKind::Variable
        };
        for binding in pattern_bindings(pattern) {
            self.warning_facts.account_for(
                self.current_module,
                &binding.syntax,
                &binding.name,
                false,
            );
            if !self.nominal_patterns.contains_key(&binding.syntax.id)
                && let Some(symbol) = self.symbols.get(&binding.syntax.id).copied()
            {
                self.note_unused(symbol, &binding.syntax, &binding.name, kind);
            }
        }
    }

    /// Tells the warnings what the names in a path that resolved are.
    fn account_for_path(&mut self, path: &Expression) {
        match path {
            Expression::Name(name) => {
                self.warning_facts.account_for(
                    self.current_module,
                    &name.syntax,
                    &name.name,
                    false,
                );
            }
            Expression::Access(access) => {
                self.account_for_path(&access.value);
                if let Accessor::Name(name) = &access.accessor {
                    self.warning_facts
                        .account_for(self.current_module, &access.syntax, name, true);
                }
            }
            _ => {}
        }
    }

    fn account_for_named_type(&mut self, named: &staple_syntax::NamedType) {
        for segment in named.namespace.iter().flat_map(|path| path.split('.')) {
            self.warning_facts
                .account_for(self.current_module, &named.syntax, segment, false);
        }
        self.warning_facts.account_for(
            self.current_module,
            &named.syntax,
            &named.name,
            named.namespace.is_some(),
        );
    }

    fn note_unused(
        &mut self,
        symbol: SymbolId,
        syntax: &staple_syntax::Syntax,
        name: &str,
        kind: crate::warnings::UnusedKind,
    ) {
        let local = !self.block_types.is_empty() || !self.function_stack.is_empty();
        if !local && self.companion_parents.contains_key(&self.current_module) {
            return;
        }
        self.warning_facts
            .add_candidate(self.current_module, symbol, syntax, name, kind, local);
    }

    fn resolve_macro_declaration(&mut self, declaration: &MacroDeclaration) {
        self.push_type_parameter_scope();
        for parameter in &declaration.type_parameters {
            self.declare_type_parameter_pattern(parameter);
        }
        self.apply_sized_relaxations(&declaration.type_parameters, &declaration.sized_relaxations);
        if let Some(annotation) = &declaration.annotation {
            self.resolve_type_lenient(annotation);
        }
        for bound in &declaration.trait_bounds {
            if let Some(trait_id) = self.resolve_trait_name(&bound.trait_name) {
                self.trait_references.insert(bound.syntax.id, trait_id);
            }
            for argument in &bound.arguments {
                self.resolve_type_lenient(argument);
            }
        }
        if let Some(value) = &declaration.value {
            self.resolve_compile_time_expression_annotations(value);
            // The macro's body is never resolved as ordinary code (it is
            // compiled separately, as macro code), so
            // without this its own parameters and any outer names it
            // references (e.g. calling a helper function) would have no
            // symbol recorded at all — leaving hover, go-to-definition, and
            // semantic highlighting with nothing to show for them. This
            // reuses the same scope-aware resolution already used for
            // `quote`/`parse_quote` templates, since a macro's own
            // compile-time body has the same shape: local pattern bindings
            // plus references that fall back to the enclosing scope.
            self.resolve_quoted_expression(value, &mut vec![HashMap::new()]);
        }
        self.pop_type_parameter_scope();
    }

    fn resolve_compile_time_helper_annotations(&mut self, binding: &Binding) {
        self.push_type_parameter_scope();
        if let Some(generics) = &binding.companion_generics {
            self.resolve_value_generics(generics, false);
        }
        if let Some(annotation) = &binding.annotation {
            self.resolve_type_lenient(annotation);
        }
        if let Some(value) = &binding.value {
            self.resolve_compile_time_expression_annotations(value);
        }
        self.pop_type_parameter_scope();
    }

    fn resolve_compile_time_expression_annotations(&mut self, expression: &Expression) {
        match expression {
            Expression::Function(value) => {
                self.push_type_parameter_scope();
                if let Some(generics) = &value.generics {
                    self.resolve_value_generics(generics, false);
                }
                self.resolve_pattern_types_lenient(&value.pattern);
                if let Some(effects) = &value.effect_lower_bound {
                    for resource in &effects.resources {
                        self.resolve_type_lenient(&resource.value_type);
                    }
                }
                self.resolve_compile_time_expression_annotations(&value.body);
                self.pop_type_parameter_scope();
            }
            Expression::TypeApplication(application) => {
                self.resolve_compile_time_expression_annotations(&application.value);
                for argument in &application.arguments {
                    self.resolve_type_lenient(argument);
                }
            }
            Expression::TypeAscription(value) => {
                self.resolve_compile_time_expression_annotations(&value.value);
                self.resolve_type_lenient(&value.ty);
            }
            Expression::Match(value) => {
                self.resolve_compile_time_expression_annotations(&value.subject);
                for arm in &value.arms {
                    self.resolve_pattern_types_lenient(&arm.pattern);
                    self.resolve_compile_time_expression_annotations(&arm.body);
                }
            }
            Expression::Loop(value) => {
                for item in &value.body.items {
                    self.resolve_compile_time_item_annotations(item);
                }
            }
            Expression::Resource(value) => self.resolve_type_lenient(&value.resource),
            Expression::With(value) => {
                self.resolve_type_lenient(&value.resource);
                self.resolve_compile_time_expression_annotations(&value.value);
                for item in &value.body.items {
                    self.resolve_compile_time_item_annotations(item);
                }
            }
            Expression::Block(value) => {
                for item in &value.items {
                    self.resolve_compile_time_item_annotations(item);
                }
            }
            Expression::Product(value) => {
                for element in &value.elements {
                    self.resolve_compile_time_expression_annotations(&element.value);
                }
            }
            Expression::RepeatedProduct(value) => {
                self.resolve_compile_time_expression_annotations(&value.value);
                self.resolve_type_lenient(&value.count);
            }
            Expression::Call(value) => {
                self.resolve_compile_time_expression_annotations(&value.callee);
                self.resolve_compile_time_expression_annotations(&value.argument);
            }
            Expression::Access(value) => {
                self.resolve_compile_time_expression_annotations(&value.value)
            }
            Expression::Index(value) => {
                self.resolve_compile_time_expression_annotations(&value.value);
                self.resolve_compile_time_expression_annotations(&value.index);
            }
            Expression::Quote(value) => {
                if let Some(id) = self
                    .lookup_macro(value.kind.name())
                    .and_then(|ids| ids.first().copied())
                {
                    self.quote_macros.insert(value.syntax.id, id);
                }
                match &value.template {
                    staple_syntax::QuoteTemplate::Expression(value) => {
                        self.resolve_compile_time_expression_annotations(value);
                        self.resolve_quoted_expression(value, &mut vec![HashMap::new()]);
                    }
                    staple_syntax::QuoteTemplate::Item(item) => {
                        self.resolve_compile_time_item_annotations(item);
                        self.resolve_quoted_item(item, &mut vec![HashMap::new()]);
                    }
                    staple_syntax::QuoteTemplate::Items(items) => {
                        let mut scopes = vec![HashMap::new()];
                        for item in items {
                            self.resolve_compile_time_item_annotations(item);
                            self.resolve_quoted_item(item, &mut scopes);
                        }
                    }
                    staple_syntax::QuoteTemplate::Raw => {}
                }
            }
            _ => {}
        }
    }

    fn resolve_compile_time_item_annotations(&mut self, item: &Item) {
        match item {
            Item::Binding(value) => self.resolve_compile_time_helper_annotations(value),
            Item::PatternBinding(value) => {
                self.resolve_pattern_types_lenient(&value.pattern);
                self.resolve_compile_time_expression_annotations(&value.value);
            }
            Item::Assignment(value) => {
                self.resolve_compile_time_expression_annotations(&value.target);
                self.resolve_compile_time_expression_annotations(&value.value);
            }
            Item::Return(value) => self.resolve_compile_time_expression_annotations(&value.value),
            Item::Break(value) => {
                if let Some(value) = &value.value {
                    self.resolve_compile_time_expression_annotations(value);
                }
            }
            Item::Expression(value) => self.resolve_compile_time_expression_annotations(value),
            _ => {}
        }
    }

    fn declare_quoted_pattern(&mut self, pattern: &Pattern, scope: &mut HashMap<String, SymbolId>) {
        match pattern {
            Pattern::Binding(binding) => {
                let symbol = SymbolId(self.next_symbol_id);
                self.next_symbol_id += 1;
                self.symbols.insert(binding.syntax.id, symbol);
                self.symbol_declarations.insert(symbol, binding.syntax.id);
                self.symbol_declaration_spans
                    .insert(symbol, binding.syntax.span.clone());
                self.symbol_modules.insert(symbol, self.current_module);
                scope.insert(binding.name.clone(), symbol);
            }
            Pattern::At(at) => {
                self.declare_quoted_pattern(
                    &Pattern::Binding(Box::new(at.binding.as_ref().clone())),
                    scope,
                );
                self.declare_quoted_pattern(&at.pattern, scope);
            }
            Pattern::Product(product) => {
                for element in &product.elements {
                    self.declare_quoted_pattern(element, scope);
                }
            }
            Pattern::Nominal(nominal) => self.declare_quoted_pattern(&nominal.argument, scope),
            _ => {}
        }
    }

    fn resolve_quoted_expression(
        &mut self,
        expression: &Expression,
        scopes: &mut Vec<HashMap<String, SymbolId>>,
    ) {
        match expression {
            Expression::Name(name) => {
                if let Some(symbol) = scopes
                    .iter()
                    .rev()
                    .find_map(|scope| scope.get(&name.name))
                    .copied()
                    .or_else(|| self.lookup(&name.name))
                {
                    self.symbols.insert(name.syntax.id, symbol);
                }
            }
            Expression::Function(value) => {
                scopes.push(HashMap::new());
                self.declare_quoted_pattern(&value.pattern, scopes.last_mut().unwrap());
                self.resolve_quoted_expression(&value.body, scopes);
                scopes.pop();
            }
            Expression::Match(value) => {
                self.resolve_quoted_expression(&value.subject, scopes);
                for arm in &value.arms {
                    scopes.push(HashMap::new());
                    self.declare_quoted_pattern(&arm.pattern, scopes.last_mut().unwrap());
                    self.resolve_quoted_expression(&arm.body, scopes);
                    scopes.pop();
                }
            }
            Expression::Block(value) => {
                scopes.push(HashMap::new());
                for item in &value.items {
                    self.resolve_quoted_item(item, scopes);
                }
                scopes.pop();
            }
            Expression::Loop(value) => {
                scopes.push(HashMap::new());
                for item in &value.body.items {
                    self.resolve_quoted_item(item, scopes);
                }
                scopes.pop();
            }
            Expression::Coro(value) => {
                scopes.push(HashMap::new());
                for item in &value.body.items {
                    self.resolve_quoted_item(item, scopes);
                }
                scopes.pop();
            }
            Expression::Await(value) => {
                self.resolve_quoted_expression(&value.operand, scopes);
            }
            Expression::With(value) => {
                self.resolve_quoted_expression(&value.value, scopes);
                scopes.push(HashMap::new());
                for item in &value.body.items {
                    self.resolve_quoted_item(item, scopes);
                }
                scopes.pop();
            }
            Expression::TypeApplication(value) => {
                self.resolve_quoted_expression(&value.value, scopes)
            }
            Expression::TypeAscription(value) => {
                self.resolve_quoted_expression(&value.value, scopes)
            }
            Expression::Product(value) => {
                for element in &value.elements {
                    self.resolve_quoted_expression(&element.value, scopes);
                }
            }
            Expression::RepeatedProduct(value) => {
                self.resolve_quoted_expression(&value.value, scopes);
            }
            Expression::Call(value) => {
                self.resolve_quoted_expression(&value.callee, scopes);
                self.resolve_quoted_expression(&value.argument, scopes);
            }
            Expression::Access(value) => {
                if let Some(trait_id) = self.trait_id_from_expression(&value.value)
                    && let Accessor::Name(name) = &value.accessor
                {
                    let methods = self
                        .trait_member_ids
                        .iter()
                        .filter_map(|((owner, member), method)| {
                            (*owner == trait_id && member == name).then_some(*method)
                        })
                        .collect::<Vec<_>>();
                    self.trait_method_references
                        .insert(value.syntax.id, methods);
                    if let Expression::Name(trait_name) = value.value.as_ref() {
                        self.trait_references.insert(trait_name.syntax.id, trait_id);
                    }
                } else if let Some((namespace, item, definition_module, _)) =
                    qualified_access_path(value)
                    && let Some(module) = definition_module
                        .map(ModuleId)
                        .or_else(|| self.lookup_namespace(&namespace))
                    && let Some(symbol) =
                        self.qualified_interface(module).values.get(&item).copied()
                {
                    self.symbols.insert(value.syntax.id, symbol);
                } else {
                    self.resolve_quoted_expression(&value.value, scopes);
                }
            }
            Expression::Index(value) => {
                self.resolve_quoted_expression(&value.value, scopes);
                self.resolve_quoted_expression(&value.index, scopes);
            }
            Expression::Logical(value) => {
                self.resolve_quoted_expression(&value.left, scopes);
                self.resolve_quoted_expression(&value.right, scopes);
            }
            Expression::Quote(_)
            | Expression::Splice(_)
            | Expression::Resource(_)
            | Expression::SyntaxArgument(_)
            | Expression::VisibilityArgument(_)
            | Expression::String(_)
            | Expression::StringTemplate(_)
            | Expression::CString(_)
            | Expression::Char(_)
            | Expression::Byte(_)
            | Expression::Integer(_)
            | Expression::Float(_) => {}
            Expression::Binary(_) => unreachable!("binary expression was not desugared"),
            Expression::Pipe(_) => unreachable!("pipe expression was not desugared"),
            Expression::Unary(_) => unreachable!("unary expression was not desugared"),
            Expression::Try(_) => unreachable!("try expression was not desugared"),
            Expression::Conversion(_) => unreachable!("conversion expression was not desugared"),
        }
    }

    fn resolve_quoted_item(&mut self, item: &Item, scopes: &mut Vec<HashMap<String, SymbolId>>) {
        match item {
            Item::Binding(binding) => {
                if let Some(value) = &binding.value {
                    self.resolve_quoted_expression(value, scopes);
                }
                let symbol = SymbolId(self.next_symbol_id);
                self.next_symbol_id += 1;
                self.symbols.insert(binding.syntax.id, symbol);
                self.symbol_declarations.insert(symbol, binding.syntax.id);
                self.symbol_declaration_spans
                    .insert(symbol, binding.syntax.span.clone());
                self.symbol_modules.insert(symbol, self.current_module);
                scopes
                    .last_mut()
                    .unwrap()
                    .insert(binding.name.clone(), symbol);
            }
            Item::PatternBinding(value) => {
                self.resolve_quoted_expression(&value.value, scopes);
                self.declare_quoted_pattern(&value.pattern, scopes.last_mut().unwrap());
            }
            Item::Assignment(value) => {
                self.resolve_quoted_expression(&value.target, scopes);
                self.resolve_quoted_expression(&value.value, scopes);
            }
            Item::Expression(value) => self.resolve_quoted_expression(value, scopes),
            Item::Return(value) => self.resolve_quoted_expression(&value.value, scopes),
            Item::Break(value) => {
                if let Some(value) = &value.value {
                    self.resolve_quoted_expression(value, scopes);
                }
            }
            _ => {}
        }
    }

    fn validate_trait_prerequisite_cycles(&mut self) {
        let adjacency = self
            .traits
            .iter()
            .map(|(trait_id, resolved_trait)| {
                let prerequisites = resolved_trait
                    .declaration
                    .prerequisites
                    .iter()
                    .filter_map(|prerequisite| {
                        Some((
                            self.trait_references
                                .get(&prerequisite.syntax.id)
                                .copied()?,
                            prerequisite.syntax.span.clone(),
                        ))
                    })
                    .collect::<Vec<_>>();
                (*trait_id, prerequisites)
            })
            .collect::<HashMap<_, _>>();
        let mut traits = adjacency.keys().copied().collect::<Vec<_>>();
        traits.sort_by_key(|trait_id| trait_id.0);
        let mut states = HashMap::<TraitId, u8>::new();

        fn visit(
            trait_id: TraitId,
            adjacency: &HashMap<TraitId, Vec<(TraitId, Span)>>,
            states: &mut HashMap<TraitId, u8>,
            diagnostics: &mut Vec<Diagnostic>,
        ) {
            states.insert(trait_id, 1);
            for (prerequisite, span) in adjacency.get(&trait_id).into_iter().flatten() {
                match states.get(prerequisite).copied().unwrap_or_default() {
                    0 => visit(*prerequisite, adjacency, states, diagnostics),
                    1 => {
                        diagnostics.push(Diagnostic::new(span.clone(), "cyclic trait prerequisite"))
                    }
                    _ => {}
                }
            }
            states.insert(trait_id, 2);
        }

        for trait_id in traits {
            if states.get(&trait_id).copied().unwrap_or_default() == 0 {
                visit(trait_id, &adjacency, &mut states, &mut self.diagnostics);
            }
        }
    }

    /// The nominal type at the head of a resource dependency spelling, if it
    /// names one. Generic dependencies such as `Store<K>` resolve to the
    /// applied constructor's declaration.
    fn resource_dependency_head(&self, ty: &Type) -> Option<TypeId> {
        match ty {
            Type::Named(named) => self.named_types.get(&named.syntax.id).copied(),
            Type::Application(application) => self.resource_dependency_head(&application.callee),
            Type::EffectApplication(application) => {
                self.resource_dependency_head(&application.callee)
            }
            _ => None,
        }
    }

    /// Follows transparent aliases so a cycle through an alias is caught on
    /// the declaration that owns the dependencies.
    fn resource_dependency_target(&self, ty: &Type) -> Option<TypeId> {
        let mut target = self.resource_dependency_head(ty)?;
        loop {
            let declaration = self.type_declarations.get(&target)?;
            if declaration.kind() != staple_syntax::TypeDeclarationKind::Alias {
                return Some(target);
            }
            let Some(underlying) = declaration.underlying() else {
                return Some(target);
            };
            let Some(next) = self.resource_dependency_head(underlying) else {
                return Some(target);
            };
            if next == target {
                return Some(target);
            }
            target = next;
        }
    }

    fn validate_resource_dependency_cycles(&mut self) {
        let adjacency = self
            .type_declarations
            .iter()
            .filter_map(|(type_id, declaration)| {
                let dependencies = declaration.resource_dependencies.as_ref()?;
                let targets = dependencies
                    .resources
                    .iter()
                    .filter_map(|resource| {
                        Some((
                            self.resource_dependency_target(&resource.value_type)?,
                            resource.syntax.span.clone(),
                        ))
                    })
                    .collect::<Vec<_>>();
                Some((*type_id, targets))
            })
            .collect::<HashMap<_, _>>();
        let mut types = adjacency.keys().copied().collect::<Vec<_>>();
        types.sort_by_key(|type_id| type_id.0);
        let mut states = HashMap::<TypeId, u8>::new();

        fn visit(
            type_id: TypeId,
            adjacency: &HashMap<TypeId, Vec<(TypeId, Span)>>,
            states: &mut HashMap<TypeId, u8>,
            diagnostics: &mut Vec<Diagnostic>,
        ) {
            states.insert(type_id, 1);
            for (dependency, span) in adjacency.get(&type_id).into_iter().flatten() {
                match states.get(dependency).copied().unwrap_or_default() {
                    0 => visit(*dependency, adjacency, states, diagnostics),
                    1 => diagnostics
                        .push(Diagnostic::new(span.clone(), "cyclic resource dependency")),
                    _ => {}
                }
            }
            states.insert(type_id, 2);
        }

        for type_id in types {
            if states.get(&type_id).copied().unwrap_or_default() == 0 {
                visit(type_id, &adjacency, &mut states, &mut self.diagnostics);
            }
        }
    }

    fn push_type_parameter_scope(&mut self) {
        self.type_parameter_scopes.push(HashMap::new());
    }

    fn pop_type_parameter_scope(&mut self) {
        self.type_parameter_scopes.pop();
    }

    fn lookup_type_parameter(&self, name: &str) -> Option<TypeParameterId> {
        self.type_parameter_scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
    }

    fn collect_declared_type_parameter_pattern(
        &self,
        pattern: &TypeParameterPattern,
        parameters: &mut Vec<TypeParameterId>,
    ) {
        match pattern {
            TypeParameterPattern::Binding(binding) => {
                parameters.push(self.type_parameters[&binding.syntax.id]);
            }
            TypeParameterPattern::Effect(binding) => {
                parameters.push(self.type_parameters[&binding.syntax.id])
            }
            TypeParameterPattern::Product(product) => {
                for element in &product.elements {
                    self.collect_declared_type_parameter_pattern(element, parameters);
                }
            }
            TypeParameterPattern::Splice(_) => {
                unreachable!("type-parameter splices must be expanded before resolution")
            }
        }
    }

    /// Applies a header's `?Sized` clauses to the parameters it declares.
    fn apply_sized_relaxations(
        &mut self,
        parameters: &[TypeParameterPattern],
        relaxations: &[staple_syntax::SizedRelaxation],
    ) {
        fn find<'a>(
            parameters: &'a [TypeParameterPattern],
            name: &str,
        ) -> Option<&'a staple_syntax::TypeParameterBinding> {
            parameters.iter().find_map(|parameter| match parameter {
                TypeParameterPattern::Binding(binding) if binding.name == name => Some(binding),
                TypeParameterPattern::Product(product) => find(&product.elements, name),
                _ => None,
            })
        }
        let mut relaxed = HashSet::new();
        for relaxation in relaxations {
            let name = &relaxation.parameter.name;
            let Some(binding) = find(parameters, name) else {
                self.diagnostics.push(Diagnostic::new(
                    relaxation.syntax.span.clone(),
                    format!(
                        "`?Sized` must name an already introduced compile-time parameter; `{name}` was not found"
                    ),
                ));
                continue;
            };
            if !relaxed.insert(name.as_str()) {
                self.diagnostics.push(Diagnostic::new(
                    relaxation.syntax.span.clone(),
                    format!("duplicate `?Sized` clause for compile-time parameter `{name}`"),
                ));
                continue;
            }
            if let Some(id) = self.type_parameters.get(&binding.syntax.id) {
                self.type_parameter_sized.insert(*id, false);
            }
        }
    }

    fn declare_type_parameter_pattern(&mut self, pattern: &TypeParameterPattern) {
        match pattern {
            TypeParameterPattern::Binding(binding) => {
                let id = TypeParameterId(self.next_type_parameter_id);
                self.next_type_parameter_id += 1;
                let scope = self
                    .type_parameter_scopes
                    .last_mut()
                    .expect("type parameter scope");
                if scope.insert(binding.name.clone(), id).is_some() {
                    self.diagnostics.push(Diagnostic::new(
                        binding.syntax.span.clone(),
                        format!("duplicate compile-time parameter `{}`", binding.name),
                    ));
                }
                self.type_parameters.insert(binding.syntax.id, id);
                self.type_parameter_sized.insert(id, true);
                self.type_parameter_declarations
                    .insert(id, binding.syntax.id);
                self.type_parameter_modules.insert(id, self.current_module);
            }
            TypeParameterPattern::Effect(binding) => {
                let id = TypeParameterId(self.next_type_parameter_id);
                self.next_type_parameter_id += 1;
                let scope = self
                    .type_parameter_scopes
                    .last_mut()
                    .expect("type parameter scope");
                if scope.insert(binding.name.clone(), id).is_some() {
                    self.diagnostics.push(Diagnostic::new(
                        binding.syntax.span.clone(),
                        format!("duplicate compile-time parameter `{}`", binding.name),
                    ));
                }
                self.type_parameters.insert(binding.syntax.id, id);
                self.type_parameter_sized.insert(id, false);
                self.effect_parameters.insert(id);
                self.type_parameter_declarations
                    .insert(id, binding.syntax.id);
                self.type_parameter_modules.insert(id, self.current_module);
            }
            TypeParameterPattern::Product(product) => {
                for element in &product.elements {
                    self.declare_type_parameter_pattern(element);
                }
            }
            TypeParameterPattern::Splice(_) => {
                unreachable!("type-parameter splices must be expanded before resolution")
            }
        }
    }

    fn allocate_type_parameter_pattern(
        &mut self,
        pattern: &TypeParameterPattern,
        parameters: &mut Vec<TypeParameterId>,
    ) {
        match pattern {
            TypeParameterPattern::Binding(binding) => {
                let id = TypeParameterId(self.next_type_parameter_id);
                self.next_type_parameter_id += 1;
                self.type_parameters.insert(binding.syntax.id, id);
                self.type_parameter_sized.insert(id, true);
                self.type_parameter_declarations
                    .insert(id, binding.syntax.id);
                self.type_parameter_modules.insert(id, self.current_module);
                parameters.push(id);
            }
            TypeParameterPattern::Effect(binding) => {
                let id = TypeParameterId(self.next_type_parameter_id);
                self.next_type_parameter_id += 1;
                self.type_parameters.insert(binding.syntax.id, id);
                self.type_parameter_sized.insert(id, false);
                self.effect_parameters.insert(id);
                self.type_parameter_declarations
                    .insert(id, binding.syntax.id);
                self.type_parameter_modules.insert(id, self.current_module);
                parameters.push(id);
            }
            TypeParameterPattern::Product(product) => {
                for element in &product.elements {
                    self.allocate_type_parameter_pattern(element, parameters);
                }
            }
            TypeParameterPattern::Splice(_) => {
                unreachable!("type-parameter splices must be expanded before resolution")
            }
        }
    }

    fn scope_allocated_type_parameter_pattern(&mut self, pattern: &TypeParameterPattern) {
        match pattern {
            TypeParameterPattern::Binding(binding) => {
                let id = self.type_parameters[&binding.syntax.id];
                let scope = self
                    .type_parameter_scopes
                    .last_mut()
                    .expect("type parameter scope");
                if scope.insert(binding.name.clone(), id).is_some() {
                    self.diagnostics.push(Diagnostic::new(
                        binding.syntax.span.clone(),
                        format!("duplicate compile-time parameter `{}`", binding.name),
                    ));
                }
            }
            TypeParameterPattern::Effect(binding) => {
                let id = self.type_parameters[&binding.syntax.id];
                let scope = self
                    .type_parameter_scopes
                    .last_mut()
                    .expect("type parameter scope");
                if scope.insert(binding.name.clone(), id).is_some() {
                    self.diagnostics.push(Diagnostic::new(
                        binding.syntax.span.clone(),
                        format!("duplicate compile-time parameter `{}`", binding.name),
                    ));
                }
            }
            TypeParameterPattern::Product(product) => {
                for element in &product.elements {
                    self.scope_allocated_type_parameter_pattern(element);
                }
            }
            TypeParameterPattern::Splice(_) => {
                unreachable!("type-parameter splices must be expanded before resolution")
            }
        }
    }

    fn resolve_expression(
        &mut self,
        expression: &Expression,
        expected_type: Option<&Type>,
        suggested_function: Option<(&str, SyntaxId)>,
    ) {
        self.syntax_modules
            .insert(expression.syntax().id, self.current_module);
        self.expression_function_owners
            .insert(expression.syntax().id, self.function_stack.last().copied());
        match expression {
            Expression::Function(function) => {
                // A curried stage of a `let`-bound function inherits the
                // outer stage's leave to omit markers.
                let markers_from_annotation =
                    std::mem::take(&mut self.curried_markers_from_annotation)
                        || suggested_function
                            .is_some_and(|(_, syntax)| self.let_bindings.contains(&syntax));
                self.push_type_parameter_scope();
                if let Some(generics) = &function.generics {
                    self.resolve_value_generics(generics, true);
                }
                if let Some((_, syntax)) = suggested_function
                    && let Some(g) = &function.generics
                {
                    let parameters = self.binding_type_parameters.entry(syntax).or_default();
                    for p in &g.parameters {
                        if !parameters.contains(p) {
                            parameters.push(p.clone());
                        }
                    }
                    let bounds = self.binding_trait_bounds.entry(syntax).or_default();
                    for b in &g.trait_bounds {
                        if !bounds.contains(b) {
                            bounds.push(b.clone());
                        }
                    }
                    let bounds = self.binding_subtype_bounds.entry(syntax).or_default();
                    for b in &g.subtype_bounds {
                        if !bounds.contains(b) {
                            bounds.push(b.clone());
                        }
                    }
                    let bounds = self.binding_equality_bounds.entry(syntax).or_default();
                    for b in &g.equality_bounds {
                        if !bounds.contains(b) {
                            bounds.push(b.clone());
                        }
                    }
                }
                let function_id = FunctionId(self.next_function_id);
                self.next_function_id += 1;
                self.function_expressions
                    .insert(function.syntax.id, function_id);
                self.function_parents
                    .insert(function_id, self.function_stack.last().copied());
                let track_caller = suggested_function
                    .is_some_and(|(_, syntax)| self.track_caller_bindings.contains(&syntax));
                if track_caller {
                    self.track_caller_functions.insert(function_id);
                }
                self.resolve_pattern_types(&function.pattern);
                if let Some(effects) = &function.effect_lower_bound {
                    for resource in &effects.resources {
                        self.resolve_type(&resource.value_type);
                    }
                }
                self.function_stack.push(function_id);
                let outer_loop_depth = self.loop_depth;
                self.loop_depth = 0;
                self.push_scope();
                self.declare_pattern(&function.pattern, None, &mut HashSet::new());
                for binding in pattern_bindings(&function.pattern) {
                    self.warning_facts.add_parameter(
                        self.current_module,
                        &binding.syntax,
                        &binding.name,
                    );
                }
                if let Some(effects) = &function.effect_lower_bound {
                    for resource in &effects.resources {
                        if let Some(binding) = &resource.binding {
                            self.declare_fresh_name(
                                &binding.name,
                                binding.syntax.id,
                                binding.syntax.span.clone(),
                                None,
                            );
                            if let Some(symbol) = self.symbols.get(&binding.syntax.id).copied() {
                                self.resource_symbols
                                    .insert(symbol, resource.value_type.clone());
                                if resource.mutable {
                                    self.mutable_annotations.insert(symbol);
                                }
                            }
                        }
                    }
                }
                // A `mut` marker in a function parameter declares a mutation
                // effect on that arrow; it is not an ordinary mutable local
                // binding in the resolver's sense.
                for symbol in mutable_pattern_symbols(self, &function.pattern) {
                    self.mutable_symbols.remove(&symbol);
                }
                let expected_result = (|| {
                    let Type::Function(function_type) = expected_type? else {
                        return None;
                    };
                    Some(function_type.result.as_ref())
                })();
                self.curried_markers_from_annotation = markers_from_annotation
                    && matches!(function.body.as_ref(), Expression::Function(_));
                self.resolve_expression(&function.body, expected_result, None);
                self.curried_markers_from_annotation = false;
                self.pop_scope();
                self.loop_depth = outer_loop_depth;
                self.function_stack.pop();
                let base_name = suggested_function
                    .map(|(name, _)| name.to_owned())
                    .unwrap_or_else(|| format!("function.{}", function_id.0));
                let base_name = mangle_function_name(&base_name);
                // A packaged module is mangled whatever else the program holds:
                // other objects refer to its symbols by name, and its
                // package must name them the same way in every program.
                let name = if self.multiple_modules
                    || self.module_packages[self.current_module.0].is_some()
                    || base_name == "main"
                    || Some(self.current_module) == self.standard_library_core
                    || Some(self.current_module) == self.standard_library_syntax
                    || Some(self.current_module) == self.standard_library_cinterop
                    || Some(self.current_module) == self.standard_library_io
                {
                    format!(
                        "__staple_m{}.{}",
                        self.module_symbol_prefixes[self.current_module.0], base_name
                    )
                } else {
                    base_name
                };
                let captures = self
                    .function_captures
                    .remove(&function_id)
                    .unwrap_or_default();
                if track_caller && !captures.is_empty() {
                    self.diagnostics.push(Diagnostic::new(
                        function.syntax.span.clone(),
                        "a `@track_caller` function cannot capture local variables",
                    ));
                }
                self.functions.push(ResolvedFunction {
                    id: function_id,
                    name,
                    binding_syntax: suggested_function.map(|(_, syntax)| syntax),
                    pattern: function.pattern.clone(),
                    generics: function.generics.clone(),
                    effect_lower_bound: function.effect_lower_bound.clone(),
                    result_annotation: match function.body.as_ref() {
                        Expression::TypeAscription(ascription) => Some(ascription.ty.clone()),
                        _ => None,
                    },
                    binding_annotation: expected_type.cloned(),
                    markers_from_annotation,
                    companion_target: suggested_function.and_then(|(_, syntax)| {
                        self.binding_companion_targets.get(&syntax).cloned()
                    }),
                    type_parameters: suggested_function
                        .and_then(|(_, syntax)| self.binding_type_parameters.get(&syntax).cloned())
                        .unwrap_or_default(),
                    trait_bounds: suggested_function
                        .and_then(|(_, syntax)| self.binding_trait_bounds.get(&syntax).cloned())
                        .unwrap_or_default(),
                    subtype_bounds: suggested_function
                        .and_then(|(_, syntax)| self.binding_subtype_bounds.get(&syntax).cloned())
                        .unwrap_or_default(),
                    equality_bounds: suggested_function
                        .and_then(|(_, syntax)| self.binding_equality_bounds.get(&syntax).cloned())
                        .unwrap_or_default(),
                    captures,
                    track_caller,
                    body: (*function.body).clone(),
                });
                self.pop_type_parameter_scope();
            }
            Expression::TypeApplication(application) => {
                self.resolve_expression(&application.value, None, None);
                for argument in &application.arguments {
                    self.resolve_type(argument);
                }
                if let Some(symbol) = self.symbols.get(&application.value.syntax().id).copied() {
                    self.symbols.insert(application.syntax.id, symbol);
                }
            }
            Expression::TypeAscription(ascription) => {
                self.resolve_type(&ascription.ty);
                self.resolve_expression(
                    &ascription.value,
                    Some(&ascription.ty),
                    suggested_function,
                );
            }
            Expression::Match(match_) => {
                self.resolve_expression(&match_.subject, None, None);
                for arm in &match_.arms {
                    self.resolve_pattern_types(&arm.pattern);
                    self.push_scope();
                    self.declare_pattern(&arm.pattern, None, &mut HashSet::new());
                    self.note_unused_pattern(&arm.pattern, true);
                    self.resolve_expression(&arm.body, expected_type, None);
                    self.pop_scope();
                }
            }
            Expression::Loop(loop_) => {
                self.loop_depth += 1;
                self.resolve_block(&loop_.body);
                self.loop_depth -= 1;
            }
            Expression::Coro(coro) => {
                // A coroutine body is a suspension-permitting scope that does
                // not inherit the enclosing loop. It is not a function
                // boundary for name resolution: outer locals it mentions are
                // captured, exactly as for the synthesized thunk it lowers to.
                //
                // `resolve_block` is called directly rather than through
                // `resolve_expression`, so record the body block's module here
                // for consumers (lowering) that map a thunk body back to its
                // owning module.
                self.syntax_modules
                    .insert(coro.body.syntax.id, self.current_module);
                // The thunk the body lowers to inherits its enclosing
                // function's declared bounds.
                self.expression_function_owners
                    .insert(coro.body.syntax.id, self.function_stack.last().copied());
                let outer_loop_depth = self.loop_depth;
                self.loop_depth = 0;
                self.coro_function_depths.push(self.function_stack.len());
                self.resolve_block(&coro.body);
                self.coro_function_depths.pop();
                self.loop_depth = outer_loop_depth;
            }
            Expression::Await(await_) => {
                self.resolve_expression(&await_.operand, None, None);
            }
            Expression::Resource(resource) => self.resolve_type(&resource.resource),
            Expression::With(with) => {
                self.resolve_type(&with.resource);
                self.resolve_expression(&with.value, Some(&with.resource), None);
                self.resolve_block(&with.body);
            }
            Expression::Block(block) => self.resolve_block(block),
            Expression::Product(product) => {
                for element in &product.elements {
                    if let Some(name) = &element.name {
                        self.warning_facts.account_for(
                            self.current_module,
                            &element.syntax,
                            name,
                            false,
                        );
                    }
                    let singleton_expected = (product.elements.len() == 1 && !element.spread)
                        .then_some(expected_type)
                        .flatten();
                    let singleton_suggestion = (product.elements.len() == 1 && !element.spread)
                        .then_some(suggested_function)
                        .flatten();
                    self.resolve_expression(
                        &element.value,
                        singleton_expected,
                        singleton_suggestion,
                    );
                }
            }
            Expression::RepeatedProduct(repeated) => {
                self.resolve_expression(&repeated.value, None, None);
                self.resolve_repeated_count(&repeated.count);
            }
            Expression::Call(call) => {
                if let Some(primitive) = self.resolve_primitive_macro(&call.callee) {
                    self.macro_calls.insert(call.syntax.id, primitive);
                    self.resolve_expression(&call.argument, None, None);
                    return;
                }
                self.resolve_expression(&call.callee, None, None);
                self.resolve_expression(&call.argument, None, None);
            }
            Expression::Access(access) => {
                if let Accessor::Name(name) | Accessor::Method(name) = &access.accessor {
                    self.warning_facts
                        .account_for(self.current_module, &access.syntax, name, true);
                }
                if let Accessor::Method(name) = &access.accessor {
                    if let Some(symbol) = access
                        .syntax
                        .definition_module()
                        .and_then(|module| {
                            self.definition_context_values
                                .get(module)
                                .and_then(|values| values.get(name))
                                .copied()
                        })
                        .or_else(|| self.lookup(name))
                    {
                        self.pipe_local_references.insert(access.syntax.id, symbol);
                        self.record_capture(symbol);
                    }
                    self.trait_method_references.insert(
                        access.syntax.id,
                        self.visible_trait_methods
                            .get(name)
                            .cloned()
                            .unwrap_or_default(),
                    );
                    return;
                }
                if let Accessor::Name(member_name) = &access.accessor
                    && let Some(trait_id) = self.trait_id_from_expression(&access.value)
                {
                    let methods = self
                        .trait_member_ids
                        .iter()
                        .filter_map(|((owner, name), method)| {
                            (*owner == trait_id && name == member_name).then_some(*method)
                        })
                        .collect::<Vec<_>>();
                    if !methods.is_empty() {
                        self.account_for_path(&access.value);
                        self.trait_method_references
                            .insert(access.syntax.id, methods);
                        if let Expression::Name(trait_name) = access.value.as_ref() {
                            self.trait_references.insert(trait_name.syntax.id, trait_id);
                        }
                    } else {
                        self.diagnostics.push(Diagnostic::new(
                            access.syntax.span.clone(),
                            format!("trait has no member named `{member_name}`"),
                        ));
                    }
                } else if let Some((namespace, item, definition_module, segments)) =
                    qualified_access_path(access)
                    && let Some(module) = definition_module
                        .and_then(|context| {
                            self.definition_context_namespaces
                                .get(context)
                                .and_then(|namespaces| namespaces.get(&namespace))
                                .copied()
                        })
                        .or_else(|| self.lookup_namespace(&namespace))
                {
                    self.account_for_path(&access.value);
                    // `module` is the namespace the full chain resolved to
                    // (e.g. the `io` module for `std.io`). Walk each shorter
                    // prefix's node (`std`) back up the module tree via its
                    // parent. Inline submodules are linked through
                    // `module_parents`; separately-loaded package files are
                    // not, so when that link is missing recover the segment's
                    // module by resolving its own dotted prefix as a
                    // root-qualified namespace (the loader registers every
                    // resolvable prefix, e.g. `package.outer` as well as
                    // `package.outer.inner`).
                    let prefix_parts = namespace.split('.').collect::<Vec<_>>();
                    let mut segment_module = Some(module);
                    for (index, syntax_id) in segments.iter().enumerate().rev() {
                        let current = segment_module.or_else(|| {
                            let prefix = prefix_parts.get(..=index)?.join(".");
                            definition_module
                                .and_then(|context| {
                                    self.definition_context_namespaces
                                        .get(context)
                                        .and_then(|namespaces| namespaces.get(&prefix))
                                        .copied()
                                })
                                .or_else(|| self.lookup_namespace(&prefix))
                        });
                        let Some(current) = current else {
                            break;
                        };
                        self.namespace_references.insert(*syntax_id, current);
                        segment_module = self.module_parents.get(&current).copied();
                    }
                    if let Some(symbol) = self
                        .qualified_interface(module)
                        .values
                        .get(&item)
                        .copied()
                        .or_else(|| self.own_companion_member(module, &item))
                    {
                        self.symbols.insert(access.syntax.id, symbol);
                    } else if self.resolve_blanket_companion_access(access) {
                        // `Type.member` names a blanket companion member.
                    } else if self.qualified_interface(module).macros.contains_key(&item) {
                        self.diagnostics.push(Diagnostic::new(
                            access.syntax.span.clone(),
                            format!("macro `{item}` must be invoked"),
                        ));
                    } else if self.type_namespaces.contains(&module) {
                        self.diagnostics.push(Diagnostic::new(
                            access.syntax.span.clone(),
                            format!(
                                "`{namespace}` has no accessible companion member named `{item}`"
                            ),
                        ));
                    } else {
                        self.diagnostics.push(Diagnostic::new(
                            access.syntax.span.clone(),
                            format!("module `{}` has no public value named `{item}`", namespace),
                        ));
                    }
                } else if !self.resolve_blanket_companion_access(access) {
                    self.resolve_expression(&access.value, None, None);
                }
            }
            Expression::Index(index) => {
                self.resolve_expression(&index.value, None, None);
                self.resolve_expression(&index.index, None, None);
            }
            Expression::Logical(logical) => {
                self.resolve_type(&logical.bool_type);
                self.resolve_expression(&logical.left, None, None);
                self.resolve_expression(&logical.right, None, None);
            }
            Expression::Name(name) if name.name == "_" => {}
            Expression::Name(name) => match (
                name.syntax
                    .definition_module()
                    .and_then(|module| {
                        self.definition_context_values
                            .get(module)
                            .and_then(|values| values.get(&name.name))
                            .copied()
                    })
                    .or_else(|| self.lookup(&name.name)),
                self.visible_trait_methods
                    .get(&name.name)
                    .cloned()
                    .unwrap_or_default(),
            ) {
                (Some(symbol), methods)
                    if !methods.is_empty()
                        && (self.symbol_owners.get(&symbol).is_some_and(Option::is_some)
                            || self.symbol_modules.get(&symbol) == Some(&self.current_module)) =>
                {
                    self.warning_facts.account_for(
                        self.current_module,
                        &name.syntax,
                        &name.name,
                        false,
                    );
                    self.symbols.insert(name.syntax.id, symbol);
                    self.record_capture(symbol);
                    self.check_intrinsic_reference(symbol, &name.syntax.span);
                }
                (Some(_), methods)
                    if !methods.is_empty()
                        && !methods.iter().all(|method| {
                            self.trait_method_traits
                                .get(method)
                                .is_some_and(|trait_id| {
                                    self.standard_index_traits.contains(trait_id)
                                })
                        }) =>
                {
                    self.diagnostics.push(Diagnostic::new(
                        name.syntax.span.clone(),
                        format!("ambiguous name `{}`; qualify the trait method", name.name),
                    ))
                }
                (Some(symbol), _) => {
                    self.warning_facts.account_for(
                        self.current_module,
                        &name.syntax,
                        &name.name,
                        false,
                    );
                    self.symbols.insert(name.syntax.id, symbol);
                    self.record_capture(symbol);
                    self.check_intrinsic_reference(symbol, &name.syntax.span);
                }
                (None, methods) if !methods.is_empty() => {
                    self.warning_facts.account_for(
                        self.current_module,
                        &name.syntax,
                        &name.name,
                        false,
                    );
                    self.trait_method_references.insert(name.syntax.id, methods);
                }
                (None, _) if self.lookup_namespace(&name.name).is_some() => {
                    self.diagnostics.push(Diagnostic::new(
                        name.syntax.span.clone(),
                        format!("module namespace `{}` is not a value", name.name),
                    ))
                }
                (None, _) if self.lookup_macro(&name.name).is_some() => {
                    self.diagnostics.push(Diagnostic::new(
                        name.syntax.span.clone(),
                        format!("macro `{}` must be invoked", name.name),
                    ))
                }
                (None, _) => {
                    let message =
                        unknown_item_message("name", &name.name, &self.private_glob_values);
                    self.diagnostics
                        .push(Diagnostic::new(name.syntax.span.clone(), message));
                }
            },
            Expression::StringTemplate(template) => {
                for part in &template.parts {
                    if let staple_syntax::StringTemplatePart::Interpolation(interpolation) = part {
                        self.resolve_expression(&interpolation.expression, None, None);
                    }
                }
            }
            Expression::Quote(quote) => self.diagnostics.push(Diagnostic::new(
                quote.syntax.span.clone(),
                format!(
                    "`{}` is only available during macro expansion",
                    quote.kind.name()
                ),
            )),
            Expression::Splice(splice) => self.diagnostics.push(Diagnostic::new(
                splice.syntax.span.clone(),
                "splices are only available during macro expansion",
            )),
            Expression::SyntaxArgument(argument) => self.diagnostics.push(Diagnostic::new(
                argument.syntax.span.clone(),
                "grouped type or pattern syntax requires a matching macro parameter",
            )),
            Expression::VisibilityArgument(argument) => self.diagnostics.push(Diagnostic::new(
                argument.syntax.span.clone(),
                "visibility syntax requires a matching macro parameter",
            )),
            Expression::String(_)
            | Expression::CString(_)
            | Expression::Char(_)
            | Expression::Byte(_)
            | Expression::Integer(_)
            | Expression::Float(_) => {}
            Expression::Binary(_) => unreachable!("binary expression was not desugared"),
            Expression::Pipe(_) => unreachable!("pipe expression was not desugared"),
            Expression::Unary(_) => unreachable!("unary expression was not desugared"),
            Expression::Try(_) => unreachable!("try expression was not desugared"),
            Expression::Conversion(_) => unreachable!("conversion expression was not desugared"),
        }
    }

    fn resolve_type(&mut self, ty: &Type) {
        self.resolve_type_with(ty, true);
    }

    /// Resolves the count of a `(value ^ count)` repeated product, which must
    /// denote a compile-time type. Resolving leniently first keeps a name that
    /// is a value from producing a generic unknown-type error; when the name
    /// is a known value, the diagnostic says a value cannot be a count.
    fn resolve_repeated_count(&mut self, count: &Type) {
        if let Type::Named(named) = count {
            self.resolve_type_lenient(count);
            if self.type_parameters.contains_key(&named.syntax.id)
                || self.named_types.contains_key(&named.syntax.id)
            {
                return;
            }
            if named.namespace.is_none() && self.lookup(&named.name).is_some() {
                self.diagnostics.push(Diagnostic::new(
                    named.syntax.span.clone(),
                    format!(
                        "`{}` is a value; an array length must be a type satisfying `Natural`",
                        named.name
                    ),
                ));
                return;
            }
        }
        self.resolve_type(count);
    }

    fn resolve_type_lenient(&mut self, ty: &Type) {
        self.resolve_type_with(ty, false);
    }

    /// Declares a parameter list in the current scope and resolves its bounds.
    fn resolve_value_generics(
        &mut self,
        generics: &staple_syntax::GenericParameters,
        strict: bool,
    ) {
        for parameter in &generics.parameters {
            self.declare_type_parameter_pattern(parameter);
        }
        self.apply_sized_relaxations(&generics.parameters, &generics.sized_relaxations);
        for bound in &generics.trait_bounds {
            if let Some(id) = self.resolve_trait_name(&bound.trait_name) {
                self.trait_references.insert(bound.syntax.id, id);
            }
            for argument in &bound.arguments {
                self.resolve_type_with(argument, strict);
            }
        }
        for bound in &generics.subtype_bounds {
            if let Some(id) = self.lookup_type_parameter(&bound.parameter.name) {
                self.type_parameters.insert(bound.syntax.id, id);
            } else if strict {
                self.diagnostics.push(Diagnostic::new(
                    bound.parameter.syntax.span.clone(),
                    format!(
                        "unknown compile-time parameter `{}` in subtype bound",
                        bound.parameter.name
                    ),
                ));
            }
            self.resolve_type_with(&bound.supertype, strict);
        }
        for bound in &generics.equality_bounds {
            self.resolve_type_with(&bound.left, strict);
            self.resolve_type_with(&bound.right, strict);
        }
    }

    /// Resolve rejected generic types in their own scope so the placement
    /// diagnostic does not turn into spurious unknown-parameter errors.
    fn resolve_forall_type(&mut self, ty: &staple_syntax::ForallType, strict: bool, message: &str) {
        if !message.is_empty() {
            self.diagnostics
                .push(Diagnostic::new(ty.syntax.span.clone(), message));
        }
        self.push_type_parameter_scope();
        self.resolve_value_generics(&ty.generics, strict && message.is_empty());
        self.resolve_type_with(&ty.body, strict);
        self.pop_type_parameter_scope();
    }

    fn resolve_type_with(&mut self, ty: &Type, strict: bool) {
        match ty {
            Type::Forall(ty) => self.resolve_forall_type(ty, strict, ""),
            Type::Named(named) => {
                // An unknown name is an error, unless this is lenient.
                if strict {
                    self.account_for_named_type(named);
                }
                if named.namespace.is_none()
                    && let Some(id) = self.lookup_type_parameter(&named.name)
                {
                    self.type_parameters.insert(named.syntax.id, id);
                    return;
                }
                let resolved = if let Some(namespace) = &named.namespace {
                    named
                        .syntax
                        .definition_module()
                        .and_then(|context| {
                            self.definition_context_namespaces
                                .get(context)
                                .and_then(|namespaces| namespaces.get(namespace))
                                .copied()
                        })
                        .or_else(|| self.lookup_namespace(namespace))
                        .and_then(|module| self.qualified_interface(module).types.get(&named.name))
                        .copied()
                } else {
                    self.lookup_unqualified_type(&named.syntax, &named.name)
                };
                if let Some(id) = resolved {
                    self.named_types.insert(named.syntax.id, id);
                } else if let Some(reference) = named
                    .namespace
                    .as_deref()
                    .and_then(|namespace| self.lookup_associated_type(namespace, &named.name))
                {
                    self.associated_type_references
                        .insert(named.syntax.id, reference);
                } else if strict && named.name != "int" {
                    let mut message =
                        unknown_item_message("type", &named.name, &self.private_glob_types);
                    if named.namespace.is_none()
                        && let Some((_, replacement)) = self
                            .annotation_parameter_hints
                            .iter()
                            .rev()
                            .flat_map(|h| h.iter())
                            .find(|(name, _)| name == &named.name)
                    {
                        message.push_str(&format!("; `{}` is a compile-time parameter of the type annotation, which is not in scope in the function value", named.name));
                        if let Some(replacement) = replacement {
                            message.push_str(&format!(
                                "; use `{replacement}`, the value's own parameter"
                            ));
                        }
                    }
                    self.diagnostics
                        .push(Diagnostic::new(named.syntax.span.clone(), message));
                }
            }
            Type::Product(product) => {
                let defaults_allowed = self.field_default_products.contains(&product.syntax.id);
                for element in &product.elements {
                    if let Some(name) = &element.name {
                        self.warning_facts.account_for(
                            self.current_module,
                            &element.syntax,
                            name,
                            false,
                        );
                    }
                    if element.label
                        && let Some(name) = &element.name
                    {
                        match self.lookup_type_parameter(name) {
                            Some(id) => {
                                self.type_parameters.insert(element.syntax.id, id);
                            }
                            None => self.diagnostics.push(Diagnostic::new(
                                element.syntax.span.clone(),
                                format!("unknown type parameter `{name}` in element label"),
                            )),
                        }
                    }
                    self.resolve_type_with(&element.ty, strict);
                    if let Some(default) = &element.default {
                        if !defaults_allowed {
                            self.diagnostics.push(Diagnostic::new(
                                element.syntax.span.clone(),
                                "field default values are only allowed in the representation of a `wrap` or `from` type declaration",
                            ));
                        }
                        self.resolve_expression(default, Some(&element.ty), None);
                    }
                }
            }
            Type::Sum(sum) => {
                for alternative in &sum.alternatives {
                    self.resolve_type_with(alternative, strict);
                }
            }
            Type::Function(function) => {
                self.resolve_type_with(&function.parameter, strict);
                for resource in &function.effects.resources {
                    self.resolve_type_with(&resource.value_type, strict);
                }
                self.resolve_type_with(&function.result, strict);
            }
            Type::Application(application) => {
                self.resolve_type_with(&application.callee, strict);
                self.resolve_type_with(&application.argument, strict);
            }
            Type::EffectApplication(application) => {
                self.resolve_type_with(&application.callee, strict);
                for resource in &application.effects.resources {
                    self.resolve_type_with(&resource.value_type, strict);
                }
            }
            Type::Array(array) => {
                self.resolve_type_with(&array.element, strict);
                if strict {
                    self.resolve_repeated_count(&array.count);
                } else {
                    self.resolve_type_with(&array.count, false);
                }
            }
            Type::Splice(splice) => {
                if strict {
                    self.diagnostics.push(Diagnostic::new(
                        splice.syntax.span.clone(),
                        "type splices are only available during macro expansion",
                    ));
                }
            }
            Type::Inferred(_) | Type::NumberLiteral(_) | Type::StringLiteral(_) => {}
        }
    }

    /// Resolves `Trait.Name` (optionally module-qualified) to an associated
    /// type of a visible trait.
    fn lookup_associated_type(&self, namespace: &str, name: &str) -> Option<(TraitId, usize)> {
        let trait_id = match namespace.rsplit_once('.') {
            Some((module, trait_name)) => self
                .lookup_namespace(module)
                .and_then(|module| self.qualified_interface(module).traits.get(trait_name))
                .copied(),
            None => self.lookup_trait(namespace, None),
        }?;
        let index = self
            .traits
            .get(&trait_id)?
            .declaration
            .associated_types
            .iter()
            .position(|associated| associated.name == name)?;
        Some((trait_id, index))
    }

    /// Resolves an unqualified trait name. Syntax a macro generated carries
    /// its defining module, and resolves in what that module's body sees, so
    /// a public macro can name a trait its own module imports.
    fn lookup_trait(&self, name: &str, definition_module: Option<usize>) -> Option<TraitId> {
        definition_module
            .and_then(|module| {
                self.definition_context_traits
                    .get(module)?
                    .get(name)
                    .copied()
            })
            .or_else(|| {
                self.declared_traits[self.current_module.0]
                    .get(name)
                    .copied()
            })
            .or_else(|| {
                self.imported_traits
                    .iter()
                    .rev()
                    .find_map(|frame| frame.get(name).copied())
            })
            .or_else(|| self.prelude_traits.get(name).copied())
    }

    fn resolve_trait_name(&mut self, name: &staple_syntax::NamedType) -> Option<TraitId> {
        let resolved = if let Some(namespace) = &name.namespace {
            self.lookup_namespace(namespace)
                .as_ref()
                .and_then(|module| self.qualified_interface(*module).traits.get(&name.name))
                .copied()
        } else {
            self.lookup_trait(&name.name, name.syntax.definition_module())
        };
        if let Some(id) = resolved {
            self.trait_references.insert(name.syntax.id, id);
            self.account_for_named_type(name);
        } else {
            let message = unknown_item_message("trait", &name.name, &self.private_glob_traits);
            self.diagnostics
                .push(Diagnostic::new(name.syntax.span.clone(), message));
        }
        resolved
    }

    fn trait_id_from_expression(&self, expression: &Expression) -> Option<TraitId> {
        match expression {
            Expression::Name(name)
                if name.syntax.definition_module().is_some()
                    && self
                        .standard_library_operator_modules
                        .iter()
                        .any(|module| name.syntax.definition_module() == Some(module.0)) =>
            {
                self.interfaces[name.syntax.definition_module().unwrap()]
                    .traits
                    .get(&name.name)
                    .copied()
            }
            Expression::Name(name) => {
                self.lookup_trait(&name.name, name.syntax.definition_module())
            }
            Expression::Access(access) => {
                let (namespace, name, _, _) = qualified_access_path(access)?;
                self.lookup_namespace(&namespace)
                    .as_ref()
                    .and_then(|module| self.qualified_interface(*module).traits.get(&name))
                    .copied()
            }
            _ => None,
        }
    }

    fn resolve_pattern_types(&mut self, pattern: &Pattern) {
        self.resolve_pattern_types_with(pattern, true);
    }

    fn resolve_pattern_types_lenient(&mut self, pattern: &Pattern) {
        self.resolve_pattern_types_with(pattern, false);
    }

    fn resolve_pattern_types_with(&mut self, pattern: &Pattern, strict: bool) {
        match pattern {
            Pattern::Wildcard(wildcard) => self.resolve_type_with(&wildcard.ty, strict),
            Pattern::StringLiteral(_) | Pattern::CharLiteral(_) => {}
            Pattern::Binding(binding) => {
                let resolution_name = binding.resolution_name.as_deref().unwrap_or(&binding.name);
                if !binding.mutable
                    && matches!(binding.ty, Type::Inferred(_))
                    && let Some(symbol) = binding
                        .syntax
                        .definition_module()
                        .and_then(|module| {
                            self.definition_context_values
                                .get(module)
                                .and_then(|values| values.get(resolution_name))
                                .copied()
                        })
                        .or_else(|| self.lookup(resolution_name))
                    && let Some(id) = self.singleton_values.get(&symbol).copied()
                {
                    self.nominal_patterns.insert(binding.syntax.id, id);
                    if let Some(pattern_symbol) = self.declared_symbols.remove(&binding.syntax.id) {
                        self.symbols.remove(&binding.syntax.id);
                        self.symbol_modules.remove(&pattern_symbol);
                        self.symbol_declarations.remove(&pattern_symbol);
                        self.symbol_declaration_spans.remove(&pattern_symbol);
                        self.mutable_symbols.remove(&pattern_symbol);
                    }
                } else {
                    self.resolve_type_with(&binding.ty, strict);
                }
            }
            Pattern::At(at) => {
                self.resolve_type_with(&at.binding.ty, strict);
                self.resolve_pattern_types_with(&at.pattern, strict);
            }
            Pattern::Product(product) => {
                for element in &product.elements {
                    self.resolve_pattern_types_with(element, strict);
                }
            }
            Pattern::Nominal(pattern) => {
                self.resolve_type_with(
                    &Type::Named(staple_syntax::NamedType {
                        syntax: pattern.syntax.clone(),
                        namespace: pattern.namespace.clone(),
                        name: pattern.name.clone(),
                    }),
                    strict,
                );
                if let Some(annotation) = &pattern.annotation {
                    self.resolve_type_with(annotation, strict);
                }
                self.resolve_pattern_types_with(&pattern.argument, strict);
            }
            Pattern::Splice(splice) => {
                if strict {
                    self.diagnostics.push(Diagnostic::new(
                        splice.syntax.span.clone(),
                        "pattern splices are only available during macro expansion",
                    ));
                }
            }
        }
    }

    /// The type a companion of `ty` extends: `ty` itself, or for an alias the
    /// nominal type at the head of its underlying type, following alias
    /// chains. `None` when an alias names a structural type, which cannot
    /// have companion items.
    fn alias_companion_target(&self, ty: TypeId) -> Option<TypeId> {
        fn head(resolver: &NameResolver, ty: &Type) -> Option<TypeId> {
            match ty {
                Type::Named(named) => resolver.named_types.get(&named.syntax.id).copied(),
                Type::Application(application) => head(resolver, &application.callee),
                Type::EffectApplication(application) => head(resolver, &application.callee),
                _ => None,
            }
        }
        let mut current = ty;
        let mut seen = HashSet::new();
        while self.type_declarations[&current].kind() == staple_syntax::TypeDeclarationKind::Alias {
            if !seen.insert(current) {
                return None;
            }
            current = head(self, self.type_declarations[&current].underlying()?)?;
        }
        Some(current)
    }

    /// Checks every companion block's target. A block for a nominal type,
    /// which the loader grouped into the type's namespace, must belong to
    /// the type's package. A detached block's target is structural, and
    /// needs a component declared in the block's package; the checker
    /// matches it against receivers by identity. Like the trait
    /// implementation orphan rule, this keeps packages from adding competing
    /// members to the same type.
    fn validate_companion_targets(&mut self, program: &Program) {
        for module in program.modules() {
            if !module.companion || module.blanket || module.namespace {
                continue;
            }
            let parent = module.parent.expect("a companion block has a parent");
            let Some(submodule) =
                find_submodule(&program.module(parent).syntax.items, |submodule| {
                    program.child_module(submodule.syntax.id) == Some(module.id)
                })
            else {
                continue;
            };
            let package = program.package_of(module.id);
            let span = submodule.syntax.span.clone();
            if let Some(namespace) = module.companion_namespace {
                let owner = program.module(namespace).parent;
                if owner.is_some_and(|owner| program.package_of(owner) != package) {
                    let target = submodule
                        .companion_target
                        .as_ref()
                        .map_or_else(|| submodule.name.clone(), ToString::to_string);
                    self.diagnostics.push(Diagnostic::new(
                        span,
                        format!(
                            "companion target `{target}` is declared in another package; a package can add companion items only to its own types"
                        ),
                    ));
                }
                continue;
            }
            // Each member carries a resolved copy of the block's target.
            let Some(target) = blanket_member_bindings(&module.syntax.items)
                .into_iter()
                .find_map(|binding| self.binding_companion_targets.get(&binding.syntax.id))
                .or_else(|| self.memberless_companion_targets.get(&module.id))
                .cloned()
            else {
                continue;
            };
            match self.detached_companion_nominal(&target) {
                // Unresolved; already reported.
                None => {}
                Some(Some(ty)) if program.package_of(self.type_modules[&ty]) != package => {
                    self.diagnostics.push(Diagnostic::new(
                        span,
                        format!(
                            "companion target `{target}` is declared in another package; a package can add companion items only to its own types"
                        ),
                    ));
                }
                Some(Some(_)) => self.diagnostics.push(Diagnostic::new(
                    span,
                    format!(
                        "companion target `{target}` must name its type through a declaration or import of the module the block is written in"
                    ),
                )),
                Some(None) => {
                    let mut components = Vec::new();
                    self.collect_type_components(&target, &mut components, &mut HashSet::new());
                    if !components
                        .iter()
                        .any(|ty| program.package_of(self.type_modules[ty]) == package)
                    {
                        self.diagnostics.push(Diagnostic::new(
                            span,
                            format!(
                                "companion target `{target}` has no component declared in the current package; a structural companion needs a type of its own package in its target"
                            ),
                        ));
                    }
                }
            }
        }
        self.settle_type_member_references();
    }

    /// The nominal type a detached companion target denotes: `Some(Some(ty))`
    /// for a nominal type, reached through aliases, `Some(None)` for a
    /// structural type, and `None` when the target did not resolve.
    fn detached_companion_nominal(&self, target: &Type) -> Option<Option<TypeId>> {
        match target {
            Type::Application(application) => self.detached_companion_nominal(&application.callee),
            Type::EffectApplication(application) => {
                self.detached_companion_nominal(&application.callee)
            }
            Type::Named(named) => {
                let ty = *self.named_types.get(&named.syntax.id)?;
                if self.type_declarations[&ty].kind() == staple_syntax::TypeDeclarationKind::Alias {
                    Some(self.alias_companion_target(ty))
                } else {
                    Some(Some(ty))
                }
            }
            _ => Some(None),
        }
    }

    /// The nominal types named anywhere in `ty`, looking through aliases.
    fn collect_type_components(
        &self,
        ty: &Type,
        components: &mut Vec<TypeId>,
        aliases: &mut HashSet<TypeId>,
    ) {
        match ty {
            Type::Named(named) => {
                let Some(id) = self.named_types.get(&named.syntax.id).copied() else {
                    return;
                };
                let declaration = &self.type_declarations[&id];
                if declaration.kind() != staple_syntax::TypeDeclarationKind::Alias {
                    components.push(id);
                } else if aliases.insert(id)
                    && let Some(underlying) = declaration.underlying()
                {
                    self.collect_type_components(underlying, components, aliases);
                }
            }
            Type::Product(product) => {
                for element in &product.elements {
                    self.collect_type_components(&element.ty, components, aliases);
                }
            }
            Type::Sum(sum) => {
                for alternative in &sum.alternatives {
                    self.collect_type_components(alternative, components, aliases);
                }
            }
            Type::Function(function) => {
                self.collect_type_components(&function.parameter, components, aliases);
                self.collect_type_components(&function.result, components, aliases);
            }
            Type::Forall(forall) => self.collect_type_components(&forall.body, components, aliases),
            Type::Application(application) => {
                self.collect_type_components(&application.callee, components, aliases);
                self.collect_type_components(&application.argument, components, aliases);
            }
            Type::EffectApplication(application) => {
                self.collect_type_components(&application.callee, components, aliases);
            }
            Type::Array(array) => {
                self.collect_type_components(&array.element, components, aliases);
                self.collect_type_components(&array.count, components, aliases);
            }
            Type::Inferred(_)
            | Type::NumberLiteral(_)
            | Type::StringLiteral(_)
            | Type::Splice(_) => {}
        }
    }

    /// Settles each `Type.member` reference that named a structural
    /// companion member, keeping the accessible candidates for the checker,
    /// which matches them against `Type`.
    fn settle_type_member_references(&mut self) {
        let mut references = self.type_member_references.drain().collect::<Vec<_>>();
        references.sort_by_key(|(syntax, _)| syntax.0);
        for (access, reference) in references {
            let Some((ty, candidates)) = self.blanket_companion_references.get(&access).cloned()
            else {
                continue;
            };
            let kept = candidates
                .into_iter()
                .filter(|symbol| {
                    self.detached_companion_members
                        .values()
                        .flatten()
                        .find(|member| member.symbol == *symbol)
                        .is_none_or(|member| {
                            member.public || reference.module == member.declaring_module
                        })
                })
                .collect::<Vec<_>>();
            match kept.as_slice() {
                [] => {
                    self.blanket_companion_references.remove(&access);
                    self.symbols.remove(&access);
                    self.diagnostics.push(Diagnostic::new(
                        reference.span,
                        format!(
                            "`{}` has no accessible companion member named `{}`",
                            reference.head, reference.member
                        ),
                    ));
                }
                [symbol] => {
                    self.symbols.insert(access, *symbol);
                    self.blanket_companion_references.insert(access, (ty, kept));
                }
                _ => {
                    self.symbols.remove(&access);
                    self.blanket_companion_references.insert(access, (ty, kept));
                }
            }
        }
    }

    fn validate_representation(&mut self, ty: &Type, required: Visibility) {
        self.validate_type_visibility(ty, required, "representation");
    }

    /// Reports every named type in `ty` less visible than `required`;
    /// `subject` names what `ty` is in the diagnostic.
    fn validate_type_visibility(&mut self, ty: &Type, required: Visibility, subject: &str) {
        match ty {
            Type::Forall(ty) => {
                self.validate_type_visibility(&ty.body, required, subject);
                for bound in &ty.generics.trait_bounds {
                    for argument in &bound.arguments {
                        self.validate_type_visibility(argument, required, subject);
                    }
                }
                for bound in &ty.generics.subtype_bounds {
                    self.validate_type_visibility(&bound.supertype, required, subject);
                }
                for bound in &ty.generics.equality_bounds {
                    self.validate_type_visibility(&bound.left, required, subject);
                    self.validate_type_visibility(&bound.right, required, subject);
                }
            }

            Type::Named(named) => {
                if self.type_parameters.contains_key(&named.syntax.id) {
                    return;
                }
                if let Some(id) = self.named_types.get(&named.syntax.id).copied()
                    && !self.type_declarations[&id].visibility.meets(required)
                {
                    self.diagnostics.push(Diagnostic::new(
                        named.syntax.span.clone(),
                        if required == Visibility::Public {
                            format!("public {subject} references private type `{}`", named.name)
                        } else {
                            format!("package {subject} references private type `{}`", named.name)
                        },
                    ));
                }
            }
            Type::Product(product) => {
                for element in &product.elements {
                    self.validate_type_visibility(&element.ty, required, subject);
                }
            }
            Type::Sum(sum) => {
                for alternative in &sum.alternatives {
                    self.validate_type_visibility(alternative, required, subject);
                }
            }
            Type::Function(function) => {
                self.validate_type_visibility(&function.parameter, required, subject);
                for resource in &function.effects.resources {
                    self.validate_type_visibility(&resource.value_type, required, subject);
                }
                self.validate_type_visibility(&function.result, required, subject);
            }
            Type::Application(application) => {
                self.validate_type_visibility(&application.callee, required, subject);
                self.validate_type_visibility(&application.argument, required, subject);
            }
            Type::EffectApplication(application) => {
                self.validate_type_visibility(&application.callee, required, subject);
                for resource in &application.effects.resources {
                    self.validate_type_visibility(&resource.value_type, required, subject);
                }
            }
            Type::Array(array) => {
                self.validate_type_visibility(&array.element, required, subject);
                self.validate_type_visibility(&array.count, required, subject);
            }
            Type::Inferred(_)
            | Type::NumberLiteral(_)
            | Type::StringLiteral(_)
            | Type::Splice(_) => {}
        }
    }

    fn resolve_block(&mut self, block: &BlockExpression) {
        self.push_scope();
        self.namespaces.push(HashMap::new());
        self.block_types.push(HashMap::new());
        self.imported_types.push(HashMap::new());
        self.imported_macros.push(HashMap::new());
        self.imported_traits.push(HashMap::new());
        for item in &block.items {
            match item {
                Item::Binding(binding)
                    if matches!(binding.kind, BindingKind::Def | BindingKind::Const) =>
                {
                    self.declare_allocated(binding, None);
                }
                Item::Submodule(submodule) => self.declare_block_namespace(submodule),
                Item::TypeDeclaration(declaration) => self.declare_block_type(declaration),
                Item::UseDeclaration(declaration) => self.install_import(declaration),
                _ => {}
            }
        }
        for item in &block.items {
            self.resolve_block_item(item);
        }
        self.imported_traits.pop();
        self.imported_macros.pop();
        self.imported_types.pop();
        self.block_types.pop();
        self.namespaces.pop();
        self.pop_scope();
    }

    fn declare_block_namespace(&mut self, submodule: &Submodule) {
        let Some(&module) = self.submodule_ids.get(&submodule.syntax.id) else {
            return;
        };
        if self.current_scope().contains_key(&submodule.name)
            || self
                .namespaces
                .last()
                .expect("resolver namespace scope")
                .contains_key(&submodule.name)
        {
            self.diagnostics.push(Diagnostic::new(
                submodule.syntax.span.clone(),
                format!("duplicate definition of `{}`", submodule.name),
            ));
            return;
        }
        self.namespaces
            .last_mut()
            .expect("resolver namespace scope")
            .insert(submodule.name.clone(), module);
    }

    fn declare_block_type(&mut self, declaration: &TypeDeclaration) {
        let Some(&id) = self.type_ids_by_syntax.get(&declaration.syntax.id) else {
            return;
        };
        if self
            .block_types
            .last()
            .expect("resolver type scope")
            .contains_key(&declaration.name)
            || self
                .imported_types
                .last()
                .is_some_and(|frame| frame.contains_key(&declaration.name))
        {
            self.diagnostics.push(Diagnostic::new(
                declaration.syntax.span.clone(),
                format!("duplicate type definition of `{}`", declaration.name),
            ));
            return;
        }
        self.block_types
            .last_mut()
            .expect("resolver type scope")
            .insert(declaration.name.clone(), id);
        if let Some(&symbol) = self.type_constructor_symbols.get(&id) {
            if self.current_scope().contains_key(&declaration.name) {
                self.diagnostics.push(Diagnostic::new(
                    declaration.syntax.span.clone(),
                    format!("duplicate definition of `{}`", declaration.name),
                ));
            } else {
                self.current_scope_mut()
                    .insert(declaration.name.clone(), symbol);
            }
        }
    }

    fn declare_pattern(
        &mut self,
        pattern: &Pattern,
        shadow: Option<bool>,
        seen: &mut HashSet<String>,
    ) {
        match pattern {
            Pattern::Wildcard(_)
            | Pattern::StringLiteral(_)
            | Pattern::CharLiteral(_)
            | Pattern::Splice(_) => {}
            Pattern::Binding(binding) => {
                if self.nominal_patterns.contains_key(&binding.syntax.id) {
                    return;
                }
                if !seen.insert(binding.name.clone()) {
                    self.diagnostics.push(Diagnostic::new(
                        binding.syntax.span.clone(),
                        format!(
                            "`{}` is bound more than once in the same pattern",
                            binding.name
                        ),
                    ));
                    return;
                }
                if let Some(symbol) = self.declared_symbols.get(&binding.syntax.id).copied() {
                    self.declare_symbol(
                        &binding.name,
                        binding.syntax.id,
                        binding.syntax.span.clone(),
                        symbol,
                        shadow,
                    );
                } else {
                    self.declare_fresh_name(
                        &binding.name,
                        binding.syntax.id,
                        binding.syntax.span.clone(),
                        shadow,
                    );
                }
                if let Some(symbol) = self.symbols.get(&binding.syntax.id).copied()
                    && binding.mutable
                {
                    self.mutable_symbols.insert(symbol);
                    self.mutable_annotations.insert(symbol);
                }
            }
            Pattern::At(at) => {
                let binding = &at.binding;
                if !seen.insert(binding.name.clone()) {
                    self.diagnostics.push(Diagnostic::new(
                        binding.syntax.span.clone(),
                        format!(
                            "`{}` is bound more than once in the same pattern",
                            binding.name
                        ),
                    ));
                    return;
                }
                if let Some(symbol) = self.declared_symbols.get(&binding.syntax.id).copied() {
                    self.declare_symbol(
                        &binding.name,
                        binding.syntax.id,
                        binding.syntax.span.clone(),
                        symbol,
                        shadow,
                    );
                } else {
                    self.declare_fresh_name(
                        &binding.name,
                        binding.syntax.id,
                        binding.syntax.span.clone(),
                        shadow,
                    );
                }
                if let Some(symbol) = self.symbols.get(&binding.syntax.id).copied()
                    && binding.mutable
                {
                    self.mutable_symbols.insert(symbol);
                    self.mutable_annotations.insert(symbol);
                }
                self.declare_pattern(&at.pattern, shadow, seen);
            }
            Pattern::Product(product) => {
                for element in &product.elements {
                    self.declare_pattern(element, shadow, seen);
                }
            }
            Pattern::Nominal(pattern) => {
                if let Some(id) = self.named_types.get(&pattern.syntax.id).copied() {
                    let declaration = &self.type_declarations[&id];
                    let represented = (declaration.kind().is_wrapper()
                        && declaration.underlying().is_some())
                        || declaration.kind() == staple_syntax::TypeDeclarationKind::Singleton;
                    if !represented {
                        self.diagnostics.push(Diagnostic::new(
                            pattern.syntax.span.clone(),
                            format!("`{}` is not a represented nominal type", pattern.name),
                        ));
                    } else if !self.representation_visible(id, self.current_module) {
                        self.diagnostics.push(Diagnostic::new(
                            pattern.syntax.span.clone(),
                            format!("the representation of `{}` is private", pattern.name),
                        ));
                    } else {
                        self.nominal_patterns.insert(pattern.syntax.id, id);
                    }
                }
                self.declare_pattern(&pattern.argument, shadow, seen);
            }
        }
    }

    fn declare_allocated(&mut self, binding: &Binding, shadow: Option<bool>) {
        let symbol = self
            .declared_symbols
            .get(&binding.syntax.id)
            .copied()
            .unwrap_or_else(|| {
                let symbol = SymbolId(self.next_symbol_id);
                self.next_symbol_id += 1;
                self.symbol_owners
                    .insert(symbol, self.function_stack.last().copied());
                self.symbol_modules.insert(symbol, self.current_module);
                self.symbol_declarations.insert(symbol, binding.syntax.id);
                self.symbol_declaration_spans
                    .insert(symbol, binding.syntax.span.clone());
                symbol
            });
        self.declare_symbol(
            &binding.name,
            binding.syntax.id,
            binding.syntax.span.clone(),
            symbol,
            shadow,
        );
        if let Some(symbol) = self.symbols.get(&binding.syntax.id).copied() {
            if binding.mutable {
                self.mutable_symbols.insert(symbol);
                self.mutable_annotations.insert(symbol);
            }
            if binding.signal {
                self.signal_symbols.insert(symbol);
            }
        }
    }

    fn declare_fresh_name(
        &mut self,
        name: &str,
        syntax: SyntaxId,
        span: Span,
        shadow: Option<bool>,
    ) {
        let symbol = SymbolId(self.next_symbol_id);
        self.next_symbol_id += 1;
        self.symbol_owners
            .insert(symbol, self.function_stack.last().copied());
        self.symbol_modules.insert(symbol, self.current_module);
        self.symbol_declarations.insert(symbol, syntax);
        self.symbol_declaration_spans.insert(symbol, span.clone());
        self.declare_symbol(name, syntax, span, symbol, shadow);
    }

    fn record_capture(&mut self, symbol: SymbolId) {
        // Resource names denote ambient accesses, not captured local storage.
        if self.resource_symbols.contains_key(&symbol) {
            return;
        }
        let Some(mut function) = self.function_stack.last().copied() else {
            return;
        };
        let Some(owner) = self.symbol_owners.get(&symbol).copied().flatten() else {
            return;
        };
        while function != owner {
            let captures = self.function_captures.entry(function).or_default();
            if !captures.contains(&symbol) {
                captures.push(symbol);
            }
            let Some(Some(parent)) = self.function_parents.get(&function).copied() else {
                break;
            };
            function = parent;
        }
    }

    fn declare_symbol(
        &mut self,
        name: &str,
        syntax: SyntaxId,
        span: Span,
        symbol: SymbolId,
        shadow: Option<bool>,
    ) {
        if self.namespaces.iter().any(|frame| frame.contains_key(name)) {
            self.diagnostics.push(Diagnostic::new(
                span,
                format!("duplicate definition of `{name}`"),
            ));
            return;
        }
        if self.current_scope().contains_key(name) {
            let can_shadow = match shadow {
                Some(new_is_pub) => self
                    .current_shadowable()
                    .get(name)
                    .is_some_and(|&existing_is_pub| !(existing_is_pub && new_is_pub)),
                None => false,
            };
            if !can_shadow {
                self.diagnostics.push(Diagnostic::new(
                    span,
                    format!("duplicate definition of `{name}`"),
                ));
                return;
            }
        }
        self.current_scope_mut().insert(name.to_owned(), symbol);
        match shadow {
            Some(is_pub) => {
                self.current_shadowable_mut()
                    .insert(name.to_owned(), is_pub);
            }
            None => {
                self.current_shadowable_mut().remove(name);
            }
        }
        self.symbols.insert(syntax, symbol);
        self.syntax_modules.insert(syntax, self.current_module);
    }

    fn lookup(&self, name: &str) -> Option<SymbolId> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
            .or_else(|| self.prelude_values.get(name).copied())
    }

    /// A member without `pub` of a block in type namespace `namespace`,
    /// reached from the module the block is written in.
    fn own_companion_member(&self, namespace: ModuleId, item: &str) -> Option<SymbolId> {
        let module = self
            .companion_parents
            .get(&self.current_module)
            .copied()
            .unwrap_or(self.current_module);
        self.namespace_blocks
            .get(&namespace)?
            .iter()
            .filter(|block| self.companion_parents.get(block) == Some(&module))
            .find_map(|block| self.module_values[block.0].get(item).copied())
    }

    /// Resolves `Type.member` where `member` is not in `Type`'s namespace:
    /// a blanket companion member, or a member of a detached companion
    /// block, which may be `Type`'s own. Detached candidates are settled once
    /// their blocks' targets are known; the checker verifies that `Type`
    /// satisfies a blanket member's bounds or a structural member's target.
    fn resolve_blanket_companion_access(
        &mut self,
        access: &staple_syntax::AccessExpression,
    ) -> bool {
        let (Accessor::Name(member), Expression::Name(head)) =
            (&access.accessor, access.value.as_ref())
        else {
            return false;
        };
        let detached = self
            .detached_companion_members
            .get(member)
            .into_iter()
            .flatten()
            .map(|member| member.symbol)
            .collect::<Vec<_>>();
        let symbols = self
            .blanket_companion_members
            .get(member)
            .into_iter()
            .flatten()
            .map(|member| member.symbol)
            .chain(detached.iter().copied())
            .collect::<Vec<_>>();
        if symbols.is_empty() {
            return false;
        }
        // A value of the same name keeps ordinary field access, unless it is
        // the type's own constructor or singleton.
        if let Some(value) = self.lookup(&head.name)
            && !self.constructors.contains_key(&value)
            && !self.singleton_values.contains_key(&value)
        {
            return false;
        }
        let Some(ty) = self.lookup_unqualified_type(&head.syntax, &head.name) else {
            return false;
        };
        self.named_types.insert(head.syntax.id, ty);
        if let [symbol] = symbols.as_slice() {
            self.symbols.insert(access.syntax.id, *symbol);
        }
        self.blanket_companion_references
            .insert(access.syntax.id, (ty, symbols));
        if !detached.is_empty() {
            self.type_member_references.insert(
                access.syntax.id,
                TypeMemberReference {
                    span: access.syntax.span.clone(),
                    module: self
                        .companion_parents
                        .get(&self.current_module)
                        .copied()
                        .unwrap_or(self.current_module),
                    head: head.name.clone(),
                    member: member.clone(),
                },
            );
        }
        true
    }

    /// The type an unqualified type name written at `syntax` denotes.
    fn lookup_unqualified_type(
        &self,
        syntax: &staple_syntax::Syntax,
        name: &str,
    ) -> Option<TypeId> {
        syntax
            .definition_module()
            .and_then(|module| {
                self.definition_context_types
                    .get(module)
                    .and_then(|types| types.get(name))
                    .copied()
            })
            .or_else(|| {
                self.block_types
                    .iter()
                    .rev()
                    .find_map(|frame| frame.get(name).copied())
            })
            .or_else(|| {
                self.declared_types[self.current_module.0]
                    .get(name)
                    .copied()
            })
            .or_else(|| {
                self.imported_types
                    .iter()
                    .rev()
                    .find_map(|frame| frame.get(name).copied())
            })
            .or_else(|| self.prelude_types.get(name).copied())
    }

    fn lookup_namespace(&self, name: &str) -> Option<ModuleId> {
        self.namespaces
            .iter()
            .rev()
            .find_map(|frame| frame.get(name).copied())
            .or_else(|| self.prelude_namespaces.get(name).copied())
    }

    fn lookup_macro(&self, name: &str) -> Option<Vec<MacroId>> {
        if self.lookup(name).is_some() {
            return None;
        }
        self.declared_macros[self.current_module.0]
            .get(name)
            .cloned()
            .or_else(|| {
                self.imported_macros
                    .iter()
                    .rev()
                    .find_map(|frame| frame.get(name).cloned())
            })
            .or_else(|| self.prelude_macros.get(name).cloned())
    }

    fn resolve_primitive_macro(&self, callee: &Expression) -> Option<PrimitiveMacro> {
        let ids = match callee {
            Expression::Name(name) => self.lookup_macro(&name.name),
            Expression::Access(access) => {
                let (namespace, item, definition_module, _) = qualified_access_path(access)?;
                definition_module
                    .and_then(|context| {
                        self.definition_context_namespaces
                            .get(context)
                            .and_then(|namespaces| namespaces.get(&namespace))
                            .copied()
                    })
                    .or_else(|| self.lookup_namespace(&namespace))
                    .and_then(|module| self.qualified_interface(module).macros.get(&item))
                    .cloned()
            }
            _ => None,
        }?;
        let mut primitives = ids
            .into_iter()
            .filter_map(|id| self.primitive_macros.get(&id).copied());
        let primitive = primitives.next()?;
        primitives.next().is_none().then_some(primitive)
    }
    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
        self.shadowable.push(HashMap::new());
    }
    fn pop_scope(&mut self) {
        self.scopes.pop();
        self.shadowable.pop();
    }
    fn current_scope(&self) -> &HashMap<String, SymbolId> {
        self.scopes.last().expect("resolver scope")
    }
    fn current_scope_mut(&mut self) -> &mut HashMap<String, SymbolId> {
        self.scopes.last_mut().expect("resolver scope")
    }
    fn current_shadowable(&self) -> &HashMap<String, bool> {
        self.shadowable.last().expect("resolver scope")
    }
    fn current_shadowable_mut(&mut self) -> &mut HashMap<String, bool> {
        self.shadowable.last_mut().expect("resolver scope")
    }
}

/// The names a pattern may bind.
fn pattern_bindings(pattern: &Pattern) -> Vec<&staple_syntax::BindingPattern> {
    match pattern {
        Pattern::Binding(binding) => vec![binding],
        Pattern::At(at) => std::iter::once(&*at.binding)
            .chain(pattern_bindings(&at.pattern))
            .collect(),
        Pattern::Product(product) => product.elements.iter().flat_map(pattern_bindings).collect(),
        Pattern::Nominal(nominal) => pattern_bindings(&nominal.argument),
        Pattern::Wildcard(_)
        | Pattern::StringLiteral(_)
        | Pattern::CharLiteral(_)
        | Pattern::Splice(_) => Vec::new(),
    }
}

fn mutable_pattern_symbols(resolver: &NameResolver, pattern: &Pattern) -> Vec<SymbolId> {
    let mut symbols = Vec::new();
    fn collect(resolver: &NameResolver, pattern: &Pattern, symbols: &mut Vec<SymbolId>) {
        match pattern {
            Pattern::Binding(binding) => {
                if binding.mutable
                    && let Some(symbol) = resolver.symbols.get(&binding.syntax.id).copied()
                {
                    symbols.push(symbol);
                }
            }
            Pattern::At(at) => {
                if at.binding.mutable
                    && let Some(symbol) = resolver.symbols.get(&at.binding.syntax.id).copied()
                {
                    symbols.push(symbol);
                }
                collect(resolver, &at.pattern, symbols);
            }
            Pattern::Product(product) => {
                for element in &product.elements {
                    collect(resolver, element, symbols);
                }
            }
            Pattern::Nominal(nominal) => collect(resolver, &nominal.argument, symbols),
            Pattern::Wildcard(_)
            | Pattern::StringLiteral(_)
            | Pattern::CharLiteral(_)
            | Pattern::Splice(_) => {}
        }
    }
    collect(resolver, pattern, &mut symbols);
    symbols
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitializationState {
    Declared,
    Initializing,
    Initialized,
}

struct InitializationAnalysis {
    checked_symbols: HashSet<SymbolId>,
    checked_reads: HashSet<SyntaxId>,
    diagnostics: Vec<Diagnostic>,
}

#[derive(Clone)]
struct CompileTimeScope {
    frames: Vec<HashMap<String, CompileTimeBindingInfo>>,
    occurrences: HashMap<SyntaxId, CompileTimeBindingInfo>,
    module: ModuleId,
}

impl CompileTimeScope {
    fn new(module: ModuleId, globals: HashMap<String, CompileTimeBindingInfo>) -> Self {
        Self {
            frames: vec![globals],
            occurrences: HashMap::new(),
            module,
        }
    }

    fn declare(
        &mut self,
        syntax: &staple_syntax::Syntax,
        name: String,
        type_display: Option<String>,
        kind: CompileTimeBindingKind,
        mutable: bool,
        declaration_prefix: Option<String>,
    ) {
        let info = CompileTimeBindingInfo {
            declaration: syntax.id,
            declaration_span: syntax.span.clone(),
            name: name.clone(),
            type_display,
            kind,
            mutable,
            declaration_prefix,
            module: self.module,
            definition: None,
        };
        self.frames.last_mut().unwrap().insert(name, info.clone());
        self.occurrences.insert(syntax.id, info);
    }

    fn reference(&mut self, syntax: SyntaxId, name: &str) {
        if let Some(info) = self
            .frames
            .iter()
            .rev()
            .find_map(|frame| frame.get(name))
            .cloned()
        {
            self.occurrences.insert(syntax, info);
        }
    }

    fn lookup_type(&self, name: &str) -> Option<String> {
        self.frames
            .iter()
            .rev()
            .find_map(|frame| frame.get(name))
            .and_then(|info| info.type_display.clone())
    }
}

fn analyze_compile_time_bindings(
    program: &Program,
    helpers: &[(ModuleId, Binding)],
) -> HashMap<SyntaxId, CompileTimeBindingInfo> {
    let mut globals = HashMap::new();
    for (module, helper) in helpers {
        let type_display = helper
            .annotation
            .as_ref()
            .map(ToString::to_string)
            .or_else(|| {
                let value = helper.value.as_ref()?;
                let signature = crate::macro_expand::function_value_signature(value)?;
                Some(match value {
                    Expression::Function(function) if let Some(generics) = &function.generics => {
                        format!("{generics} {signature}")
                    }
                    _ => signature.to_string(),
                })
            });
        globals.insert(
            helper.name.clone(),
            CompileTimeBindingInfo {
                declaration: helper.syntax.id,
                declaration_span: helper.syntax.span.clone(),
                name: helper.name.clone(),
                type_display,
                kind: CompileTimeBindingKind::Helper,
                mutable: false,
                declaration_prefix: Some("def".to_owned()),
                module: *module,
                definition: None,
            },
        );
    }
    let mut result = HashMap::new();
    for (module, helper) in helpers {
        let mut scope = CompileTimeScope::new(*module, globals.clone());
        scope.reference(helper.syntax.id, &helper.name);
        if let Some(value) = &helper.value {
            analyze_compile_helper_expression(value, helper.annotation_body(), &mut scope);
        }
        result.extend(scope.occurrences);
    }
    for source_module in program.modules() {
        for item in &source_module.syntax.items {
            if let Item::MacroDeclaration(declaration) = item
                && let Some(value) = &declaration.value
            {
                let mut scope = CompileTimeScope::new(source_module.id, globals.clone());
                analyze_compile_expression(
                    value,
                    &mut scope,
                    CompileTimeBindingKind::MacroParameter,
                    false,
                );
                result.extend(scope.occurrences);
            }
        }
    }
    result
}

fn compile_pattern_type(pattern: &Pattern, fallback: Option<String>) -> Option<String> {
    match pattern {
        Pattern::At(at) if matches!(at.binding.ty, Type::Inferred(_)) => fallback.or_else(|| {
            crate::macro_expand::pattern_meta_type(pattern)
                .map(|ty| crate::macro_expand::format_meta_type(&ty))
        }),
        Pattern::Binding(binding) if matches!(binding.ty, Type::Inferred(_)) => {
            fallback.or_else(|| {
                crate::macro_expand::pattern_meta_type(pattern)
                    .map(|ty| crate::macro_expand::format_meta_type(&ty))
            })
        }
        Pattern::Wildcard(wildcard) if matches!(wildcard.ty, Type::Inferred(_)) => fallback
            .or_else(|| {
                crate::macro_expand::pattern_meta_type(pattern)
                    .map(|ty| crate::macro_expand::format_meta_type(&ty))
            }),
        _ => crate::macro_expand::pattern_meta_type(pattern)
            .map(|ty| crate::macro_expand::format_meta_type(&ty))
            .or(fallback),
    }
}

fn analyze_compile_helper_expression(
    expression: &Expression,
    annotation: Option<&Type>,
    scope: &mut CompileTimeScope,
) {
    if let (Expression::Function(function), Some(Type::Function(function_type))) =
        (expression, annotation)
    {
        scope.frames.push(HashMap::new());
        declare_compile_helper_parameter(&function.pattern, &function_type.parameter, scope);
        analyze_compile_helper_expression(&function.body, Some(&function_type.result), scope);
        scope.frames.pop();
    } else {
        analyze_compile_expression(
            expression,
            scope,
            CompileTimeBindingKind::HelperParameter,
            false,
        );
    }
}

/// Declares a helper function's top-level parameter pattern against its
/// declared type. A one-product-parameter helper (`(a, b) => ...` typed
/// `(A, B) -> R`) destructures its parameter into a `Pattern::Product`, so
/// this recurses element-by-element against the matching `Type::Product`
/// element types — otherwise every destructured binding would fall through
/// `declare_compile_pattern`'s generic `Pattern::Product` case (which has no
/// per-element type to hand out) to the untyped-parameter default of
/// `SyntaxNode`, hiding the declared type in hover.
fn declare_compile_helper_parameter(
    pattern: &Pattern,
    parameter_type: &Type,
    scope: &mut CompileTimeScope,
) {
    if let (Pattern::Product(pattern_product), Type::Product(type_product)) =
        (pattern, parameter_type)
        && pattern_product.elements.len() == type_product.elements.len()
    {
        for (element_pattern, element_type) in
            pattern_product.elements.iter().zip(&type_product.elements)
        {
            declare_compile_helper_parameter(element_pattern, &element_type.ty, scope);
        }
        return;
    }
    declare_compile_pattern(
        pattern,
        scope,
        CompileTimeBindingKind::HelperParameter,
        Some(parameter_type.to_string()),
    );
}

fn compile_time_builtin_signature(name: &str) -> Option<&str> {
    match name {
        "Ident" => Some("String -> Ident<String>"),
        "CallExpr" => Some("(callee: Expr, argument: Expr) -> CallExpr"),
        "StringExpr" => Some("String -> StringExpr"),
        "BindingPattern" => Some("Ident<String> -> BindingPattern"),
        "NominalPattern" => Some("(name: Ident<String>, argument: Pattern) -> NominalPattern"),
        "Sequence" => {
            Some("<Element> () | (first: Element, rest: Sequence<Element>) -> Sequence<Element>")
        }
        "Separated" => Some(
            "<Element, Separator> (separator: Separator, elements: Sequence<Element>, trailing: Bool) -> Separated<Element, Separator>",
        ),
        "Parenthesized" => Some("<Contents> Contents -> Parenthesized<Contents>"),
        "Bracketed" => Some("<Contents> Contents -> Bracketed<Contents>"),
        "Angled" => Some("<Contents> Contents -> Angled<Contents>"),
        "Braced" => Some("<Contents> Contents -> Braced<Contents>"),
        "TypeDeclarationItem" => Some(
            "(name: Ident<String>, declared_type: Type, type_parameters: Sequence<Ident<String>>, body: Option<TypeBody>, resource_dependencies: Sequence<ResourceDependency>) -> TypeDeclarationItem",
        ),
        "ResourceDependency" => Some("(resource_type: Type, mutable: Bool) -> ResourceDependency"),
        "ProductTypeField" => Some(
            "(name: Option<Ident<String>>, field_type: Type, default: Option<Expr>) -> ProductTypeField",
        ),
        "ProductType" => Some("Sequence<ProductTypeField> -> ProductType"),
        "AliasBody" => Some("Type -> AliasBody<Type>"),
        "WrapperBody" => Some("(Visibility, Type) -> WrapperBody<Visibility, Type>"),
        "FromBody" => Some("(Visibility, Type) -> FromBody<Visibility, Type>"),
        "OpaqueBody" => Some("OpaqueBody"),
        "ModifierCall" => Some(
            "(namespace: Sequence<Ident<String>>, name: Ident<String>, argument: Option<Syntax>) -> ModifierCall",
        ),
        "UnstructuredModifier" => Some("UnstructuredModifier"),
        "ModifiedItem" => Some("(modifiers: Sequence<Modifier>, item: Item) -> ModifiedItem"),
        "Syntax" | "SyntaxNode" | "Expr" | "UnstructuredExpr" | "Type" | "UnstructuredType"
        | "Pattern" | "Item" | "TypeBody" | "UnstructuredItem" | "Modifier" | "Visibility"
        | "MacroCallMetadata" | "Comma" | "Equals" | "FatArrow" => Some(name),
        _ => None,
    }
}

fn declare_compile_pattern(
    pattern: &Pattern,
    scope: &mut CompileTimeScope,
    kind: CompileTimeBindingKind,
    fallback: Option<String>,
) {
    match pattern {
        Pattern::At(at) => {
            let ty = compile_pattern_type(pattern, fallback.clone());
            scope.declare(
                &at.binding.syntax,
                at.binding.name.clone(),
                ty,
                kind,
                at.binding.mutable,
                None,
            );
            declare_compile_pattern(&at.pattern, scope, CompileTimeBindingKind::Local, fallback);
        }
        Pattern::Binding(binding) => {
            let ty = compile_pattern_type(pattern, fallback);
            scope.declare(
                &binding.syntax,
                binding.name.clone(),
                ty,
                kind,
                binding.mutable,
                None,
            );
        }
        Pattern::Product(product) => {
            for element in &product.elements {
                declare_compile_pattern(element, scope, kind, None);
            }
        }
        Pattern::Nominal(nominal) => declare_compile_pattern(&nominal.argument, scope, kind, None),
        Pattern::Wildcard(_)
        | Pattern::StringLiteral(_)
        | Pattern::CharLiteral(_)
        | Pattern::Splice(_) => {}
    }
}

fn compile_expression_type(expression: &Expression, scope: &CompileTimeScope) -> Option<String> {
    match expression {
        Expression::Name(name) => scope.lookup_type(&name.name).or_else(|| {
            matches!(
                name.name.as_str(),
                "Syntax"
                    | "SyntaxNode"
                    | "Expr"
                    | "Ident"
                    | "CallExpr"
                    | "StringExpr"
                    | "UnstructuredExpr"
                    | "Type"
                    | "ProductType"
                    | "UnstructuredType"
                    | "Pattern"
                    | "BindingPattern"
                    | "NominalPattern"
                    | "Item"
                    | "Modifier"
                    | "ModifierCall"
                    | "UnstructuredModifier"
                    | "ModifiedItem"
                    | "TypeDeclarationItem"
                    | "TypeBody"
                    | "AliasBody"
                    | "WrapperBody"
                    | "FromBody"
                    | "OpaqueBody"
                    | "UnstructuredItem"
                    | "Visibility"
                    | "MacroCallMetadata"
                    | "Comma"
                    | "Equals"
                    | "FatArrow"
            )
            .then(|| name.name.clone())
        }),
        Expression::Quote(quote) => Some(match quote.kind {
            staple_syntax::QuoteKind::Quote => "Syntax".to_owned(),
            staple_syntax::QuoteKind::ParseQuote => "SyntaxNode".to_owned(),
        }),
        Expression::String(_) => Some("String".to_owned()),
        Expression::Char(_) => Some("Char".to_owned()),
        Expression::Byte(_) => Some("U8".to_owned()),
        Expression::Integer(_) => Some("Integer".to_owned()),
        Expression::Float(_) => Some("Float".to_owned()),
        Expression::TypeAscription(value) => Some(value.ty.to_string()),
        Expression::Product(product) => Some(format!(
            "({})",
            product
                .elements
                .iter()
                .map(|element| compile_expression_type(&element.value, scope)
                    .unwrap_or_else(|| "?".to_owned()))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Expression::Call(call) => {
            let callee = compile_expression_type(&call.callee, scope)?;
            callee
                .split_once(" -> ")
                .map(|(_, result)| result.to_owned())
        }
        Expression::Block(block) => block.items.last().and_then(|item| match item {
            Item::Expression(value) => compile_expression_type(value, scope),
            Item::Return(value) => compile_expression_type(&value.value, scope),
            _ => None,
        }),
        Expression::Match(value) => value
            .arms
            .first()
            .and_then(|arm| compile_expression_type(&arm.body, scope)),
        _ => None,
    }
}

fn analyze_compile_expression(
    expression: &Expression,
    scope: &mut CompileTimeScope,
    parameter_kind: CompileTimeBindingKind,
    quoted: bool,
) {
    match expression {
        Expression::Function(function) => {
            scope.frames.push(HashMap::new());
            declare_compile_pattern(&function.pattern, scope, parameter_kind, None);
            analyze_compile_expression(&function.body, scope, parameter_kind, quoted);
            scope.frames.pop();
        }
        Expression::Match(value) => {
            analyze_compile_expression(&value.subject, scope, parameter_kind, quoted);
            let subject_type = compile_expression_type(&value.subject, scope);
            for arm in &value.arms {
                scope.frames.push(HashMap::new());
                declare_compile_pattern(
                    &arm.pattern,
                    scope,
                    CompileTimeBindingKind::Local,
                    subject_type.clone(),
                );
                analyze_compile_expression(&arm.body, scope, parameter_kind, quoted);
                scope.frames.pop();
            }
        }
        Expression::Block(block) => {
            scope.frames.push(HashMap::new());
            for item in &block.items {
                analyze_compile_item(item, scope, parameter_kind, quoted);
            }
            scope.frames.pop();
        }
        Expression::Quote(quote) => match &quote.template {
            staple_syntax::QuoteTemplate::Expression(value) => {
                analyze_compile_expression(value, scope, parameter_kind, true)
            }
            staple_syntax::QuoteTemplate::Item(item) => {
                analyze_compile_item(item, scope, parameter_kind, true)
            }
            staple_syntax::QuoteTemplate::Items(items) => {
                for item in items {
                    analyze_compile_item(item, scope, parameter_kind, true);
                }
            }
            staple_syntax::QuoteTemplate::Raw => {}
        },
        Expression::Splice(value) => scope.reference(value.syntax.id, &value.name),
        Expression::Name(value) if !quoted => {
            scope.reference(value.syntax.id, &value.name);
            if !scope.occurrences.contains_key(&value.syntax.id)
                && compile_time_builtin_signature(&value.name).is_some()
            {
                scope.occurrences.insert(
                    value.syntax.id,
                    CompileTimeBindingInfo {
                        declaration: value.syntax.id,
                        declaration_span: Span::Compiler,
                        name: value.name.clone(),
                        type_display: compile_time_builtin_signature(&value.name)
                            .map(str::to_owned),
                        kind: CompileTimeBindingKind::Builtin,
                        mutable: false,
                        declaration_prefix: None,
                        module: scope.module,
                        definition: None,
                    },
                );
            }
        }
        Expression::TypeApplication(value) => {
            analyze_compile_expression(&value.value, scope, parameter_kind, quoted)
        }
        Expression::TypeAscription(value) => {
            analyze_compile_expression(&value.value, scope, parameter_kind, quoted)
        }
        Expression::Product(value) => {
            for element in &value.elements {
                analyze_compile_expression(&element.value, scope, parameter_kind, quoted);
            }
        }
        Expression::RepeatedProduct(value) => {
            analyze_compile_expression(&value.value, scope, parameter_kind, quoted);
        }
        Expression::Call(value) => {
            analyze_compile_expression(&value.callee, scope, parameter_kind, quoted);
            analyze_compile_expression(&value.argument, scope, parameter_kind, quoted);
        }
        Expression::Access(value) => {
            analyze_compile_expression(&value.value, scope, parameter_kind, quoted)
        }
        Expression::Index(value) => {
            analyze_compile_expression(&value.value, scope, parameter_kind, quoted);
            analyze_compile_expression(&value.index, scope, parameter_kind, quoted);
        }
        Expression::Loop(value) => {
            for item in &value.body.items {
                analyze_compile_item(item, scope, parameter_kind, quoted);
            }
        }
        Expression::With(value) => {
            analyze_compile_expression(&value.value, scope, parameter_kind, quoted);
            for item in &value.body.items {
                analyze_compile_item(item, scope, parameter_kind, quoted);
            }
        }
        _ => {}
    }
}

fn analyze_compile_item(
    item: &Item,
    scope: &mut CompileTimeScope,
    parameter_kind: CompileTimeBindingKind,
    quoted: bool,
) {
    if quoted {
        match item {
            Item::Expression(value) => {
                analyze_compile_expression(value, scope, parameter_kind, true)
            }
            Item::Binding(binding) => {
                if let Some(value) = &binding.value {
                    analyze_compile_expression(value, scope, parameter_kind, true);
                }
            }
            Item::PatternBinding(binding) => {
                analyze_compile_expression(&binding.value, scope, parameter_kind, true)
            }
            _ => {}
        }
        return;
    }
    match item {
        Item::Binding(binding) => {
            if let Some(value) = &binding.value {
                analyze_compile_expression(value, scope, parameter_kind, false);
            }
            let ty = binding
                .annotation_body()
                .map(ToString::to_string)
                .or_else(|| {
                    binding
                        .value
                        .as_ref()
                        .and_then(|value| compile_expression_type(value, scope))
                });
            let mut prefix = binding.keyword().unwrap_or_default().to_owned();
            if binding.mutable {
                prefix.push_str(" mut");
            }
            scope.declare(
                &binding.syntax,
                binding.name.clone(),
                ty,
                CompileTimeBindingKind::Local,
                binding.mutable,
                Some(prefix),
            );
        }
        Item::PatternBinding(binding) => {
            analyze_compile_expression(&binding.value, scope, parameter_kind, false);
            let ty = compile_expression_type(&binding.value, scope);
            declare_compile_pattern(&binding.pattern, scope, CompileTimeBindingKind::Local, ty);
        }
        Item::Assignment(value) => {
            analyze_compile_expression(&value.target, scope, parameter_kind, false);
            analyze_compile_expression(&value.value, scope, parameter_kind, false);
        }
        Item::Expression(value) => analyze_compile_expression(value, scope, parameter_kind, false),
        Item::Return(value) => {
            analyze_compile_expression(&value.value, scope, parameter_kind, false)
        }
        Item::Break(value) => {
            if let Some(value) = &value.value {
                analyze_compile_expression(value, scope, parameter_kind, false);
            }
        }
        _ => {}
    }
}

struct InitializationAnalyzer<'a> {
    module: &'a ResolvedModule,
    checked_symbols: HashSet<SymbolId>,
    checked_reads: HashSet<SyntaxId>,
    diagnosed_reads: HashSet<SyntaxId>,
    diagnostics: Vec<Diagnostic>,
}

impl<'a> InitializationAnalyzer<'a> {
    fn new(module: &'a ResolvedModule) -> Self {
        Self {
            module,
            checked_symbols: HashSet::new(),
            checked_reads: HashSet::new(),
            diagnosed_reads: HashSet::new(),
            diagnostics: Vec::new(),
        }
    }

    fn analyze(mut self) -> InitializationAnalysis {
        let mut globals = HashMap::new();
        for source_module in self.module.program().modules() {
            for item in &source_module.syntax.items {
                match item {
                    Item::Binding(binding) => {
                        if let Some(symbol) = self.module.symbol_for(binding.syntax.id) {
                            globals.insert(symbol, InitializationState::Declared);
                        }
                    }
                    Item::PatternBinding(binding) => {
                        self.set_pattern_state(
                            &binding.pattern,
                            InitializationState::Declared,
                            &mut globals,
                        );
                    }
                    Item::Assignment(_)
                    | Item::Return(_)
                    | Item::Break(_)
                    | Item::Continue(_)
                    | Item::Expression(_)
                    | Item::Submodule(_)
                    | Item::TypeDeclaration(_)
                    | Item::UseDeclaration(_) => {}
                    _ => {}
                }
            }
        }

        for module_id in self.module.program().initialization_order() {
            let items = self
                .module
                .program()
                .module(*module_id)
                .syntax
                .items
                .clone();
            for item in &items {
                if matches!(
                    item,
                    Item::Binding(_)
                        | Item::PatternBinding(_)
                        | Item::Assignment(_)
                        | Item::Return(_)
                        | Item::Break(_)
                        | Item::Continue(_)
                        | Item::Expression(_)
                ) {
                    self.item(item, &mut globals, &HashMap::new(), true);
                }
            }
        }

        InitializationAnalysis {
            checked_symbols: self.checked_symbols,
            checked_reads: self.checked_reads,
            diagnostics: self.diagnostics,
        }
    }

    fn item(
        &mut self,
        item: &Item,
        local: &mut HashMap<SymbolId, InitializationState>,
        outer: &HashMap<SymbolId, InitializationState>,
        module_level: bool,
    ) {
        match item {
            Item::Binding(binding) => {
                let symbol = self.module.symbol_for(binding.syntax.id);
                if binding.kind == BindingKind::Def {
                    if let Some(symbol) = symbol
                        && binding.value.is_some()
                    {
                        local.insert(symbol, InitializationState::Initializing);
                    }
                    if let Some(value) = &binding.value {
                        self.expression(value, local, outer);
                        if let Some(symbol) = symbol {
                            local.insert(symbol, InitializationState::Initialized);
                        }
                    }
                } else {
                    if let Some(value) = &binding.value {
                        self.expression(value, local, outer);
                    }
                    if let Some(symbol) = symbol {
                        local.insert(
                            symbol,
                            if binding.value.is_some() {
                                InitializationState::Initialized
                            } else {
                                InitializationState::Declared
                            },
                        );
                    }
                }
            }
            Item::PatternBinding(binding) => {
                if module_level {
                    self.set_pattern_state(
                        &binding.pattern,
                        InitializationState::Initializing,
                        local,
                    );
                }
                self.expression(&binding.value, local, outer);
                self.set_pattern_state(&binding.pattern, InitializationState::Initialized, local);
            }
            Item::Assignment(assignment) => {
                self.expression(&assignment.target, local, outer);
                self.expression(&assignment.value, local, outer);
            }
            Item::Return(item) => self.expression(&item.value, local, outer),
            Item::Break(item) => {
                if let Some(value) = &item.value {
                    self.expression(value, local, outer);
                }
            }
            Item::Continue(_) => {}
            Item::Expression(expression) => self.expression(expression, local, outer),
            Item::Submodule(_) => {}
            Item::TypeDeclaration(_) => {}
            Item::UseDeclaration(_) => {}
            _ => {}
        }
    }

    fn expression(
        &mut self,
        expression: &Expression,
        local: &mut HashMap<SymbolId, InitializationState>,
        outer: &HashMap<SymbolId, InitializationState>,
    ) {
        match expression {
            Expression::Function(function) => {
                let mut snapshot = outer.clone();
                snapshot.extend(local.iter().map(|(symbol, state)| (*symbol, *state)));
                let mut function_local = HashMap::new();
                self.set_pattern_state(
                    &function.pattern,
                    InitializationState::Initialized,
                    &mut function_local,
                );
                self.expression(&function.body, &mut function_local, &snapshot);
            }
            Expression::TypeApplication(application) => {
                self.expression(&application.value, local, outer)
            }
            Expression::TypeAscription(ascription) => {
                self.expression(&ascription.value, local, outer)
            }
            Expression::Match(match_) => {
                self.expression(&match_.subject, local, outer);
                for arm in &match_.arms {
                    let mut arm_local = local.clone();
                    self.set_pattern_state(
                        &arm.pattern,
                        InitializationState::Initialized,
                        &mut arm_local,
                    );
                    self.expression(&arm.body, &mut arm_local, outer);
                }
            }
            Expression::Loop(loop_) => {
                self.expression(&Expression::Block(loop_.body.clone()), local, outer);
            }
            Expression::Coro(coro) => {
                // Like a closure, a coroutine captures references for deferred
                // use rather than evaluating them at construction.
                let mut snapshot = outer.clone();
                snapshot.extend(local.iter().map(|(symbol, state)| (*symbol, *state)));
                let mut body_local = HashMap::new();
                self.expression(
                    &Expression::Block(coro.body.clone()),
                    &mut body_local,
                    &snapshot,
                );
            }
            Expression::Await(await_) => self.expression(&await_.operand, local, outer),
            Expression::Resource(_) => {}
            Expression::With(with) => {
                self.expression(&with.value, local, outer);
                self.expression(&Expression::Block(with.body.clone()), local, outer);
            }
            Expression::Block(block) => {
                let original = local.clone();
                for item in &block.items {
                    if let Item::Binding(binding) = item
                        && binding.kind == BindingKind::Def
                        && let Some(symbol) = self.module.symbol_for(binding.syntax.id)
                    {
                        local.insert(symbol, InitializationState::Declared);
                    }
                }
                for item in &block.items {
                    self.item(item, local, outer, false);
                }
                *local = original;
            }
            Expression::Product(product) => {
                for element in &product.elements {
                    self.expression(&element.value, local, outer);
                }
            }
            Expression::RepeatedProduct(repeated) => {
                self.expression(&repeated.value, local, outer);
            }
            Expression::Call(call) => {
                self.expression(&call.callee, local, outer);
                self.expression(&call.argument, local, outer);
            }
            Expression::Access(access) => {
                if let Some(symbol) = self.module.symbol_for(access.syntax.id) {
                    self.read(
                        symbol,
                        access.syntax.id,
                        access.syntax.span.clone(),
                        local,
                        outer,
                    );
                } else {
                    self.expression(&access.value, local, outer);
                }
            }
            Expression::Index(index) => {
                self.expression(&index.value, local, outer);
                self.expression(&index.index, local, outer);
            }
            Expression::Logical(logical) => {
                self.expression(&logical.left, local, outer);
                self.expression(&logical.right, local, outer);
            }
            Expression::Name(name) => {
                if let Some(symbol) = self.module.symbol_for(name.syntax.id) {
                    self.read(
                        symbol,
                        name.syntax.id,
                        name.syntax.span.clone(),
                        local,
                        outer,
                    );
                }
            }
            Expression::SyntaxArgument(_)
            | Expression::VisibilityArgument(_)
            | Expression::Quote(_)
            | Expression::Splice(_)
            | Expression::String(_)
            | Expression::StringTemplate(_)
            | Expression::CString(_)
            | Expression::Char(_)
            | Expression::Byte(_)
            | Expression::Integer(_)
            | Expression::Float(_) => {}
            Expression::Binary(_) => unreachable!("binary expression was not desugared"),
            Expression::Pipe(_) => unreachable!("pipe expression was not desugared"),
            Expression::Unary(_) => unreachable!("unary expression was not desugared"),
            Expression::Try(_) => unreachable!("try expression was not desugared"),
            Expression::Conversion(_) => unreachable!("conversion expression was not desugared"),
        }
    }

    fn read(
        &mut self,
        symbol: SymbolId,
        syntax: SyntaxId,
        span: Span,
        local: &HashMap<SymbolId, InitializationState>,
        outer: &HashMap<SymbolId, InitializationState>,
    ) {
        if let Some(state) = local.get(&symbol) {
            if *state != InitializationState::Initialized && self.diagnosed_reads.insert(syntax) {
                self.diagnostics.push(Diagnostic::new(
                    span,
                    "binding is read before it is initialized",
                ));
            }
        } else if outer
            .get(&symbol)
            .is_some_and(|state| *state != InitializationState::Initialized)
        {
            self.checked_symbols.insert(symbol);
            self.checked_reads.insert(syntax);
        }
    }

    fn set_pattern_state(
        &self,
        pattern: &Pattern,
        state: InitializationState,
        states: &mut HashMap<SymbolId, InitializationState>,
    ) {
        match pattern {
            Pattern::Wildcard(_)
            | Pattern::StringLiteral(_)
            | Pattern::CharLiteral(_)
            | Pattern::Splice(_) => {}
            Pattern::Binding(binding) => {
                if let Some(symbol) = self.module.symbol_for(binding.syntax.id) {
                    states.insert(symbol, state);
                }
            }
            Pattern::At(at) => {
                if let Some(symbol) = self.module.symbol_for(at.binding.syntax.id) {
                    states.insert(symbol, state);
                }
                self.set_pattern_state(&at.pattern, state, states);
            }
            Pattern::Product(product) => {
                for element in &product.elements {
                    self.set_pattern_state(element, state, states);
                }
            }
            Pattern::Nominal(pattern) => self.set_pattern_state(&pattern.argument, state, states),
        }
    }
}

/// Finds `type` declarations nested inside block expressions anywhere in
/// `items`, without descending into an `Item::Submodule`'s own body (that
/// submodule is a separate flat `SourceModule`, visited independently by
/// `collect_interfaces`'s own per-module loop).
fn find_block_type_declarations<'a>(items: &'a [Item], out: &mut Vec<&'a TypeDeclaration>) {
    for item in items {
        find_block_type_declarations_in_item(item, out);
    }
}

fn find_block_type_declarations_in_item<'a>(item: &'a Item, out: &mut Vec<&'a TypeDeclaration>) {
    match item {
        Item::Modified(modified) => find_block_type_declarations_in_item(&modified.item, out),
        Item::VisibilityMacroInvocation(invocation) => {
            find_block_type_declarations_in_expression(&invocation.expression, out)
        }
        Item::VisibilitySplice(splice) => find_block_type_declarations_in_item(&splice.item, out),
        Item::ItemSplice(_)
        | Item::UseDeclaration(_)
        | Item::Submodule(_)
        | Item::TypeDeclaration(_) => {}
        Item::ExternBlock(block) => {
            for binding in &block.bindings {
                if let Some(value) = &binding.value {
                    find_block_type_declarations_in_expression(value, out);
                }
            }
        }
        Item::MacroDeclaration(declaration) => {
            if let Some(value) = &declaration.value {
                find_block_type_declarations_in_expression(value, out);
            }
        }
        Item::TraitDeclaration(declaration) => {
            for member in &declaration.members {
                if let Some(default) = &member.default {
                    find_block_type_declarations_in_expression(default, out);
                }
            }
        }
        Item::TraitImplementation(implementation) => {
            for member in &implementation.members {
                find_block_type_declarations_in_expression(&member.value, out);
            }
        }
        item @ (Item::Binding(_)
        | Item::PatternBinding(_)
        | Item::Assignment(_)
        | Item::Return(_)
        | Item::Break(_)
        | Item::Continue(_)
        | Item::Expression(_)) => find_block_type_declarations_in_block_item(item, out),
    }
}

fn find_block_type_declarations_in_block_item<'a>(
    item: &'a Item,
    out: &mut Vec<&'a TypeDeclaration>,
) {
    match item {
        Item::Binding(binding) => {
            if let Some(value) = &binding.value {
                find_block_type_declarations_in_expression(value, out);
            }
        }
        Item::PatternBinding(binding) => {
            find_block_type_declarations_in_expression(&binding.value, out)
        }
        Item::Assignment(assignment) => {
            find_block_type_declarations_in_expression(&assignment.target, out);
            find_block_type_declarations_in_expression(&assignment.value, out);
        }
        Item::Return(item) => find_block_type_declarations_in_expression(&item.value, out),
        Item::Break(item) => {
            if let Some(value) = &item.value {
                find_block_type_declarations_in_expression(value, out);
            }
        }
        Item::Continue(_) => {}
        Item::Expression(expression) => find_block_type_declarations_in_expression(expression, out),
        Item::Submodule(_) => {}
        Item::TypeDeclaration(declaration) => out.push(declaration),
        Item::UseDeclaration(_) => {}
        _ => {}
    }
}

fn find_block_type_declarations_in_expression<'a>(
    expression: &'a Expression,
    out: &mut Vec<&'a TypeDeclaration>,
) {
    match expression {
        Expression::Function(function) => {
            find_block_type_declarations_in_expression(&function.body, out)
        }
        Expression::TypeApplication(application) => {
            find_block_type_declarations_in_expression(&application.value, out)
        }
        Expression::TypeAscription(ascription) => {
            find_block_type_declarations_in_expression(&ascription.value, out)
        }
        Expression::Match(match_) => {
            find_block_type_declarations_in_expression(&match_.subject, out);
            for arm in &match_.arms {
                find_block_type_declarations_in_expression(&arm.body, out);
            }
        }
        Expression::Loop(loop_) => find_block_type_declarations_in_block(&loop_.body, out),
        Expression::Coro(coro) => find_block_type_declarations_in_block(&coro.body, out),
        Expression::Await(await_) => {
            find_block_type_declarations_in_expression(&await_.operand, out)
        }
        Expression::Resource(_) => {}
        Expression::With(with) => {
            find_block_type_declarations_in_expression(&with.value, out);
            find_block_type_declarations_in_block(&with.body, out);
        }
        Expression::Block(block) => find_block_type_declarations_in_block(block, out),
        Expression::Product(product) => {
            for element in &product.elements {
                find_block_type_declarations_in_expression(&element.value, out);
            }
        }
        Expression::RepeatedProduct(repeated) => {
            find_block_type_declarations_in_expression(&repeated.value, out);
        }
        Expression::Call(call) => {
            find_block_type_declarations_in_expression(&call.callee, out);
            find_block_type_declarations_in_expression(&call.argument, out);
        }
        Expression::Access(access) => {
            find_block_type_declarations_in_expression(&access.value, out)
        }
        Expression::Index(index) => {
            find_block_type_declarations_in_expression(&index.value, out);
            find_block_type_declarations_in_expression(&index.index, out);
        }
        Expression::Logical(logical) => {
            find_block_type_declarations_in_expression(&logical.left, out);
            find_block_type_declarations_in_expression(&logical.right, out);
        }
        Expression::SyntaxArgument(_)
        | Expression::VisibilityArgument(_)
        | Expression::Quote(_)
        | Expression::Splice(_)
        | Expression::Name(_)
        | Expression::String(_)
        | Expression::StringTemplate(_)
        | Expression::CString(_)
        | Expression::Char(_)
        | Expression::Byte(_)
        | Expression::Integer(_)
        | Expression::Float(_) => {}
        Expression::Binary(_) => unreachable!("binary expression was not desugared"),
        Expression::Pipe(_) => unreachable!("pipe expression was not desugared"),
        Expression::Unary(_) => unreachable!("unary expression was not desugared"),
        Expression::Try(_) => unreachable!("try expression was not desugared"),
        Expression::Conversion(_) => unreachable!("conversion expression was not desugared"),
    }
}

fn find_block_type_declarations_in_block<'a>(
    block: &'a BlockExpression,
    out: &mut Vec<&'a TypeDeclaration>,
) {
    for item in &block.items {
        find_block_type_declarations_in_block_item(item, out);
    }
}

/// A resolved module with the diagnostics recovered from, or the diagnostics
/// that stopped resolution.
type RecoveredResolution = Result<(ResolvedModule, Vec<Diagnostic>), Vec<Diagnostic>>;

/// Syntax ids of the `Name`/`Access` nodes making up the namespace portion
/// of a qualified access chain, in outermost-first order (e.g. for
/// `std.io.println`, the id of the `std` name node then the id of the
/// `std.io` access node).
type QualifiedAccessSegments = Vec<SyntaxId>;

fn qualified_access_path(
    access: &staple_syntax::AccessExpression,
) -> Option<(String, String, Option<usize>, QualifiedAccessSegments)> {
    fn collect(
        expression: &Expression,
        parts: &mut Vec<String>,
        segments: &mut QualifiedAccessSegments,
    ) -> Option<Option<usize>> {
        match expression {
            Expression::Name(name) => {
                parts.push(name.name.clone());
                segments.push(name.syntax.id);
                Some(name.syntax.definition_module())
            }
            Expression::Access(access) => {
                let definition_module = collect(&access.value, parts, segments)?;
                let Accessor::Name(name) = &access.accessor else {
                    return None;
                };
                parts.push(name.clone());
                segments.push(access.syntax.id);
                Some(definition_module)
            }
            _ => None,
        }
    }

    let mut parts = Vec::new();
    let mut segments = Vec::new();
    let definition_module = collect(&access.value, &mut parts, &mut segments)?;
    let Accessor::Name(item) = &access.accessor else {
        return None;
    };
    parts.push(item.clone());
    let item = parts.pop()?;
    (!parts.is_empty()).then(|| (parts.join("."), item, definition_module, segments))
}

/// The name a function is declared under. A name that is not an identifier,
/// such as an operator's, is spelled in hex.
pub(crate) fn mangle_function_name(name: &str) -> String {
    let mut characters = name.chars();
    let ordinary = characters
        .next()
        .is_some_and(|first| first == '_' || first.is_alphabetic())
        && characters.all(|character| character == '_' || character.is_alphanumeric());
    if ordinary {
        name.to_owned()
    } else {
        let encoded = name
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        format!("operator.{encoded}")
    }
}

/// The bindings a blanket companion block declares, looking through the
/// modifiers and splices that may wrap them.
/// The submodule declaration in `items` that `matches`, looking through
/// modifiers.
fn find_submodule(
    items: &[Item],
    matches: impl Fn(&staple_syntax::Submodule) -> bool + Copy,
) -> Option<&staple_syntax::Submodule> {
    items.iter().find_map(|item| match item {
        Item::Submodule(submodule) if matches(submodule) => Some(&**submodule),
        Item::Modified(modified) => find_submodule(std::slice::from_ref(&modified.item), matches),
        _ => None,
    })
}

fn blanket_member_bindings(items: &[Item]) -> Vec<&staple_syntax::Binding> {
    let mut bindings: Vec<&staple_syntax::Binding> = Vec::new();
    for item in items {
        match item {
            Item::Binding(binding) => bindings.push(binding),
            Item::ExternBlock(block) => bindings.extend(&block.bindings),
            Item::Modified(modified) => bindings.extend(blanket_member_bindings(
                std::slice::from_ref(&modified.item),
            )),
            Item::VisibilitySplice(splice) => {
                bindings.extend(blanket_member_bindings(std::slice::from_ref(&splice.item)))
            }
            _ => {}
        }
    }
    bindings
}

/// The module an inline submodule's name refers to. A `companion` block's
/// name refers to no module: its members are reached through its target.
fn namespace_child(program: &Program, submodule: &staple_syntax::Submodule) -> Option<ModuleId> {
    program.namespace_child(submodule.syntax.id)
}

/// Collects the products whose fields may declare defaults in a `wrap`/`from`
/// representation: the representation product itself and every product
/// nested in its fields. Products inside function types or type arguments
/// are parameter or instantiation positions, not construction sites, so they
/// are not collected.
fn collect_field_default_products(ty: &Type, products: &mut HashSet<SyntaxId>) {
    if let Type::Product(product) = ty {
        products.insert(product.syntax.id);
        for element in &product.elements {
            collect_field_default_products(&element.ty, products);
        }
    }
}
