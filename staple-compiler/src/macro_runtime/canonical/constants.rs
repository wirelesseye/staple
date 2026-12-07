//! Folded constants written as their values, so two engines that spell the
//! same value differently give the same dump.
//!
//! The evaluator writes `49` or `__f32_from_bits 1075838976` where a lifted
//! value is `49i32 :: I32` or `2.5f32`. Each `const` whose folded initializer
//! is made of literals, constructors and products is replaced by one name
//! that says its value: every integer with its type, every float as its type
//! and bits. An untyped integer is an `I32` and an untyped float an `F64`, as
//! a `const` computes them. Anything else is left as it is.

use staple_syntax::number_literal::{NumberSuffix, decode_float, decode_integer};
use staple_syntax::{
    Accessor, BinaryOperator, BindingKind, Expression, Item, NameExpression, UnaryOperator,
};

/// Replaces the initializer of every `const` in `items`, in their
/// submodules and in function bodies, with its value where it has one.
pub(super) fn canonical_constants(items: &mut [Item]) {
    for item in items {
        canonical_item(item);
    }
}

fn canonical_item(item: &mut Item) {
    match item {
        Item::Binding(binding) => {
            let Some(value) = binding.value.as_mut() else {
                return;
            };
            if binding.kind == BindingKind::Const {
                let hint = binding
                    .annotation
                    .as_ref()
                    .and_then(|ty| numeric_hint(&format!("{ty:?}")));
                if let Some(folded) = constant_value(value, hint) {
                    *value = Expression::Name(NameExpression {
                        syntax: value.syntax().clone(),
                        name: format!("const value {}", folded.render()),
                    });
                    return;
                }
            }
            canonical_expression(value);
        }
        Item::Modified(modified) => canonical_item(&mut modified.item),
        Item::Submodule(submodule) => canonical_constants(&mut submodule.module.items),
        Item::Expression(expression) => canonical_expression(expression),
        _ => {}
    }
}

/// Looks for constants in the blocks of function bodies.
fn canonical_expression(expression: &mut Expression) {
    match expression {
        Expression::Function(function) => canonical_expression(&mut function.body),
        Expression::Block(block) => canonical_constants(&mut block.items),
        _ => {}
    }
}

/// The one numeric type named in `annotation`'s debug form, if it names
/// exactly one: `I32`, or `U8` in `Option<U8>`.
fn numeric_hint(annotation: &str) -> Option<&'static str> {
    let mut found = None;
    for suffix in NumberSuffix::ALL {
        let name = type_name(suffix);
        if annotation.contains(&format!("name: \"{name}\"")) {
            if found.is_some() {
                return None;
            }
            found = Some(name);
        }
    }
    found
}

fn type_name(suffix: NumberSuffix) -> &'static str {
    match suffix {
        NumberSuffix::I8 => "I8",
        NumberSuffix::I16 => "I16",
        NumberSuffix::I32 => "I32",
        NumberSuffix::I64 => "I64",
        NumberSuffix::ISize => "ISize",
        NumberSuffix::U8 => "U8",
        NumberSuffix::U16 => "U16",
        NumberSuffix::U32 => "U32",
        NumberSuffix::U64 => "U64",
        NumberSuffix::USize => "USize",
        NumberSuffix::F32 => "F32",
        NumberSuffix::F64 => "F64",
    }
}

fn is_float(name: &str) -> bool {
    matches!(name, "F32" | "F64")
}

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Integer { ty: &'static str, value: i128 },
    Float { ty: &'static str, bits: u64 },
    String(String),
    Char(char),
    Constructor(String, Vec<Value>),
    Product(Vec<(Option<String>, Value)>),
}

impl Value {
    fn render(&self) -> String {
        match self {
            Self::Integer { ty, value } => format!("{ty} {value}"),
            Self::Float { ty, bits } => {
                let shown = if *ty == "F32" {
                    f64::from(f32::from_bits(*bits as u32))
                } else {
                    f64::from_bits(*bits)
                };
                format!("{ty} {bits:#x} ({shown:?})")
            }
            Self::String(text) => format!("{text:?}"),
            Self::Char(value) => format!("{value:?}"),
            Self::Constructor(name, arguments) if arguments.is_empty() => name.clone(),
            Self::Constructor(name, arguments) => format!(
                "{name}({})",
                arguments.iter().map(Self::render).collect::<Vec<_>>().join(", ")
            ),
            Self::Product(elements) => format!(
                "({})",
                elements
                    .iter()
                    .map(|(name, value)| match name {
                        Some(name) => format!("{name}: {}", value.render()),
                        None => value.render(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// The value `expression` spells, with `hint` the numeric type an untyped
/// literal in it has.
fn constant_value(expression: &Expression, hint: Option<&'static str>) -> Option<Value> {
    match expression {
        Expression::TypeAscription(ascription) => {
            let hint = numeric_hint(&format!("{:?}", ascription.ty)).or(hint);
            constant_value(&ascription.value, hint)
        }
        Expression::Integer(integer) => {
            let decoded = decode_integer(&integer.literal).ok()?;
            let ty = decoded.suffix.map(type_name).or(hint).unwrap_or("I32");
            if is_float(ty) {
                return float_value(ty, &decoded.value.to_string());
            }
            Some(Value::Integer {
                ty,
                value: i128::try_from(decoded.value).ok()?,
            })
        }
        Expression::Float(float) => {
            let decoded = decode_float(&float.literal).ok()?;
            let ty = decoded
                .suffix
                .map(type_name)
                .or(hint.filter(|hint| is_float(hint)))
                .unwrap_or("F64");
            float_value(ty, &decoded.digits)
        }
        Expression::Unary(unary) if unary.operator == UnaryOperator::Negate => {
            match constant_value(&unary.operand, hint)? {
                Value::Integer { ty, value } => Some(Value::Integer { ty, value: -value }),
                Value::Float { ty, bits } => {
                    let sign = if ty == "F32" { 1 << 31 } else { 1 << 63 };
                    Some(Value::Float { ty, bits: bits ^ sign })
                }
                _ => None,
            }
        }
        Expression::Binary(binary) => {
            let left = constant_value(&binary.left, hint)?;
            let right = constant_value(&binary.right, hint)?;
            arithmetic(binary.operator, left, right)
        }
        Expression::String(string) => {
            staple_syntax::string_literal::decode(&string.literal).ok().map(Value::String)
        }
        Expression::Char(character) => staple_syntax::string_literal::decode_char(&character.literal)
            .ok()
            .map(Value::Char),
        Expression::Name(name) => Some(Value::Constructor(last_segment(&name.name), Vec::new())),
        Expression::Product(product) => {
            if let [element] = product.elements.as_slice()
                && element.name.is_none()
                && !element.spread
            {
                return constant_value(&element.value, hint);
            }
            let mut elements = Vec::with_capacity(product.elements.len());
            for element in &product.elements {
                if element.spread {
                    return None;
                }
                elements.push((element.name.clone(), constant_value(&element.value, hint)?));
            }
            Some(Value::Product(elements))
        }
        Expression::Call(call) => {
            let callee = callee_name(&call.callee)?;
            if let Some(ty) = from_bits(&callee) {
                let bits_type = if ty == "F32" { "U32" } else { "U64" };
                let Value::Integer { value, .. } = constant_value(&call.argument, Some(bits_type))?
                else {
                    return None;
                };
                return Some(Value::Float {
                    ty,
                    bits: u64::try_from(value).ok()?,
                });
            }
            let arguments = match constant_value(&call.argument, hint)? {
                Value::Product(elements) if elements.iter().all(|(name, _)| name.is_none()) => {
                    elements.into_iter().map(|(_, value)| value).collect()
                }
                value => vec![value],
            };
            Some(Value::Constructor(callee, arguments))
        }
        _ => None,
    }
}

fn float_value(ty: &'static str, digits: &str) -> Option<Value> {
    let bits = if ty == "F32" {
        u64::from(digits.parse::<f32>().ok()?.to_bits())
    } else {
        digits.parse::<f64>().ok()?.to_bits()
    };
    Some(Value::Float { ty, bits })
}

/// The float type whose bits a call of `callee` reads, for the evaluator's
/// `__f32_from_bits` and a lifted `F32.from_bits`.
fn from_bits(callee: &str) -> Option<&'static str> {
    match callee {
        "__f32_from_bits" | "F32.from_bits" => Some("F32"),
        "__f64_from_bits" | "F64.from_bits" => Some("F64"),
        _ => None,
    }
}

/// `callee` as a name: its last segment, or `Type.member` for an access.
fn callee_name(callee: &Expression) -> Option<String> {
    match callee {
        Expression::Name(name) => Some(last_segment(&name.name)),
        Expression::TypeApplication(application) => callee_name(&application.value),
        Expression::Access(access) => {
            let Accessor::Name(member) = &access.accessor else {
                return None;
            };
            Some(format!("{}.{member}", callee_name(&access.value)?))
        }
        _ => None,
    }
}

/// The last `.` segment of `name`, without a hygiene suffix.
fn last_segment(name: &str) -> String {
    let last = name.rsplit('.').next().unwrap_or(name);
    last.split("__macro_").next().unwrap_or(last).to_owned()
}

/// Folds an operation the evaluator or a `Lift` impl leaves in a value, as
/// `0 - 5` or `1.0f64 / 0.0f64`.
fn arithmetic(operator: BinaryOperator, left: Value, right: Value) -> Option<Value> {
    match (left, right) {
        (Value::Integer { ty, value: left }, Value::Integer { value: right, .. }) => {
            let value = match operator {
                BinaryOperator::Add => left.checked_add(right)?,
                BinaryOperator::Subtract => left.checked_sub(right)?,
                BinaryOperator::Multiply => left.checked_mul(right)?,
                _ => return None,
            };
            Some(Value::Integer { ty, value })
        }
        (Value::Float { ty, bits: left }, Value::Float { bits: right, .. }) => {
            let apply = |left: f64, right: f64| match operator {
                BinaryOperator::Add => Some(left + right),
                BinaryOperator::Subtract => Some(left - right),
                BinaryOperator::Multiply => Some(left * right),
                BinaryOperator::Divide => Some(left / right),
                _ => None,
            };
            let bits = if ty == "F32" {
                let left = f64::from(f32::from_bits(left as u32));
                let right = f64::from(f32::from_bits(right as u32));
                u64::from((apply(left, right)? as f32).to_bits())
            } else {
                apply(f64::from_bits(left), f64::from_bits(right))?.to_bits()
            };
            Some(Value::Float { ty, bits })
        }
        _ => None,
    }
}
