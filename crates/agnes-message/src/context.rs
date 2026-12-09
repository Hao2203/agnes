use crate::Message;

/// A read-only, contiguous view of the messages in a conversation history.
///
/// The history itself is the append-only log; a `Context` borrows a slice of
/// it and is the value providers render into a request. Views are cheap to
/// copy, so a caller can take one before awaiting without holding a mutable
/// borrow of the underlying history.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Context<'a> {
    messages: &'a [Message],
}

impl<'a> Context<'a> {
    /// Creates a view over `messages`.
    #[must_use]
    pub const fn new(messages: &'a [Message]) -> Self {
        Self { messages }
    }

    /// Creates an empty view.
    #[must_use]
    pub const fn empty() -> Self {
        Self { messages: &[] }
    }

    /// Returns the underlying messages.
    #[must_use]
    pub const fn as_slice(&self) -> &'a [Message] {
        self.messages
    }

    /// Number of messages in the view.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.messages.len()
    }

    /// Returns `true` when the view contains no messages.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Iterates over the messages in the view.
    pub fn iter(&self) -> std::slice::Iter<'a, Message> {
        self.messages.iter()
    }

    /// Returns the last message in the view.
    #[must_use]
    pub fn last(&self) -> Option<&'a Message> {
        self.messages.last()
    }

    /// Returns a view over the last `count` messages.
    #[must_use]
    pub fn tail(&self, count: usize) -> Self {
        let start = self.messages.len().saturating_sub(count);
        Self {
            messages: &self.messages[start..],
        }
    }

    /// Returns a view with the first `count` messages removed.
    #[must_use]
    pub fn skip(&self, count: usize) -> Self {
        let start = count.min(self.messages.len());
        Self {
            messages: &self.messages[start..],
        }
    }

    /// Splits the view at `index`, clamping it to the view's length.
    #[must_use]
    pub fn split_at(&self, index: usize) -> (Self, Self) {
        let (before, after) = self.messages.split_at(index.min(self.messages.len()));
        (Self { messages: before }, Self { messages: after })
    }
}

impl<'a> IntoIterator for Context<'a> {
    type Item = &'a Message;
    type IntoIter = std::slice::Iter<'a, Message>;

    fn into_iter(self) -> Self::IntoIter {
        self.messages.iter()
    }
}

impl<'a> IntoIterator for &Context<'a> {
    type Item = &'a Message;
    type IntoIter = std::slice::Iter<'a, Message>;

    fn into_iter(self) -> Self::IntoIter {
        self.messages.iter()
    }
}

#[cfg(test)]
mod tests {
    use crate::{ContentBlock, Message, Role, Text};

    use super::Context;

    fn message(role: Role, value: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text {
                text: Text::from(value),
            }],
        }
    }

    fn messages() -> Vec<Message> {
        vec![
            message(Role::User, "one"),
            message(Role::Assistant, "two"),
            message(Role::User, "three"),
        ]
    }

    #[test]
    fn empty_view_has_no_messages() {
        let context = Context::empty();
        assert!(context.is_empty());
        assert_eq!(context.len(), 0);
        assert_eq!(context.as_slice(), &[]);
        assert!(context.last().is_none());
    }

    #[test]
    fn tail_and_skip_are_bounded() {
        let messages = messages();
        let context = Context::new(&messages);

        assert_eq!(context.tail(2).len(), 2);
        assert_eq!(context.tail(10).len(), 3);
        assert_eq!(context.tail(0).len(), 0);

        assert_eq!(context.skip(2).len(), 1);
        assert_eq!(context.skip(10).len(), 0);
        assert_eq!(context.skip(0).len(), 3);
    }

    #[test]
    fn split_at_clamps_the_index() {
        let messages = messages();
        let context = Context::new(&messages);

        let (before, after) = context.split_at(1);
        assert_eq!(before.len(), 1);
        assert_eq!(after.len(), 2);

        let (before, after) = context.split_at(10);
        assert_eq!(before.len(), 3);
        assert!(after.is_empty());
    }

    #[test]
    fn iterates_in_order() {
        let messages = messages();
        let context = Context::new(&messages);
        let texts: Vec<&str> = context
            .into_iter()
            .filter_map(|message| match &message.content[0] {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["one", "two", "three"]);
    }
}
