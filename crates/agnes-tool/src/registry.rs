use std::fmt;
use std::sync::Arc;

use agnes_message::{Text, ToolName, ToolSpec};

use crate::{RegistryError, Tool};

/// An ordered collection of tools with precomputed model-facing specs.
///
/// Registration validates names once, so the turn loop can build a request
/// without fallible work.
#[derive(Clone)]
pub struct ToolRegistry {
    entries: Vec<Entry>,
    specs: Vec<ToolSpec>,
}

#[derive(Clone)]
struct Entry {
    name: ToolName,
    tool: Arc<dyn Tool>,
}

impl ToolRegistry {
    /// Builds a registry from owned tools.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError`] when a tool name is invalid or duplicated.
    pub fn new<T>(tools: impl IntoIterator<Item = T>) -> Result<Self, RegistryError>
    where
        T: Tool + 'static,
    {
        Self::from_shared(
            tools
                .into_iter()
                .map(|tool| Arc::new(tool) as Arc<dyn Tool>),
        )
    }

    /// Builds a registry from already shared tools.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError`] when a tool name is invalid or duplicated.
    pub fn from_shared(
        tools: impl IntoIterator<Item = Arc<dyn Tool>>,
    ) -> Result<Self, RegistryError> {
        let mut entries = Vec::new();
        let mut specs = Vec::new();
        for tool in tools {
            let raw_name = tool.name();
            let name =
                ToolName::try_from(raw_name).map_err(|source| RegistryError::InvalidName {
                    name: Text::from(raw_name),
                    source,
                })?;
            if entries.iter().any(|entry: &Entry| entry.name == name) {
                return Err(RegistryError::Duplicate(name));
            }
            specs.push(ToolSpec {
                name: name.clone(),
                description: Text::from(tool.description()),
                input_schema: tool.input_schema(),
            });
            entries.push(Entry { name, tool });
        }
        Ok(Self { entries, specs })
    }

    /// Looks up a tool by name.
    #[must_use]
    pub fn get(&self, name: &ToolName) -> Option<&dyn Tool> {
        self.entries
            .iter()
            .find(|entry| &entry.name == name)
            .map(|entry| entry.tool.as_ref())
    }

    /// The model-facing specifications, in registration order.
    #[must_use]
    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    /// Number of registered tools.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no tools are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl fmt::Debug for ToolRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        formatter
            .debug_struct("ToolRegistry")
            .field("tools", &names)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::{RegistryError, Tool, ToolError};
    use agnes_message::{Text, ToolName};
    use async_trait::async_trait;

    use super::ToolRegistry;

    struct Named(&'static str);

    #[async_trait]
    impl Tool for Named {
        fn name(&self) -> &'static str {
            self.0
        }

        fn description(&self) -> &'static str {
            "test tool"
        }

        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }

        async fn call(&self, _input: Value) -> Result<Text, ToolError> {
            Ok(Text::from("ok"))
        }
    }

    #[test]
    fn builds_model_facing_specs() {
        let registry = ToolRegistry::new([Named("Echo")]).unwrap();
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.specs()[0].name.as_str(), "Echo");
        assert_eq!(registry.specs()[0].description.as_str(), "test tool");
    }

    #[test]
    fn rejects_duplicate_names() {
        assert!(matches!(
            ToolRegistry::new([Named("Echo"), Named("Echo")]),
            Err(RegistryError::Duplicate(_))
        ));
    }

    #[test]
    fn rejects_invalid_names() {
        assert!(matches!(
            ToolRegistry::new([Named("bad name")]),
            Err(RegistryError::InvalidName { .. })
        ));
    }

    #[test]
    fn unknown_lookup_returns_none() {
        let registry = ToolRegistry::new(Vec::<Named>::new()).unwrap();
        assert!(registry.is_empty());
        let name = ToolName::try_from("Missing").unwrap();
        assert!(registry.get(&name).is_none());
    }
}
