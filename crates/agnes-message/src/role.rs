use serde::{Deserialize, Serialize};

/// Who produced a [`Message`](crate::Message).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Instructions or tool results supplied by the application.
    User,
    /// Content produced by the model.
    Assistant,
}
