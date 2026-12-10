//! The program's trait declarations, which decide what is compile-time code.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct TraitKey(pub ModuleId, pub String);

#[derive(Default)]
pub(super) struct Registry {
    pub(super) declarations: HashMap<TraitKey, staple_syntax::TraitDeclaration>,
}

pub(super) fn plain_item(mut item: &Item) -> &Item {
    while let Item::Modified(modified) = item {
        if !modified
            .modifiers
            .iter()
            .all(|m| m.namespace.is_none() && m.name == "doc")
        {
            break;
        }
        item = &modified.item;
    }
    item
}

impl Registry {
    /// Every trait declaration in the program, by the module that declares
    /// it and its name.
    pub(super) fn collect(program: &Program) -> Self {
        let mut registry = Self::default();
        for module in program.modules() {
            for item in &module.syntax.items {
                if let Item::TraitDeclaration(declaration) = plain_item(item) {
                    registry.declarations.insert(
                        TraitKey(module.id, declaration.name.clone()),
                        *declaration.clone(),
                    );
                }
            }
        }
        registry
    }
}

impl MacroExpander {
    pub(super) fn trait_key(
        &self,
        module: ModuleId,
        named: &staple_syntax::NamedType,
    ) -> Option<TraitKey> {
        let helper = match &named.namespace {
            Some(namespace) => self.scopes[module.0]
                .namespaces
                .get(namespace)
                .and_then(|m| self.scopes[m.0].helpers.get(&named.name))
                .cloned(),
            None => self.lookup_helper(module, &named.name),
        }?;
        Some(TraitKey(helper.module, helper.binding.name.clone()))
    }

}
