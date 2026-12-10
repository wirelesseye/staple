//! Compile-time support for `std.syntax.Parse`.
//!
//! The built-in syntax nodes implement `Parse` with ordinary `impl` items in
//! `std/syntax.sta`; user programs add their own. These items are compile-time
//! code: they run in compiled macro code and are dropped from the expanded
//! program. This module recognizes them, and the [`SyntaxIntrinsic`]s that
//! `std.syntax` declares for compile-time code.

use super::*;

/// The `std.syntax` functions the compiler implements itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SyntaxIntrinsic {
    Stream,
    Remaining,
    TakeRest,
    Offset,
    CloneSyntax,
    /// A float companion intrinsic (`__f64_floor`, `__f32_from_bits`, ...),
    /// so `const` initializers fold them with the results LLVM produces at
    /// run time.
    Float(crate::IntrinsicFunction),
    /// An integer companion intrinsic (`__i32_overflowing_add`,
    /// `__u64_count_ones`, ...), folded at the intrinsic's own width.
    Integer(crate::IntrinsicFunction),
}

/// Whether `name` is a `std.syntax` function that the macro runtime provides.
pub(crate) fn is_macro_runtime_intrinsic(name: &str) -> bool {
    crate::macro_runtime::intrinsics::lookup(name).is_some()
}

impl SyntaxIntrinsic {
    pub(super) fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "stream" => Self::Stream,
            "remaining" => Self::Remaining,
            "__take_rest" => Self::TakeRest,
            "__offset" => Self::Offset,
            "__clone_syntax" => Self::CloneSyntax,
            _ => return None,
        })
    }

    /// The float intrinsic a name in a float companion declares.
    pub(super) fn from_float_name(name: &str) -> Option<Self> {
        let (float, suffix) = crate::FloatType::ALL.into_iter().find_map(|float| {
            name.strip_prefix(&format!("__{}_", float.intrinsic_name()))
                .map(|suffix| (float, suffix))
        })?;
        crate::float_companion_intrinsics(float)
            .into_iter()
            .find(|(candidate, _)| *candidate == suffix)
            .map(|(_, intrinsic)| Self::Float(intrinsic))
    }

    /// The integer intrinsic a name in an integer companion declares.
    pub(super) fn from_integer_name(name: &str) -> Option<Self> {
        let (integer, suffix) = crate::IntegerType::ALL.into_iter().find_map(|integer| {
            name.strip_prefix(&format!("__{}_", integer.intrinsic_name()))
                .map(|suffix| (integer, suffix))
        })?;
        crate::integer_companion_intrinsics(integer)
            .into_iter()
            .find(|(candidate, _)| *candidate == suffix)
            .map(|(_, intrinsic)| Self::Integer(intrinsic))
    }
}

impl MacroExpander {
    /// Whether `named` (written in `module`) names the `Parse` trait.
    pub(super) fn names_parse_trait(
        &self,
        module: ModuleId,
        named: &staple_syntax::NamedType,
    ) -> bool {
        let helper = match &named.namespace {
            None => self.lookup_helper(module, &named.name),
            Some(namespace) => self.scopes[module.0]
                .namespaces
                .get(namespace)
                .and_then(|target| self.scopes[target.0].helpers.get(&named.name))
                .cloned(),
        };
        helper.is_some_and(|helper| self.is_parse_trait(&helper))
    }

    /// Records the names of `std.syntax`'s compile-time items, and the ones
    /// every closure library carries: the implementations, which the code
    /// compiled for a call reaches through its traits, the macro runtime's
    /// intrinsics, and the functions the compiler names, as `__quote`. The
    /// rest of the library is carried where a closure reaches it. Closures
    /// stop at all of them; `with_syntax_library` brings what the ones a
    /// closure reached need.
    pub(super) fn collect_syntax_library(&mut self, program: &Program) {
        let Some(module) = self.syntax_module else {
            return;
        };
        for item in &program.modules()[module.0].syntax.items {
            if !self.is_syntax_library_item(module, item) {
                continue;
            }
            match super::traits::plain_item(item) {
                // Each binding of an extern block is a closure item of its own.
                Item::ExternBlock(block) => {
                    for binding in &block.bindings {
                        self.syntax_library_items.push(binding.syntax.id);
                        self.syntax_library_names.insert(binding.name.clone());
                    }
                }
                Item::Binding(binding) => {
                    if binding.name.starts_with("__") {
                        self.syntax_library_items.push(item.syntax().id);
                    }
                    self.closure.shared.insert(item.syntax().id);
                    self.syntax_library_names.insert(binding.name.clone());
                }
                Item::TraitImplementation(implementation) if !implementation.negative => {
                    self.syntax_library_items.push(item.syntax().id);
                }
                _ => {}
            }
        }
        self.closure
            .shared
            .extend(self.syntax_library_items.iter().copied());
    }

    /// Whether `item` of `module` is one of `std.syntax`'s items that only
    /// compile-time code runs: its bindings, its implementations and the
    /// intrinsics the macro runtime provides. Its types, traits and negative
    /// implementations the normal program keeps.
    pub(super) fn is_syntax_library_item(&self, module: ModuleId, item: &Item) -> bool {
        Some(module) == self.syntax_module
            && match super::traits::plain_item(item) {
                Item::Binding(_) => true,
                Item::TraitImplementation(implementation) => !implementation.negative,
                plain @ Item::ExternBlock(_) => self.is_compile_time_parse_item(module, plain),
                _ => false,
            }
    }

    /// Whether `item` exists only for compile-time parsing: a `Parse`
    /// implementation, or the block declaring the `std.syntax` intrinsics.
    pub(super) fn is_compile_time_parse_item(&self, module: ModuleId, item: &Item) -> bool {
        match item {
            Item::TraitImplementation(implementation) => {
                self.names_parse_trait(module, &implementation.trait_name)
                    // `Splice` and the syntax `Clone` impls only run while
                    // macros expand; normal code never owns syntax values.
                    || (Some(module) == self.syntax_module
                        && matches!(implementation.trait_name.name.as_str(), "Splice" | "Clone"))
                    || implementation.arguments.iter().any(type_contains_syntax)
                    || self.is_syntax_trait(module, &implementation.trait_name)
            }
            Item::ExternBlock(block) => {
                // A block whose bindings the host implements is compile-time
                // only. A block of compiler intrinsics stays declared in the
                // normal program too, so resolution can register it.
                Some(module) == self.syntax_module
                    && block.abi == "\"staple-intrinsic\""
                    && block
                        .bindings
                        .iter()
                        .any(|binding| is_macro_runtime_intrinsic(&binding.name))
            }
            Item::Modified(modified) => self.is_compile_time_parse_item(module, &modified.item),
            _ => false,
        }
    }

    /// Whether `named` names a trait one of whose members has syntax in its
    /// signature, as `Lift`'s `T -> Expr` does. Its implementations are
    /// compile-time code: they may quote, and normal code never calls them.
    pub(super) fn is_syntax_trait(
        &self,
        module: ModuleId,
        named: &staple_syntax::NamedType,
    ) -> bool {
        self.trait_key(module, named)
            .and_then(|key| self.trait_registry.declarations.get(&key))
            .is_some_and(|declaration| {
                // The trait's parameters, its associated types among them,
                // may share a syntax type's name, as `Iterator`'s `Item` does.
                let declared = declaration
                    .type_parameters
                    .iter()
                    .flat_map(|parameter| parameter.names())
                    .chain(
                        declaration
                            .associated_types
                            .iter()
                            .map(|associated| associated.name.as_str()),
                    )
                    .collect();
                declaration.members.iter().any(|member| {
                    super::type_contains_unshadowed_syntax(&member.annotation, &declared)
                })
            })
    }

    pub(super) fn is_parse_trait(&self, helper: &HelperDefinition) -> bool {
        Some(helper.module) == self.syntax_module
            && helper.binding.kind == BindingKind::Extern
            && helper.binding.name == "Parse"
    }

    /// Finds a helper by name from `module`, the way a bare name is resolved.
    pub(super) fn lookup_helper(&self, module: ModuleId, name: &str) -> Option<HelperDefinition> {
        let mut cursor = module;
        loop {
            if let Some(helper) = self.scopes[cursor.0].helpers.get(name) {
                return Some(helper.clone());
            }
            if !self.companion_modules[cursor.0] {
                return None;
            }
            cursor = self.parent_modules[cursor.0]?;
        }
    }

    /// The compiler-implemented function a helper definition stands for.
    pub(super) fn helper_intrinsic(&self, helper: &HelperDefinition) -> Option<SyntaxIntrinsic> {
        if Some(helper.module) == self.syntax_module && helper.binding.kind == BindingKind::Extern {
            SyntaxIntrinsic::from_name(&helper.binding.name)
        } else if helper.binding.kind == BindingKind::Extern
            && self
                .float_companion_modules
                .iter()
                .any(|module| *module == Some(helper.module))
        {
            SyntaxIntrinsic::from_float_name(&helper.binding.name)
        } else if helper.binding.kind == BindingKind::Extern
            && self
                .integer_companion_modules
                .iter()
                .any(|module| *module == Some(helper.module))
        {
            SyntaxIntrinsic::from_integer_name(&helper.binding.name)
        } else {
            None
        }
    }
}

impl MacroExpander {}

impl MacroExpander {}

// Compile-time floats fold on the host, whose hardware decides the sign and
// payload of a NaN that arithmetic produces (x86-64 sets the sign bit, ARM64
// does not), and Rust leaves NaN casts unspecified. Folding fixes both, so a
// constant has the same bits whichever machine compiles it.

impl MacroExpander {}
