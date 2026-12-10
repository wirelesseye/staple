//! `const` initializers the compiler folds itself, with no library.
//!
//! An initializer made only of literals, `-` on a literal, a float's
//! `from_bits` of an integer literal, other constants, products of these, and
//! integer `+`, `-` and `*` over these is folded here, and its value written
//! back as `Lift` would write it, so it reads the same as if it had been built.
//! Integer arithmetic is checked at its type at each step, as compiled code
//! would. Anything this can't fold exactly, including whatever the type
//! checker should report, is left for the build.
use std::collections::HashSet;

use super::closure::{ItemId, Lookup};
use super::*;
use crate::IntegerType;

/// Set to `off` to send every `const` outside the standard library through
/// the build, which is how the tests check that both give the same values.
/// The standard library's own constants can't be built: their libraries would
/// need the companions that define them.
pub(crate) const FAST_PATH_VARIABLE: &str = "STAPLE_CONSTANT_FAST_PATH";

/// What folding an initializer here gave.
pub(super) enum FastFold {
    /// The value, as `Lift` writes it, ascribed the annotation.
    Folded(Expression),
    /// Not something folded here: the build computes it.
    Declined,
    /// An error, already reported.
    Failed,
    /// The initializer reaches its own `const`.
    Cycle,
}

/// Why a fold stopped.
enum Stop {
    Declined,
    Cycle,
    /// Integer arithmetic overflowed its type at this operator.
    Overflow(Span),
}

/// A folded value.
#[derive(Clone, Debug)]
enum Folded {
    /// An integer, untyped until its context gives it a type.
    Integer(i128, Option<IntegerType>),
    /// A float literal with no type yet: its digits.
    UntypedFloat(String),
    /// An `F32`'s or `F64`'s bits.
    Float(FloatType, u64),
    /// A string or character literal, written back as written.
    Literal(Expression),
    Product {
        slotted: bool,
        elements: Vec<(Option<String>, Folded)>,
    },
}

/// The type a position expects.
#[derive(Clone, Debug)]
enum Expected {
    /// No type, or one this doesn't need to know.
    Unknown,
    Integer(IntegerType),
    Float(FloatType),
    Product(Vec<Expected>),
    /// A type a number or product can't have here.
    Other,
}

fn integer_range(integer: IntegerType) -> Option<(i128, i128)> {
    let width = integer.fixed_width()?;
    Some(if integer.is_signed() {
        (-(1_i128 << (width - 1)), (1_i128 << (width - 1)) - 1)
    } else {
        (0, (1_i128 << width) - 1)
    })
}

impl MacroExpander {
    /// Whether the fast path is on for `module`: always in the standard
    /// library, and elsewhere unless the environment turns it off.
    pub(super) fn fast_path_enabled(&self, module: ModuleId) -> bool {
        self.in_standard_library(module)
            || std::env::var(FAST_PATH_VARIABLE).map_or(true, |value| value != "off")
    }

    /// Folds the top-level `const` `binding` of `module` here if its
    /// initializer is one this can fold.
    pub(super) fn fold_constant_here(&mut self, module: ModuleId, binding: &Binding) -> FastFold {
        if !self.fast_path_enabled(module) {
            return FastFold::Declined;
        }
        let Some(value) = &binding.value else {
            return FastFold::Declined;
        };
        if !constants::is_literal_initializer(value) {
            return FastFold::Declined;
        }
        let span = value.syntax().span.clone();
        let unit = self
            .closure
            .unit_of(binding.syntax.id)
            .unwrap_or(binding.syntax.id);
        let mut visiting = HashSet::from([unit]);
        let folded = match self.fold_binding(module, binding, &mut visiting) {
            Ok(folded) => folded,
            Err(Stop::Declined) => return FastFold::Declined,
            Err(Stop::Cycle) => return FastFold::Cycle,
            Err(Stop::Overflow(operator)) => {
                let location = self
                    .source_position_text(&operator)
                    .unwrap_or_else(|| "an unknown place".to_owned());
                self.report_constant_overflow(&binding.name, &span, &location);
                return FastFold::Failed;
            }
        };
        let Some(written) = self.write_folded(&folded, &span) else {
            return FastFold::Declined;
        };
        FastFold::Folded(self.ascribe_constant(binding, written))
    }

    /// The value of the `const` `binding` of `module`, its untyped numbers
    /// given their default types, as a `const` has one type.
    fn fold_binding(
        &mut self,
        module: ModuleId,
        binding: &Binding,
        visiting: &mut HashSet<ItemId>,
    ) -> Result<Folded, Stop> {
        let value = binding.value.as_ref().ok_or(Stop::Declined)?;
        let expected = match binding.annotation_body() {
            Some(annotation) => self.expected_type(module, annotation),
            None => Expected::Unknown,
        };
        let span = value.syntax().span.clone();
        let folded = self.fold_expression(module, value, &expected, &span, visiting)?;
        Self::default_types(folded)
    }

    /// The type `ty`, read in `module`, as far as folding needs it.
    fn expected_type(&self, module: ModuleId, ty: &Type) -> Expected {
        if let Some(integer) = self.named_integer_type(module, ty) {
            return Expected::Integer(integer);
        }
        if let Some(float) = self.named_float_type(module, ty) {
            return Expected::Float(float);
        }
        match ty {
            Type::Product(product) if !product.variadic => Expected::Product(
                product
                    .elements
                    .iter()
                    .map(|element| self.expected_type(module, &element.ty))
                    .collect(),
            ),
            _ => Expected::Other,
        }
    }

    /// Gives each untyped number its default type, `I32` or `F64`. A literal
    /// that doesn't fit is the type checker's to report.
    fn default_types(folded: Folded) -> Result<Folded, Stop> {
        Ok(match folded {
            Folded::Integer(value, None) => {
                let (min, max) = integer_range(IntegerType::I32).ok_or(Stop::Declined)?;
                if value < min || value > max {
                    return Err(Stop::Declined);
                }
                Folded::Integer(value, Some(IntegerType::I32))
            }
            Folded::UntypedFloat(digits) => Self::typed_float(&digits, FloatType::F64)?,
            Folded::Product { slotted, elements } => Folded::Product {
                slotted,
                elements: elements
                    .into_iter()
                    .map(|(name, element)| Ok((name, Self::default_types(element)?)))
                    .collect::<Result<_, Stop>>()?,
            },
            folded => folded,
        })
    }

    /// The float literal `digits` read at `float`. A literal that doesn't
    /// read as a finite value is the type checker's to report.
    fn typed_float(digits: &str, float: FloatType) -> Result<Folded, Stop> {
        let bits = match float {
            FloatType::F32 => digits
                .parse::<f32>()
                .ok()
                .filter(|value| value.is_finite())
                .map(|value| u64::from(value.to_bits())),
            FloatType::F64 => digits
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
                .map(f64::to_bits),
        };
        bits.map(|bits| Folded::Float(float, bits))
            .ok_or(Stop::Declined)
    }

    /// Folds `expression`, written in `module`, where `expected` is expected.
    fn fold_expression(
        &mut self,
        module: ModuleId,
        expression: &Expression,
        expected: &Expected,
        span: &Span,
        visiting: &mut HashSet<ItemId>,
    ) -> Result<Folded, Stop> {
        match expression {
            Expression::Integer(integer) => Self::fold_integer_literal(&integer.literal, expected),
            Expression::Float(float) => Self::fold_float_literal(&float.literal, expected),
            Expression::String(_) | Expression::Char(_) => match expected {
                Expected::Unknown | Expected::Other => Ok(Folded::Literal(expression.clone())),
                _ => Err(Stop::Declined),
            },
            // As in ordinary code, the operands of an operator don't take
            // their type from the context: they share one, from a suffix or a
            // typed operand, or else have the default type.
            Expression::Unary(unary)
                if unary.operator == staple_syntax::UnaryOperator::Negate
                    && matches!(unary.operand.as_ref(), Expression::Float(_)) =>
            {
                let Expression::Float(float) = unary.operand.as_ref() else {
                    unreachable!("the operand is a float literal");
                };
                let folded = match Self::fold_float_literal(&float.literal, &Expected::Unknown)? {
                    Folded::UntypedFloat(digits) => Self::typed_float(&digits, FloatType::F64)?,
                    folded => folded,
                };
                // Negation subtracts from zero, so `-0.0` is positive zero.
                let negated = match folded {
                    Folded::Float(FloatType::F32, bits) => Folded::Float(
                        FloatType::F32,
                        u64::from((0.0 - f32::from_bits(bits as u32)).to_bits()),
                    ),
                    Folded::Float(FloatType::F64, bits) => {
                        Folded::Float(FloatType::F64, (0.0 - f64::from_bits(bits)).to_bits())
                    }
                    _ => return Err(Stop::Declined),
                };
                self.check_expected(negated, expected)
            }
            Expression::Unary(_) | Expression::Binary(_) => {
                let integer = self
                    .arithmetic_type(module, expression, visiting)?
                    .unwrap_or(IntegerType::I32);
                let value = self.fold_operand(module, expression, integer, span, visiting)?;
                self.check_expected(Folded::Integer(value, Some(integer)), expected)
            }
            Expression::Product(product) => {
                let element_types = match expected {
                    Expected::Product(types) if types.len() == product.elements.len() => {
                        types.clone()
                    }
                    Expected::Unknown => vec![Expected::Unknown; product.elements.len()],
                    _ => return Err(Stop::Declined),
                };
                // `()` and one element are left to the build.
                if product.elements.len() < 2 {
                    return Err(Stop::Declined);
                }
                let elements = product
                    .elements
                    .iter()
                    .zip(&element_types)
                    .map(|(element, expected)| {
                        if element.spread || element.named_spread || element.designated {
                            return Err(Stop::Declined);
                        }
                        let value =
                            self.fold_expression(module, &element.value, expected, span, visiting)?;
                        Ok((element.name.clone(), value))
                    })
                    .collect::<Result<_, Stop>>()?;
                Ok(Folded::Product {
                    slotted: product.slotted,
                    elements,
                })
            }
            Expression::TypeAscription(ascription) => {
                let ascribed = self.expected_type(module, &ascription.ty);
                if matches!(ascribed, Expected::Other) {
                    return Err(Stop::Declined);
                }
                let folded =
                    self.fold_expression(module, &ascription.value, &ascribed, span, visiting)?;
                let folded = Self::default_types(folded)?;
                self.check_expected(folded, expected)
            }
            Expression::Call(call) => {
                let float = self
                    .float_called_from_bits(module, call)
                    .ok_or(Stop::Declined)?;
                let folded = self.fold_from_bits(float, &call.argument)?;
                self.check_expected(folded, expected)
            }
            Expression::Name(_) | Expression::Access(_) => {
                let folded = self.fold_reference(module, expression, visiting)?;
                self.check_expected(folded, expected)
            }
            _ => Err(Stop::Declined),
        }
    }

    /// An integer literal, typed by its suffix or else by `expected`. A
    /// literal that doesn't fit its type is the type checker's to report.
    fn fold_integer_literal(literal: &str, expected: &Expected) -> Result<Folded, Stop> {
        let decoded =
            staple_syntax::number_literal::decode_integer(literal).map_err(|_| Stop::Declined)?;
        let value = i128::try_from(decoded.value).map_err(|_| Stop::Declined)?;
        let suffix = match decoded.suffix {
            Some(suffix) => Some(IntegerType::from_number_suffix(suffix).ok_or(Stop::Declined)?),
            None => None,
        };
        let integer = match (suffix, expected) {
            (Some(suffix), Expected::Integer(expected)) if suffix != *expected => {
                return Err(Stop::Declined);
            }
            (Some(suffix), Expected::Unknown | Expected::Integer(_)) => Some(suffix),
            (None, Expected::Integer(expected)) => Some(*expected),
            (None, Expected::Unknown) => None,
            _ => return Err(Stop::Declined),
        };
        match integer {
            Some(integer) => {
                let (min, max) = integer_range(integer).ok_or(Stop::Declined)?;
                if value < min || value > max {
                    return Err(Stop::Declined);
                }
                Ok(Folded::Integer(value, Some(integer)))
            }
            None => Ok(Folded::Integer(value, None)),
        }
    }

    /// A float literal, typed by its suffix or else by `expected`.
    fn fold_float_literal(literal: &str, expected: &Expected) -> Result<Folded, Stop> {
        let decoded =
            staple_syntax::number_literal::decode_float(literal).map_err(|_| Stop::Declined)?;
        let suffix = match decoded.suffix {
            Some(suffix) => Some(FloatType::from_number_suffix(suffix).ok_or(Stop::Declined)?),
            None => None,
        };
        match (suffix, expected) {
            (Some(suffix), Expected::Float(expected)) if suffix != *expected => Err(Stop::Declined),
            (Some(float), Expected::Unknown | Expected::Float(_)) => {
                Self::typed_float(&decoded.digits, float)
            }
            (None, Expected::Float(float)) => Self::typed_float(&decoded.digits, *float),
            (None, Expected::Unknown) => {
                Self::typed_float(&decoded.digits, FloatType::F64)?;
                Ok(Folded::UntypedFloat(decoded.digits))
            }
            _ => Err(Stop::Declined),
        }
    }

    /// An operand of integer arithmetic, at the type `integer` the operands
    /// share. `+`, `-` and `*` are checked at that type at each step.
    fn fold_operand(
        &mut self,
        module: ModuleId,
        expression: &Expression,
        integer: IntegerType,
        span: &Span,
        visiting: &mut HashSet<ItemId>,
    ) -> Result<i128, Stop> {
        let typed = Expected::Integer(integer);
        match expression {
            Expression::Unary(unary) if unary.operator == staple_syntax::UnaryOperator::Negate => {
                // `-` applies to a literal, and a negated unsigned literal is
                // the type checker's.
                let Expression::Integer(literal) = unary.operand.as_ref() else {
                    return Err(Stop::Declined);
                };
                if !integer.is_signed() {
                    return Err(Stop::Declined);
                }
                let Folded::Integer(value, _) =
                    Self::fold_integer_literal(&literal.literal, &typed)?
                else {
                    return Err(Stop::Declined);
                };
                Ok(-value)
            }
            Expression::Binary(binary)
                if matches!(
                    binary.operator,
                    BinaryOperator::Add | BinaryOperator::Subtract | BinaryOperator::Multiply
                ) =>
            {
                let left = self.fold_operand(module, &binary.left, integer, span, visiting)?;
                let right = self.fold_operand(module, &binary.right, integer, span, visiting)?;
                let value = match binary.operator {
                    BinaryOperator::Add => left.checked_add(right),
                    BinaryOperator::Subtract => left.checked_sub(right),
                    _ => left.checked_mul(right),
                }
                .ok_or(Stop::Declined)?;
                // The width of `ISize` and `USize` is the target's.
                let (min, max) = integer_range(integer).ok_or(Stop::Declined)?;
                if value < min || value > max {
                    return Err(Stop::Overflow(binary.operator_syntax.span.clone()));
                }
                Ok(value)
            }
            Expression::Integer(_)
            | Expression::Name(_)
            | Expression::Access(_)
            | Expression::TypeAscription(_) => {
                match self.fold_expression(module, expression, &typed, span, visiting)? {
                    Folded::Integer(value, Some(found)) if found == integer => Ok(value),
                    _ => Err(Stop::Declined),
                }
            }
            _ => Err(Stop::Declined),
        }
    }

    /// The one integer type that the operands of the arithmetic `expression`
    /// name, by a suffix, an ascription or a constant's type, if any does.
    fn arithmetic_type(
        &mut self,
        module: ModuleId,
        expression: &Expression,
        visiting: &mut HashSet<ItemId>,
    ) -> Result<Option<IntegerType>, Stop> {
        let join = |left: Option<IntegerType>, right: Option<IntegerType>| match (left, right) {
            (Some(left), Some(right)) if left != right => Err(Stop::Declined),
            (left, right) => Ok(left.or(right)),
        };
        match expression {
            Expression::Integer(integer) => {
                let decoded = staple_syntax::number_literal::decode_integer(&integer.literal)
                    .map_err(|_| Stop::Declined)?;
                match decoded.suffix {
                    Some(suffix) => Ok(Some(
                        IntegerType::from_number_suffix(suffix).ok_or(Stop::Declined)?,
                    )),
                    None => Ok(None),
                }
            }
            Expression::Unary(unary) if unary.operator == staple_syntax::UnaryOperator::Negate => {
                self.arithmetic_type(module, &unary.operand, visiting)
            }
            Expression::Binary(binary)
                if matches!(
                    binary.operator,
                    BinaryOperator::Add | BinaryOperator::Subtract | BinaryOperator::Multiply
                ) =>
            {
                let left = self.arithmetic_type(module, &binary.left, visiting)?;
                let right = self.arithmetic_type(module, &binary.right, visiting)?;
                join(left, right)
            }
            Expression::TypeAscription(ascription) => {
                match self.expected_type(module, &ascription.ty) {
                    Expected::Integer(integer) => Ok(Some(integer)),
                    _ => Err(Stop::Declined),
                }
            }
            Expression::Name(_) | Expression::Access(_) => {
                match self.fold_reference(module, expression, visiting)? {
                    Folded::Integer(_, integer) => Ok(integer),
                    _ => Err(Stop::Declined),
                }
            }
            _ => Err(Stop::Declined),
        }
    }

    /// `folded`, where `expected` is expected: an untyped number takes the
    /// expected type, and a typed one has to be of it.
    fn check_expected(&mut self, folded: Folded, expected: &Expected) -> Result<Folded, Stop> {
        match (folded, expected) {
            (folded, Expected::Unknown) => Ok(folded),
            (Folded::Integer(value, None), Expected::Integer(integer)) => {
                let (min, max) = integer_range(*integer).ok_or(Stop::Declined)?;
                if value < min || value > max {
                    return Err(Stop::Declined);
                }
                Ok(Folded::Integer(value, Some(*integer)))
            }
            (folded @ Folded::Integer(_, Some(actual)), Expected::Integer(integer))
                if actual == *integer =>
            {
                Ok(folded)
            }
            (Folded::UntypedFloat(digits), Expected::Float(float)) => {
                Self::typed_float(&digits, *float)
            }
            (folded @ Folded::Float(actual, _), Expected::Float(float)) if actual == *float => {
                Ok(folded)
            }
            (folded @ Folded::Literal(_), Expected::Other) => Ok(folded),
            (Folded::Product { slotted, elements }, Expected::Product(types))
                if types.len() == elements.len() =>
            {
                Ok(Folded::Product {
                    slotted,
                    elements: elements
                        .into_iter()
                        .zip(types)
                        .map(|((name, element), expected)| {
                            Ok((name, self.check_expected(element, expected)?))
                        })
                        .collect::<Result<_, Stop>>()?,
                })
            }
            _ => Err(Stop::Declined),
        }
    }

    /// The float type whose `from_bits` `call` calls: the item `from_bits`
    /// or `F.from_bits` names is a float companion's own `from_bits`.
    fn float_called_from_bits(
        &self,
        module: ModuleId,
        call: &staple_syntax::CallExpression,
    ) -> Option<FloatType> {
        if call.spread {
            return None;
        }
        let (path, definition) = match call.callee.as_ref() {
            Expression::Name(name) if name.name == "from_bits" => {
                (vec![name.name.clone()], name.syntax.definition_module)
            }
            Expression::Access(access) if matches!(&access.accessor, staple_syntax::Accessor::Name(name) if name == "from_bits") =>
            {
                let Expression::Name(name) = access.value.as_ref() else {
                    return None;
                };
                (
                    vec![name.name.clone(), "from_bits".to_string()],
                    name.syntax.definition_module,
                )
            }
            _ => return None,
        };
        let lookup = Lookup {
            scopes: &self.scopes,
            parents: &self.parent_modules,
            companions: &self.companion_modules,
        };
        let found = self
            .closure
            .values_named(&lookup, definition.map_or(module, ModuleId), &path);
        FloatType::ALL.into_iter().find(|float| {
            self.float_namespaces[*float as usize].is_some_and(|namespace| {
                let own = self
                    .closure
                    .values_named(&lookup, namespace, &["from_bits".to_string()]);
                !own.is_empty() && own.iter().all(|item| found.contains(item))
            })
        })
    }

    /// `from_bits` of an integer literal at `float`.
    fn fold_from_bits(&mut self, float: FloatType, argument: &Expression) -> Result<Folded, Stop> {
        let argument = match argument {
            Expression::Product(product)
                if !product.slotted
                    && product.elements.len() == 1
                    && product.elements[0].name.is_none()
                    && !product.elements[0].spread
                    && !product.elements[0].named_spread =>
            {
                &product.elements[0].value
            }
            argument => argument,
        };
        let Expression::Integer(integer) = argument else {
            return Err(Stop::Declined);
        };
        let bits = match float {
            FloatType::F32 => IntegerType::U32,
            FloatType::F64 => IntegerType::U64,
        };
        let Folded::Integer(value, _) =
            Self::fold_integer_literal(&integer.literal, &Expected::Integer(bits))?
        else {
            return Err(Stop::Declined);
        };
        Ok(Folded::Float(float, value as u64))
    }

    /// The value of the `const` that the name or dotted name `expression`
    /// refers to from `module`.
    fn fold_reference(
        &mut self,
        module: ModuleId,
        expression: &Expression,
        visiting: &mut HashSet<ItemId>,
    ) -> Result<Folded, Stop> {
        fn path(expression: &Expression, segments: &mut Vec<String>) -> Option<Option<usize>> {
            match expression {
                Expression::Name(name) => {
                    segments.push(name.name.clone());
                    Some(name.syntax.definition_module)
                }
                Expression::Access(access) => {
                    let staple_syntax::Accessor::Name(name) = &access.accessor else {
                        return None;
                    };
                    let definition = path(&access.value, segments)?;
                    segments.push(name.clone());
                    Some(definition)
                }
                _ => None,
            }
        }
        let mut segments = Vec::new();
        let definition = path(expression, &mut segments).ok_or(Stop::Declined)?;
        let context = definition.map_or(module, ModuleId);
        let lookup = Lookup {
            scopes: &self.scopes,
            parents: &self.parent_modules,
            companions: &self.companion_modules,
        };
        let found = self.closure.values_named(&lookup, context, &segments);
        let last = segments.last().ok_or(Stop::Declined)?;
        // The `const` being folded has left its module's written items, so
        // it is recognized by its unit.
        if found.iter().any(|unit| visiting.contains(unit)) {
            return Err(Stop::Cycle);
        }
        let mut constants = Vec::new();
        for &id in &found {
            let Some(indexed) = self.closure.items.get(&id) else {
                continue;
            };
            let target = indexed.module;
            self.closure.for_each_in_group(id, |item| {
                if let Item::Binding(binding) = item
                    && binding.kind == BindingKind::Const
                    && binding.name == *last
                    && !constants
                        .iter()
                        .any(|(_, _, found): &(ModuleId, SyntaxId, Binding)| {
                            found.syntax.id == binding.syntax.id
                        })
                {
                    constants.push((target, id, *binding.clone()));
                }
            });
        }
        let [(target, unit, binding)] = constants.as_slice() else {
            return Err(Stop::Declined);
        };
        if self.constant_failures.contains(&binding.syntax.id) {
            return Err(Stop::Declined);
        }
        let (target, unit, binding) = (*target, *unit, binding.clone());
        visiting.insert(unit);
        let folded = self.fold_binding(target, &binding, visiting);
        visiting.remove(&unit);
        folded
    }

    /// `folded` written as `Lift` writes it, or `None` for a value `Lift`
    /// would write differently.
    fn write_folded(&mut self, folded: &Folded, span: &Span) -> Option<Expression> {
        match folded {
            Folded::Integer(value, Some(integer)) => {
                Some(self.write_integer(*value, *integer, span))
            }
            Folded::Float(float, bits) => self.write_float(*float, *bits, span),
            Folded::Literal(expression) => {
                let mut expression = expression.clone();
                let mut syntax = expression.syntax().clone();
                syntax.id = self.fresh_id();
                match &mut expression {
                    Expression::String(string) => string.syntax = syntax,
                    Expression::Char(character) => character.syntax = syntax,
                    _ => return None,
                }
                Some(expression)
            }
            Folded::Product { slotted, elements } => {
                let elements = elements
                    .iter()
                    .map(|(name, element)| {
                        Some(staple_syntax::ProductElement {
                            syntax: Syntax::synthetic(self.fresh_id(), span.clone()),
                            name: name.clone(),
                            designated: false,
                            value: self.write_folded(element, span)?,
                            spread: false,
                            named_spread: false,
                        })
                    })
                    .collect::<Option<Vec<_>>>()?;
                Some(Expression::Product(staple_syntax::ProductExpression {
                    slotted: *slotted,
                    syntax: Syntax::synthetic(self.fresh_id(), span.clone()),
                    elements,
                }))
            }
            Folded::Integer(_, None) | Folded::UntypedFloat(_) => None,
        }
    }

    fn integer_literal(&mut self, literal: String, span: &Span) -> Expression {
        Expression::Integer(staple_syntax::IntegerExpression {
            syntax: Syntax::synthetic(self.fresh_id(), span.clone()),
            literal,
        })
    }

    fn binary(
        &mut self,
        operator: BinaryOperator,
        left: Expression,
        right: Expression,
        span: &Span,
    ) -> Expression {
        Expression::Binary(Box::new(staple_syntax::BinaryExpression {
            syntax: Syntax::synthetic(self.fresh_id(), span.clone()),
            operator_syntax: Syntax::synthetic(self.fresh_id(), span.clone()),
            operator,
            left: Box::new(left),
            right: Box::new(right),
        }))
    }

    /// `n` with its suffix, or `0 - m - 1` with `m = -n - 1` for a negative
    /// `n`, the zero carrying the suffix.
    fn write_integer(&mut self, value: i128, integer: IntegerType, span: &Span) -> Expression {
        let suffix = integer.suffix();
        if value >= 0 {
            return self.integer_literal(format!("{value}{suffix}"), span);
        }
        let zero = self.integer_literal(format!("0{suffix}"), span);
        let magnitude = self.integer_literal((-(value + 1)).to_string(), span);
        let one = self.integer_literal("1".to_string(), span);
        let negated = self.binary(BinaryOperator::Subtract, zero, magnitude, span);
        self.binary(BinaryOperator::Subtract, negated, one, span)
    }

    /// A float: a NaN, an infinity or a negative zero as `F.from_bits (bits)`,
    /// and anything else as the literal its type's `ToString` writes, with the
    /// suffix.
    fn write_float(&mut self, float: FloatType, bits: u64, span: &Span) -> Option<Expression> {
        let suffix = float.intrinsic_name();
        let (value, text, by_bits) = match float {
            FloatType::F32 => {
                let value = f32::from_bits(bits as u32);
                (
                    f64::from(value),
                    format_g(f64::from(value), 9),
                    !value.is_finite() || bits == 0x8000_0000,
                )
            }
            FloatType::F64 => {
                let value = f64::from_bits(bits);
                (
                    value,
                    format_g(value, 17),
                    !value.is_finite() || bits == 0x8000_0000_0000_0000,
                )
            }
        };
        if by_bits {
            let namespace = self.float_namespaces[float as usize]?;
            let mut type_syntax = Syntax::synthetic(self.fresh_id(), span.clone());
            type_syntax.definition_module = Some(namespace.0);
            let callee = Expression::Access(staple_syntax::AccessExpression {
                syntax: Syntax::synthetic(self.fresh_id(), span.clone()),
                value: Box::new(Expression::Name(staple_syntax::NameExpression {
                    syntax: type_syntax,
                    name: float.name().to_string(),
                })),
                accessor: staple_syntax::Accessor::Name("from_bits".to_string()),
            });
            let bits_suffix = match float {
                FloatType::F32 => "u32",
                FloatType::F64 => "u64",
            };
            let argument = self.integer_literal(format!("{bits}{bits_suffix}"), span);
            return Some(Expression::Call(staple_syntax::CallExpression {
                spread: false,
                syntax: Syntax::synthetic(self.fresh_id(), span.clone()),
                callee: Box::new(callee),
                argument: Box::new(argument),
            }));
        }
        let float_literal = |expander: &mut Self, literal: String| {
            Expression::Float(staple_syntax::FloatExpression {
                syntax: Syntax::synthetic(expander.fresh_id(), span.clone()),
                literal,
            })
        };
        let negate = |expander: &mut Self, operand: Expression| {
            Expression::Unary(Box::new(staple_syntax::UnaryExpression {
                syntax: Syntax::synthetic(expander.fresh_id(), span.clone()),
                operator_syntax: Syntax::synthetic(expander.fresh_id(), span.clone()),
                operator: staple_syntax::UnaryOperator::Negate,
                operand: Box::new(operand),
            }))
        };
        let magnitude = text.strip_prefix('-').unwrap_or(&text);
        let literal = if magnitude.contains('.') || magnitude.contains('e') {
            format!("{magnitude}{suffix}")
        } else {
            format!("{magnitude}.0{suffix}")
        };
        let literal = float_literal(self, literal);
        Some(if value < 0.0 {
            negate(self, literal)
        } else {
            literal
        })
    }
}

/// `value` as C's `printf("%.{precision}g", value)` writes it, as a float's
/// `ToString` does.
fn format_g(value: f64, precision: usize) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0".into()
        } else {
            "0".into()
        };
    }
    let scientific = format!("{value:.*e}", precision - 1);
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("`{:e}` writes an exponent");
    let exponent: i32 = exponent.parse().expect("`{:e}` writes a decimal exponent");
    let trim = |digits: &str| -> String {
        if digits.contains('.') {
            digits
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_string()
        } else {
            digits.to_string()
        }
    };
    if exponent < -4 || exponent >= precision as i32 {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), exponent.unsigned_abs())
    } else {
        let decimals = (precision as i32 - 1 - exponent).max(0) as usize;
        trim(&format!("{value:.decimals$}"))
    }
}

#[cfg(test)]
mod tests {
    use super::format_g;

    #[test]
    fn floats_are_written_as_printf_writes_them() {
        assert_eq!(format_g(0.5, 17), "0.5");
        assert_eq!(format_g(1.0, 17), "1");
        assert_eq!(format_g(0.1, 17), "0.10000000000000001");
        assert_eq!(format_g(-2.5, 9), "-2.5");
        assert_eq!(format_g(f64::from(f32::MAX), 9), "3.40282347e+38");
        assert_eq!(format_g(f64::from(f32::EPSILON), 9), "1.1920929e-07");
        assert_eq!(format_g(f64::MAX, 17), "1.7976931348623157e+308");
        assert_eq!(format_g(1e16, 17), "10000000000000000");
        assert_eq!(format_g(1e17, 17), "1e+17");
        assert_eq!(format_g(0.0001, 17), "0.0001");
        assert_eq!(format_g(0.00001, 17), "1.0000000000000001e-05");
    }
}
