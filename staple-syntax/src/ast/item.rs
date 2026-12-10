use super::{
    DefaultTypeBound, EffectSet, EqualityBound, Expression, NamedType, SizedRelaxation,
    SubtypeBound, Syntax, TraitBound, Type, TypeParameterPattern,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
    pub syntax: Syntax,
    /// Syntax for this module's optional bare `mod` declaration.
    pub declaration_syntax: Option<Syntax>,
    pub docs: Vec<String>,
    pub visibility: Visibility,
    pub modifiers: Vec<ModifierInvocation>,
    pub items: Vec<Item>,
}

impl Module {
    pub fn text(&self) -> String {
        self.syntax.text()
    }
}

impl Item {
    /// The syntax node covering this item, whichever variant it is.
    pub fn syntax(&self) -> &Syntax {
        match self {
            Item::Modified(value) => &value.syntax,
            Item::VisibilityMacroInvocation(value) => &value.syntax,
            Item::VisibilitySplice(value) => &value.syntax,
            Item::ItemSplice(value) => &value.syntax,
            Item::UseDeclaration(value) => &value.syntax,
            Item::Submodule(value) => &value.syntax,
            Item::ExternBlock(value) => &value.syntax,
            Item::TypeDeclaration(value) => &value.syntax,
            Item::MacroDeclaration(value) => &value.syntax,
            Item::TraitDeclaration(value) => &value.syntax,
            Item::TraitImplementation(value) => &value.syntax,
            Item::Binding(value) => &value.syntax,
            Item::PatternBinding(value) => &value.syntax,
            Item::Assignment(value) => &value.syntax,
            Item::Return(value) => &value.syntax,
            Item::Break(value) => &value.syntax,
            Item::Continue(value) => &value.syntax,
            Item::Expression(value) => value.syntax(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum Item {
    Modified(ModifiedItem),
    VisibilityMacroInvocation(Box<VisibilityMacroInvocation>),
    VisibilitySplice(VisibilitySplice),
    ItemSplice(ItemSplice),
    UseDeclaration(UseDeclaration),
    Submodule(Box<Submodule>),
    ExternBlock(ExternBlock),
    TypeDeclaration(Box<TypeDeclaration>),
    MacroDeclaration(Box<MacroDeclaration>),
    TraitDeclaration(Box<TraitDeclaration>),
    TraitImplementation(Box<TraitImplementation>),
    Binding(Box<Binding>),
    PatternBinding(Box<PatternBinding>),
    Assignment(Box<Assignment>),
    Return(Box<ReturnItem>),
    Break(Box<BreakItem>),
    Continue(ContinueItem),
    Expression(Expression),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemSplice {
    pub syntax: Syntax,
    pub name: String,
}

/// A function-style macro invocation with compiler-owned call metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibilityMacroInvocation {
    pub syntax: Syntax,
    /// Prefix modifiers supplied to the macro call, in source order.
    pub modifiers: Vec<ModifierInvocation>,
    pub visibility: VisibilitySyntax,
    pub expression: Expression,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibilitySplice {
    pub syntax: Syntax,
    pub name: String,
    pub item: Box<Item>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibilityKind {
    Private,
    Package,
    Public,
}

impl VisibilityKind {
    /// The item visibility this syntax kind stands for.
    pub fn visibility(self) -> Visibility {
        match self {
            Self::Private => Visibility::Private,
            Self::Package => Visibility::Package,
            Self::Public => Visibility::Public,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibilitySyntax {
    pub syntax: Syntax,
    pub kind: VisibilityKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModifiedItem {
    pub syntax: Syntax,
    pub modifiers: Vec<ModifierInvocation>,
    pub item: Box<Item>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModifierInvocation {
    pub syntax: Syntax,
    pub namespace: Option<String>,
    pub name: String,
    pub argument: Option<ModifierArgument>,
    /// Decoded documentation text for a synthetic `///` invocation.
    pub doc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModifierArgument {
    /// Includes the argument-delimiting parentheses.
    pub syntax: Syntax,
    /// Present when the contents are also a valid expression.
    pub expression: Option<Expression>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submodule {
    pub syntax: Syntax,
    pub docs: Vec<String>,
    pub visibility: Visibility,
    pub name: String,
    pub module: Module,
    /// True for a type-keyed `companion` namespace rather than an ordinary
    /// inline `mod` declaration.
    pub companion: bool,
    /// A companion's `<...>` clause, including when it is empty.
    pub generics_syntax: Option<Syntax>,
    pub type_parameters: Vec<TypeParameterPattern>,
    pub trait_bounds: Vec<TraitBound>,
    pub subtype_bounds: Vec<SubtypeBound>,
    pub equality_bounds: Vec<EqualityBound>,
    pub sized_relaxations: Vec<SizedRelaxation>,
    pub companion_target: Option<Type>,
}

impl Submodule {
    /// The parameter a blanket companion such as
    /// `companion<T where Bound T> T { ... }` targets: a companion whose
    /// target is one of its own type parameters rather than a named type.
    pub fn blanket_parameter(&self) -> Option<&str> {
        if !self.companion {
            return None;
        }
        let Some(Type::Named(target)) = &self.companion_target else {
            return None;
        };
        if target.namespace.is_some() {
            return None;
        }
        self.type_parameters
            .iter()
            .find_map(|parameter| match parameter {
                TypeParameterPattern::Binding(binding) if binding.name == target.name => {
                    Some(binding.name.as_str())
                }
                _ => None,
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    Private,
    Package,
    Public,
}

impl Visibility {
    pub fn meets(self, required: Self) -> bool {
        let rank = |visibility| match visibility {
            Self::Private => 0,
            Self::Package => 1,
            Self::Public => 2,
        };
        rank(self) >= rank(required)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseDeclaration {
    pub syntax: Syntax,
    pub visibility: Visibility,
    pub path: Vec<String>,
    pub kind: UseKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UseKind {
    /// A bare dotted path whose final component can be either a module name or
    /// an item imported from its parent module. Program loading records both
    /// candidates; name resolution selects the only valid interpretation.
    Dotted,
    Namespace,
    Glob,
    Selected(Vec<SelectedImport>),
    Renamed {
        item: String,
        alias: String,
    },
}

/// A single entry in a selected import list (`use a.b.(item, other as alias)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedImport {
    /// The item's name as exported by the imported module.
    pub name: String,
    /// The name it is bound to locally, when that differs from `name`.
    pub alias: Option<String>,
}

impl SelectedImport {
    /// Creates an entry that keeps the imported item's own name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            alias: None,
        }
    }

    /// The name the item is bound to in the importing module.
    pub fn alias(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub syntax: Syntax,
    pub target: Expression,
    pub value: Expression,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReturnItem {
    pub syntax: Syntax,
    pub value: Expression,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakItem {
    pub syntax: Syntax,
    pub value: Option<Expression>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinueItem {
    pub syntax: Syntax,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternBlock {
    pub syntax: Syntax,
    pub visibility: Visibility,
    /// The ABI string exactly as written, including its quotes.
    pub abi: String,
    pub bindings: Vec<Binding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeDeclarationKind {
    Alias,
    Wrapper,
    /// A wrapper whose representation converts implicitly into the type
    /// wherever the type is expected: `type A from B`.
    From,
    Singleton,
    Opaque,
}

impl TypeDeclarationKind {
    /// Whether the declaration is a nominal wrapper with a represented
    /// constructor, written with either `wrap` or `from`.
    pub fn is_wrapper(self) -> bool {
        matches!(self, Self::Wrapper | Self::From)
    }
}

/// The kind of a type declaration body written after `=`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeBodyKind {
    Alias,
    Wrapper,
    From,
    Opaque,
}

/// The body of a type declaration written after `=`: `alias T`, `wrap T`,
/// `from T`, either optionally prefixed by `pub` or `pub(package)`, or
/// `opaque`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeBody {
    /// The whole body, including any representation-visibility prefix.
    pub syntax: Syntax,
    /// The contextual `alias`, `wrap`, `from`, or `opaque` marker.
    pub marker_syntax: Syntax,
    pub kind: TypeBodyKind,
    /// Representation visibility for `wrap` and `from` bodies, including the `pub` or
    /// `pub(package)` prefix syntax when one is written.
    pub representation: VisibilitySyntax,
    /// The underlying type for `alias`, `wrap`, and `from` bodies.
    pub underlying: Option<Type>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeDeclaration {
    pub syntax: Syntax,
    pub name_syntax: Syntax,
    pub docs: Vec<String>,
    pub recursive_constructor: bool,
    /// Whether the type is a boxed syntax node with a hidden origin.
    pub syntax_node: bool,
    /// Whether the stdlib intrinsic supplies a statically sized opaque representation.
    pub sized_opaque: bool,
    pub visibility: Visibility,
    /// The declaration body after `=`; absent for singleton declarations.
    pub body: Option<TypeBody>,
    pub name: String,
    pub type_parameters: Vec<TypeParameterPattern>,
    pub trait_bounds: Vec<TraitBound>,
    pub subtype_bounds: Vec<SubtypeBound>,
    pub equality_bounds: Vec<EqualityBound>,
    pub sized_relaxations: Vec<SizedRelaxation>,
    pub default_bounds: Vec<DefaultTypeBound>,
    /// The `with {…}` clause naming resources this type's resource
    /// requirement implies. `Some` even for an empty clause, so rendering
    /// can preserve that it was written.
    pub resource_dependencies: Option<EffectSet>,
}

impl TypeDeclaration {
    /// The declaration's overall kind, including bodyless singletons.
    pub fn kind(&self) -> TypeDeclarationKind {
        match &self.body {
            None => TypeDeclarationKind::Singleton,
            Some(body) => match body.kind {
                TypeBodyKind::Alias => TypeDeclarationKind::Alias,
                TypeBodyKind::Wrapper => TypeDeclarationKind::Wrapper,
                TypeBodyKind::From => TypeDeclarationKind::From,
                TypeBodyKind::Opaque => TypeDeclarationKind::Opaque,
            },
        }
    }

    /// The representation visibility, or `Private` for bodies that cannot
    /// expose a representation.
    pub fn representation_visibility(&self) -> Visibility {
        self.body.as_ref().map_or(Visibility::Private, |body| {
            body.representation.kind.visibility()
        })
    }

    /// The underlying type of an alias or constructor body.
    pub fn underlying(&self) -> Option<&Type> {
        self.body.as_ref().and_then(|body| body.underlying.as_ref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternBinding {
    pub syntax: Syntax,
    pub kind: PatternBindingKind,
    pub pattern: super::Pattern,
    pub value: Expression,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternBindingKind {
    Irrefutable,
    /// `let ?Pattern = value`: returns every other alternative.
    Propagating,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroDeclaration {
    pub syntax: Syntax,
    pub docs: Vec<String>,
    pub visibility: Visibility,
    pub name: String,
    pub modifier: bool,
    pub modifier_vocabulary: Option<Vec<ModifierVocabularyEntry>>,
    pub type_parameters: Vec<TypeParameterPattern>,
    pub trait_bounds: Vec<TraitBound>,
    pub subtype_bounds: Vec<SubtypeBound>,
    pub equality_bounds: Vec<EqualityBound>,
    pub sized_relaxations: Vec<SizedRelaxation>,
    pub annotation: Option<Type>,
    pub value: Option<Expression>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraitDeclaration {
    pub syntax: Syntax,
    pub docs: Vec<String>,
    pub visibility: Visibility,
    pub name: String,
    /// The parameters written in the trait header. Desugaring appends one
    /// hidden trailing parameter per associated type, in declaration order.
    pub type_parameters: Vec<TypeParameterPattern>,
    pub associated_types: Vec<AssociatedTypeDeclaration>,
    pub prerequisites: Vec<TraitBound>,
    pub subtype_bounds: Vec<SubtypeBound>,
    pub equality_bounds: Vec<EqualityBound>,
    pub sized_relaxations: Vec<SizedRelaxation>,
    pub default_bounds: Vec<DefaultTypeBound>,
    pub members: Vec<TraitMember>,
}

impl TraitDeclaration {
    /// The parameters written in the trait header, without any hidden
    /// parameters desugaring appended for associated types. A hidden
    /// parameter shares its associated type's syntax.
    pub fn explicit_type_parameters(&self) -> &[TypeParameterPattern] {
        let hidden = self
            .type_parameters
            .iter()
            .rev()
            .zip(self.associated_types.iter().rev())
            .take_while(|(parameter, associated)| {
                matches!(parameter, TypeParameterPattern::Binding(binding)
                    if binding.syntax.id == associated.syntax.id)
            })
            .count();
        &self.type_parameters[..self.type_parameters.len() - hidden]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssociatedTypeDeclaration {
    pub syntax: Syntax,
    /// See [`TraitMember::modifiers`].
    pub modifiers: Vec<ModifierInvocation>,
    pub docs: Vec<String>,
    pub name: String,
    /// The associated type's own `where` clause. Desugaring appends the
    /// associated type to the trait's parameters as a hidden trailing
    /// parameter and moves these constraints onto the trait.
    pub trait_bounds: Vec<TraitBound>,
    pub subtype_bounds: Vec<SubtypeBound>,
    pub equality_bounds: Vec<EqualityBound>,
    pub sized_relaxations: Vec<SizedRelaxation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssociatedTypeBinding {
    pub syntax: Syntax,
    /// See [`TraitMember::modifiers`].
    pub modifiers: Vec<ModifierInvocation>,
    pub docs: Vec<String>,
    pub name: String,
    pub value: Type,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraitMember {
    pub syntax: Syntax,
    /// The `@modifier` invocations written on the member. Macro expansion
    /// interprets them, adding `@doc` text to `docs` and setting `track_caller`.
    pub modifiers: Vec<ModifierInvocation>,
    pub docs: Vec<String>,
    pub name: String,
    pub annotation: Type,
    pub default: Option<Expression>,
    /// Set by `@track_caller`: the member's default and every
    /// implementation of it report their caller's location.
    pub track_caller: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraitImplementation {
    pub syntax: Syntax,
    pub type_parameters: Vec<TypeParameterPattern>,
    pub trait_bounds: Vec<TraitBound>,
    pub subtype_bounds: Vec<SubtypeBound>,
    pub equality_bounds: Vec<EqualityBound>,
    pub sized_relaxations: Vec<SizedRelaxation>,
    /// Whether this is a negative implementation (`impl !Trait T {}`),
    /// declaring that `T` explicitly does not implement `Trait`.
    pub negative: bool,
    pub trait_name: NamedType,
    pub arguments: Vec<Type>,
    pub associated_types: Vec<AssociatedTypeBinding>,
    pub members: Vec<ImplementationMember>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplementationMember {
    pub syntax: Syntax,
    /// See [`TraitMember::modifiers`].
    pub modifiers: Vec<ModifierInvocation>,
    pub docs: Vec<String>,
    pub name: String,
    pub value: Expression,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingKind {
    Let,
    Def,
    Const,
    /// A member of an `extern` block, written as a bare `name: Type` with no
    /// keyword in source.
    Extern,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub syntax: Syntax,
    pub docs: Vec<String>,
    /// The `@modifier` invocations written on an `extern` block member (see
    /// [`TraitMember::modifiers`]); other bindings carry theirs in an
    /// enclosing `ModifiedItem`.
    pub member_modifiers: Vec<ModifierInvocation>,
    pub visibility: Visibility,
    pub kind: BindingKind,
    pub mutable: bool,
    pub signal: bool,
    pub name: String,
    pub annotation: Option<Type>,
    /// Fresh per-member companion header for capability analysis.
    pub companion_target: Option<Type>,
    /// Fresh enclosing companion parameters for this member.
    pub companion_generics: Option<super::GenericParameters>,
    /// Set by `@track_caller`: the function reports its caller's location.
    pub track_caller: bool,
    pub value: Option<Expression>,
}

impl Binding {
    /// The canonical parameters introduced by the function value.
    pub fn generics(&self) -> Option<&super::GenericParameters> {
        if let Some(Expression::Function(function)) = &self.value
            && let Some(generics) = &function.generics
        {
            return Some(generics);
        }
        if matches!(self.kind, BindingKind::Def | BindingKind::Extern) {
            self.annotation_generics()
        } else {
            None
        }
    }
    /// Parameters scoped only to the binding annotation.
    pub fn annotation_generics(&self) -> Option<&super::GenericParameters> {
        match self.annotation.as_ref() {
            Some(Type::Forall(ty)) => Some(&ty.generics),
            _ => None,
        }
    }
    /// Peel only the top-level generic function type.
    pub fn annotation_body(&self) -> Option<&Type> {
        self.annotation.as_ref().map(|ty| match ty {
            Type::Forall(ty) if self.generics().is_some() => ty.body.as_ref(),
            _ => ty,
        })
    }
    /// Companion parameters precede the member's own parameters.
    pub fn all_type_parameters(&self) -> Vec<TypeParameterPattern> {
        self.companion_generics
            .iter()
            .chain(self.generics())
            .flat_map(|g| g.parameters.iter().cloned())
            .collect()
    }
    pub fn all_trait_bounds(&self) -> Vec<TraitBound> {
        self.companion_generics
            .iter()
            .chain(self.generics())
            .flat_map(|g| g.trait_bounds.iter().cloned())
            .collect()
    }
    pub fn all_subtype_bounds(&self) -> Vec<SubtypeBound> {
        self.companion_generics
            .iter()
            .chain(self.generics())
            .flat_map(|g| g.subtype_bounds.iter().cloned())
            .collect()
    }
    pub fn all_equality_bounds(&self) -> Vec<EqualityBound> {
        self.companion_generics
            .iter()
            .chain(self.generics())
            .flat_map(|g| g.equality_bounds.iter().cloned())
            .collect()
    }
    pub fn is_generic(&self) -> bool {
        self.companion_generics
            .iter()
            .chain(self.generics())
            .any(|g| !g.parameters.is_empty())
    }

    /// The keyword that introduces this binding, or `None` for extern members,
    /// which are written without one.
    pub fn keyword(&self) -> Option<&'static str> {
        match self.kind {
            BindingKind::Def => Some("def"),
            BindingKind::Let => Some("let"),
            BindingKind::Const => Some("const"),
            BindingKind::Extern => None,
        }
    }

    pub fn is_extern(&self) -> bool {
        self.kind == BindingKind::Extern
    }

    pub fn declaration_prefix(&self) -> String {
        let Some(keyword) = self.keyword() else {
            return "<extern>".to_owned();
        };
        let mut prefix = keyword.to_owned();
        if self.mutable {
            prefix.push_str(" mut");
        }
        if self.signal {
            prefix.push_str(" signal");
        }
        prefix
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModifierVocabularyEntry {
    pub syntax: Syntax,
    pub name: String,
    pub argument: Option<Type>,
}
