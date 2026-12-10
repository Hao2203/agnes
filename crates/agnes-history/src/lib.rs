//! An in-memory conversation history shared by agent runs.
//!
//! The history is the append-only log. [`History::context`] returns a
//! read-only [`Context`] view of the messages a provider should see, so
//! callers can pass a stable snapshot without handing out mutable access to
//! the log.
//!
//! The history stores provider-agnostic [`Message`] values and never depends
//! on a provider crate.

use agnes_message::{ContentBlock, Context, Message, Role, Text};

/// A position in a [`History`], used to view only the messages appended after
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Marker(usize);

impl Marker {
    /// The number of messages that preceded this marker when it was created.
    #[must_use]
    pub const fn index(self) -> usize {
        self.0
    }
}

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

    /// Returns a read-only view of the whole history.
    #[must_use]
    pub fn context(&self) -> Context<'_> {
        Context::new(&self.messages)
    }

    /// Returns a view of the messages appended after `marker`.
    ///
    /// # Panics
    ///
    /// Panics if `marker` points past the end of this history, which happens
    /// when it was taken from a longer history.
    #[must_use]
    pub fn context_from(&self, marker: Marker) -> Context<'_> {
        Context::new(&self.messages[marker.index()..])
    }

    /// Marks the current end of the history.
    #[must_use]
    pub fn mark(&self) -> Marker {
        Marker(self.messages.len())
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

    /// Shortens the history to `len` messages.
    ///
    /// This is the rollback primitive for a failed turn: record
    /// [`History::len`] before appending and restore it on error. When `len`
    /// exceeds the current length this does nothing.
    pub fn truncate(&mut self, len: usize) {
        self.messages.truncate(len);
    }
}

#[cfg(test)]
mod tests {
    use agnes_message::{ContentBlock, Role, Text};

    use super::History;

    fn text_of(message: &agnes_message::Message) -> &str {
        match &message.content[0] {
            ContentBlock::Text { text } => text.as_str(),
            other => panic!("unexpected block: {other:?}"),
        }
    }

    #[test]
    fn context_tracks_appended_messages() {
        let mut history = History::new();
        assert!(history.context().is_empty());

        history.push_user_text(Text::from("one"));
        history.push_assistant_text(Text::from("two"));

        assert_eq!(history.context().len(), 2);
        assert_eq!(text_of(&history.context().as_slice()[0]), "one");
        assert_eq!(text_of(&history.context().as_slice()[1]), "two");
    }

    #[test]
    fn marker_views_only_the_suffix() {
        let mut history = History::new();
        history.push_user_text(Text::from("before"));

        let marker = history.mark();
        assert_eq!(marker.index(), 1);

        history.push_assistant_text(Text::from("after"));

        let suffix = history.context_from(marker);
        assert_eq!(suffix.len(), 1);
        assert_eq!(text_of(&suffix.as_slice()[0]), "after");
        assert_eq!(history.context().len(), 2);
    }

    #[test]
    fn truncate_restores_an_earlier_length() {
        let mut history = History::new();
        history.push_user_text(Text::from("one"));
        let mark = history.len();
        history.push_assistant_text(Text::from("two"));

        history.truncate(mark);
        assert_eq!(history.len(), 1);

        history.truncate(10);
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn a_fresh_marker_views_everything_appended_next() {
        let mut history = History::new();
        let marker = history.mark();
        history.push_user_text(Text::from("first"));

        let suffix = history.context_from(marker);
        assert_eq!(suffix.len(), 1);
        assert_eq!(text_of(&suffix.as_slice()[0]), "first");
        assert_eq!(suffix.as_slice()[0].role, Role::User);
    }
}
