use std::fmt;
use std::sync::Arc;

use agnes_message::{Text, ToolName, ToolSpec};
use agnes_runtime::RequestContext;
use serde_json::Value;

use crate::{
    Approval, ApprovalPolicy, ApprovalRequest, AuthorizeError, AuthorizedCall, DenyWrites,
    RegistryError, Tool, ToolAccess,
};

/// An ordered collection of tools with precomputed model-facing specs.
///
/// Registration validates names once, so the turn loop can build a request
/// without fallible work. The registry also owns the approval policy:
/// [`ToolRegistry::authorize`] is the only way to obtain an executable
/// [`AuthorizedCall`], and there is no lookup that bypasses it.
#[derive(Clone)]
pub struct ToolRegistry {
    entries: Vec<Entry>,
    specs: Vec<ToolSpec>,
    policy: Arc<dyn ApprovalPolicy>,
}

#[derive(Clone)]
struct Entry {
    name: ToolName,
    description: Text,
    access: ToolAccess,
    tool: Arc<dyn Tool>,
}

impl ToolRegistry {
    /// Builds a registry from owned tools with the default
    /// [`DenyWrites`] policy.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError`] when a tool name is invalid or duplicated.
    pub fn new<T>(tools: impl IntoIterator<Item = T>) -> Result<Self, RegistryError>
    where
        T: Tool + 'static,
    {
        let policy: Arc<dyn ApprovalPolicy> = Arc::new(DenyWrites);
        Self::with_policy(tools, policy)
    }

    /// Builds a registry from owned tools with a host-provided policy.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError`] when a tool name is invalid or duplicated.
    pub fn with_policy<T>(
        tools: impl IntoIterator<Item = T>,
        policy: Arc<dyn ApprovalPolicy>,
    ) -> Result<Self, RegistryError>
    where
        T: Tool + 'static,
    {
        Self::from_shared_with_policy(
            tools
                .into_iter()
                .map(|tool| Arc::new(tool) as Arc<dyn Tool>),
            policy,
        )
    }

    /// Builds a registry from already shared tools with the default
    /// [`DenyWrites`] policy.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError`] when a tool name is invalid or duplicated.
    pub fn from_shared(
        tools: impl IntoIterator<Item = Arc<dyn Tool>>,
    ) -> Result<Self, RegistryError> {
        let policy: Arc<dyn ApprovalPolicy> = Arc::new(DenyWrites);
        Self::from_shared_with_policy(tools, policy)
    }

    /// Builds a registry from already shared tools with a host-provided
    /// policy.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError`] when a tool name is invalid or duplicated.
    pub fn from_shared_with_policy(
        tools: impl IntoIterator<Item = Arc<dyn Tool>>,
        policy: Arc<dyn ApprovalPolicy>,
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
            let description = Text::from(tool.description());
            let access = tool.access();
            specs.push(ToolSpec {
                name: name.clone(),
                description: description.clone(),
                input_schema: tool.input_schema(),
            });
            entries.push(Entry {
                name,
                description,
                access,
                tool,
            });
        }
        Ok(Self {
            entries,
            specs,
            policy,
        })
    }

    /// Authorizes one call and returns a token that can run it once.
    ///
    /// The policy sees the tool's description, access level, input, and
    /// preview. `ToolAccess::ReadOnly` tools are not exempt: the policy decides
    /// every call.
    ///
    /// # Errors
    ///
    /// Returns [`AuthorizeError::UnknownTool`] when no tool has this name, and
    /// [`AuthorizeError::Denied`] when the policy denies the call.
    pub async fn authorize(
        &self,
        name: &ToolName,
        input: &Value,
        context: &RequestContext,
    ) -> Result<AuthorizedCall, AuthorizeError> {
        let entry = self
            .entries
            .iter()
            .find(|entry| &entry.name == name)
            .ok_or_else(|| AuthorizeError::UnknownTool { name: name.clone() })?;
        let preview = entry.tool.preview(context, input).await;
        let request = ApprovalRequest::new(
            name.as_str(),
            entry.description.as_str(),
            entry.access,
            input,
            preview.as_ref(),
        );
        match self.policy.decide(context, request).await {
            Approval::Allow | Approval::AllowForSession => {
                Ok(AuthorizedCall::new(Arc::clone(&entry.tool), input.clone()))
            }
            Approval::Deny(reason) => Err(AuthorizeError::Denied { reason }),
        }
    }

    /// The side-effect level of a registered tool.
    #[must_use]
    pub fn access(&self, name: &ToolName) -> Option<ToolAccess> {
        self.entries
            .iter()
            .find(|entry| &entry.name == name)
            .map(|entry| entry.access)
    }

    /// Returns `true` when a tool with this name is registered.
    #[must_use]
    pub fn contains(&self, name: &ToolName) -> bool {
        self.access(name).is_some()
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use agnes_message::{Text, ToolName};
    use agnes_runtime::RequestContext;
    use async_trait::async_trait;
    use serde_json::{Value, json};

    use crate::{
        Approval, ApprovalPolicy, ApprovalRequest, AuthorizeError, DenyAll, RegistryError, Tool,
        ToolAccess, ToolError,
    };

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

        async fn call(&self, _context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
            Ok(Text::from("ok"))
        }
    }

    struct ReadOnlyTool;

    #[async_trait]
    impl Tool for ReadOnlyTool {
        fn name(&self) -> &'static str {
            "ReadOnly"
        }

        fn description(&self) -> &'static str {
            "has no side effects"
        }

        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }

        fn access(&self) -> ToolAccess {
            ToolAccess::ReadOnly
        }

        async fn call(&self, _context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
            Ok(Text::from("ok"))
        }
    }

    struct CountingTool(Arc<AtomicUsize>);

    #[async_trait]
    impl Tool for CountingTool {
        fn name(&self) -> &'static str {
            "Count"
        }

        fn description(&self) -> &'static str {
            "counts calls"
        }

        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }

        async fn call(&self, _context: &RequestContext, _input: Value) -> Result<Text, ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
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
        assert!(!registry.contains(&name));
        assert!(registry.access(&name).is_none());
    }

    #[tokio::test]
    async fn default_policy_allows_read_only_and_denies_mutations() {
        let context = RequestContext::new();
        let read = ToolName::try_from("ReadOnly").unwrap();
        let write = ToolName::try_from("Count").unwrap();
        let read_registry = ToolRegistry::new([ReadOnlyTool]).unwrap();
        let write_registry =
            ToolRegistry::new([CountingTool(Arc::new(AtomicUsize::new(0)))]).unwrap();
        let _ = read_registry
            .authorize(&read, &json!({}), &context)
            .await
            .unwrap();
        assert!(matches!(
            write_registry.authorize(&write, &json!({}), &context).await,
            Err(AuthorizeError::Denied { .. })
        ));
    }

    #[tokio::test]
    async fn denied_calls_never_execute() {
        let calls = Arc::new(AtomicUsize::new(0));
        let registry = ToolRegistry::with_policy(
            [CountingTool(Arc::clone(&calls))],
            Arc::new(DenyAll),
        )
        .unwrap();
        let name = ToolName::try_from("Count").unwrap();
        let _ = registry
            .authorize(&name, &json!({}), &RequestContext::new())
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn approval_request_carries_description_and_access() {
        struct RecordingPolicy(Arc<Mutex<Option<(String, ToolAccess)>>>);

        #[async_trait]
        impl ApprovalPolicy for RecordingPolicy {
            async fn decide(
                &self,
                _context: &RequestContext,
                request: ApprovalRequest<'_>,
            ) -> Approval {
                *self.0.lock().unwrap() = Some((request.description.to_owned(), request.access));
                Approval::Allow
            }
        }

        let seen = Arc::new(Mutex::new(None));
        let registry = ToolRegistry::with_policy(
            [CountingTool(Arc::new(AtomicUsize::new(0)))],
            Arc::new(RecordingPolicy(Arc::clone(&seen))),
        )
        .unwrap();
        let name = ToolName::try_from("Count").unwrap();
        let _ = registry
            .authorize(&name, &json!({}), &RequestContext::new())
            .await
            .unwrap();
        assert_eq!(
            seen.lock().unwrap().as_ref().map(|(d, a)| (d.as_str(), *a)),
            Some(("counts calls", ToolAccess::Mutating))
        );
    }

    #[tokio::test]
    async fn unknown_tools_are_rejected_without_a_policy_call() {
        let registry = ToolRegistry::new(Vec::<CountingTool>::new()).unwrap();
        let name = ToolName::try_from("Missing").unwrap();
        assert!(matches!(
            registry
                .authorize(&name, &json!({}), &RequestContext::new())
                .await,
            Err(AuthorizeError::UnknownTool { .. })
        ));
    }
}
