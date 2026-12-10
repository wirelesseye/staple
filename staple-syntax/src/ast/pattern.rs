use super::{ProductType, SpliceExpression, Syntax, Type, TypeElement};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
    Binding(Box<BindingPattern>),
    At(AtPattern),
    Wildcard(Box<WildcardPattern>),
    StringLiteral(StringLiteralPattern),
    CharLiteral(CharLiteralPattern),
    Product(Box<ProductPattern>),
    Nominal(Box<NominalPattern>),
    Splice(SpliceExpression),
}

impl Pattern {
    /// The type written on a binding or a wildcard, and the pattern's syntax.
    pub fn binding_type(&self) -> Option<(&Syntax, &Type)> {
        match self {
            Self::Binding(pattern) => Some((&pattern.syntax, &pattern.ty)),
            Self::Wildcard(pattern) => Some((&pattern.syntax, &pattern.ty)),
            _ => None,
        }
    }

    pub fn syntax(&self) -> &Syntax {
        match self {
            Self::Binding(pattern) => &pattern.syntax,
            Self::At(pattern) => &pattern.syntax,
            Self::Wildcard(pattern) => &pattern.syntax,
            Self::StringLiteral(pattern) => &pattern.syntax,
            Self::CharLiteral(pattern) => &pattern.syntax,
            Self::Product(pattern) => &pattern.syntax,
            Self::Nominal(pattern) => &pattern.syntax,
            Self::Splice(pattern) => &pattern.syntax,
        }
    }

    pub fn ty(&self) -> Type {
        match self {
            Self::Binding(pattern) => pattern.ty.clone(),
            Self::At(pattern) => {
                if matches!(pattern.binding.ty, Type::Inferred(_)) {
                    pattern.pattern.ty()
                } else {
                    pattern.binding.ty.clone()
                }
            }
            Self::Wildcard(pattern) => pattern.ty.clone(),
            Self::StringLiteral(pattern) => Type::StringLiteral(super::StringLiteralType {
                syntax: pattern.syntax.clone(),
                literal: pattern.literal.clone(),
            }),
            // Characters have no singleton literal type; the matched value's
            // type comes from context.
            Self::CharLiteral(pattern) => Type::Inferred(super::InferredType {
                syntax: pattern.syntax.clone(),
            }),
            Self::Product(pattern) if pattern.annotation.is_some() => {
                pattern.annotation.clone().expect("checked annotation")
            }
            // The rest's length is known only from the matched value.
            Self::Product(pattern) if pattern.rest => Type::Inferred(super::InferredType {
                syntax: pattern.syntax.clone(),
            }),
            Self::Product(pattern) => {
                let elements = pattern.elements.iter().map(Self::type_element).collect();
                Type::Product(ProductType {
                    slotted: pattern.slotted,
                    syntax: pattern.syntax.clone(),
                    elements,
                    variadic: false,
                })
            }
            Self::Nominal(pattern) => pattern.annotation.clone().unwrap_or_else(|| {
                Type::Named(super::NamedType {
                    syntax: pattern.syntax.clone(),
                    namespace: pattern.namespace.clone(),
                    name: pattern.name.clone(),
                })
            }),
            Self::Splice(pattern) => Type::Inferred(super::InferredType {
                syntax: pattern.syntax.clone(),
            }),
        }
    }

    fn type_element(&self) -> TypeElement {
        TypeElement {
            syntax: self.syntax().clone(),
            name: match self {
                Self::Binding(pattern) => Some(pattern.name.clone()),
                Self::At(pattern) => Some(pattern.binding.name.clone()),
                Self::Wildcard(_) => None,
                Self::StringLiteral(_) => None,
                Self::CharLiteral(_) => None,
                Self::Product(_) => None,
                Self::Nominal(_) => None,
                Self::Splice(_) => None,
            },
            label: false,
            ty: self.ty(),
            default: None,
            spread: false,
            mutable: false,
            moved: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtPattern {
    pub syntax: Syntax,
    pub binding: Box<BindingPattern>,
    pub pattern: Box<Pattern>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringLiteralPattern {
    pub syntax: Syntax,
    /// The literal exactly as written, including its quotes.
    pub literal: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharLiteralPattern {
    pub syntax: Syntax,
    /// The literal exactly as written, including its quotes.
    pub literal: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WildcardPattern {
    pub syntax: Syntax,
    pub ty: Type,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingPattern {
    pub syntax: Syntax,
    pub mutable: bool,
    pub moved: bool,
    pub name: String,
    /// The spelling before macro hygiene, used to resolve singleton patterns
    /// in the macro definition context.
    pub resolution_name: Option<String>,
    pub ty: Type,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductPattern {
    /// Whether top-level elements are slots separated by `;`.
    pub slotted: bool,
    pub syntax: Syntax,
    pub elements: Vec<Pattern>,
    /// Whether the last element is a rest element `...rest`, which binds the
    /// positions the elements before it leave as one product.
    pub rest: bool,
    /// Whether the whole product was marked `mut`/`move` as a single unit
    /// (e.g. `mut (a, b) => ...`), rather than destructured with markers on
    /// individual elements. Only meaningful at a function's top-level
    /// parameter position; mutually exclusive with per-element markers.
    pub mutable: bool,
    pub moved: bool,
    /// The annotation of a parenthesized nominal pattern, as in
    /// `(Box value): Box I32`. Desugaring moves it onto the nominal pattern.
    pub annotation: Option<Type>,
}

impl ProductPattern {
    /// The elements before the rest element, and the rest element if there
    /// is one. Sites that count elements or pair them with a product's
    /// positions use this, so a rest element is never taken for a position.
    pub fn split_rest(&self) -> (&[Pattern], Option<&Pattern>) {
        split_rest(&self.elements, self.rest)
    }
}

/// Splits product-pattern elements whose last element is a rest element
/// when `rest` is set.
pub fn split_rest<T>(elements: &[T], rest: bool) -> (&[T], Option<&T>) {
    match elements.split_last() {
        Some((last, prefix)) if rest => (prefix, Some(last)),
        _ => (elements, None),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NominalPattern {
    pub syntax: Syntax,
    pub namespace: Option<String>,
    pub name: String,
    /// Whether the whole nominal destructure was marked `move` as a single
    /// unit (e.g. `move Box (value) => ...`). Only meaningful at a function's
    /// top-level parameter position.
    pub moved: bool,
    pub argument: Box<Pattern>,
    /// The whole pattern's type, written `(Box value): Box I32`. Without it the
    /// pattern only names its constructor.
    pub annotation: Option<Type>,
}
