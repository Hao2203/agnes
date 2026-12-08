//! An in-memory conversation history shared by agent runs.
//!
//! The history stores provider-agnostic [`Message`] values and never depends
//! on a provider crate.

use agnes_message::{ContentBlock, Message, Role, Text};

/// An ordered, growing list of conversation messages.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct History {
    messages: Vec<Message>,
}

impl History {
    /// Creates an empty history.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a message.
    pub fn push(&mut self, message: Message) {
        self.messages.push(message);
    }

    /// Appends a user message containing a single text block.
    pub fn push_user_text(&mut self, text: Text) {
        self.push(Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text }],
        });
    }

    /// Appends an assistant message containing a single text block.
    pub fn push_assistant_text(&mut self, text: Text) {
        self.push(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text { text }],
        });
    }

    /// Returns the messages, oldest first.
    #[must_use]
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Iterates over the messages, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = &Message> {
        self.messages.iter()
    }

    /// Number of stored messages.
    #[must_use]
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Returns `true` when no messages are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Removes every message.
    pub fn clear(&mut self) {
        self.messages.clear();
    }
}
