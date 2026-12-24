//! Long messages to an Agent, such as a device's monitors with their scripts,
//! sent on its control connection in parts.
//!
//! One frame has a size limit on the Agent's side, and one write a time limit
//! on the server's, so a message of many scripts sent whole could end the
//! connection it was sent on, and the next one too. The server cuts the JSON
//! of a message longer than [`AGENT_MESSAGE_PART_BYTES`] into
//! [`AgentCommand::Part`]s, sent one right after another, and the Agent takes
//! the message once it has joined them all ([`AgentMessageParts`]).
use crate::AgentCommand;

/// The most of a message's JSON one part carries. A part is itself JSON, which
/// at most doubles it. The largest message makes far fewer parts than the
/// Agent's connection queues.
pub const AGENT_MESSAGE_PART_BYTES: usize = 128 * 1024;
/// The longest message an Agent joins from parts.
pub const MAX_AGENT_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// The parts of a message whose JSON is `json`.
pub fn agent_message_parts(mut json: &str) -> impl Iterator<Item = AgentCommand> + '_ {
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        let text = crate::truncate_text(json, AGENT_MESSAGE_PART_BYTES);
        json = &json[text.len()..];
        done = json.is_empty();
        Some(AgentCommand::Part {
            text: text.to_owned(),
            last: done,
        })
    })
}

/// Joins the parts of a message on one connection.
#[derive(Debug, Default)]
pub struct AgentMessageParts {
    text: String,
    too_long: bool,
}

impl AgentMessageParts {
    /// Takes the next part. Returns the message once this was its last, or
    /// says why the Agent doesn't take it.
    pub fn add(&mut self, text: &str, last: bool) -> Result<Option<String>, String> {
        if self.text.len() + text.len() > MAX_AGENT_MESSAGE_BYTES {
            self.too_long = true;
            self.text = String::new();
        }
        if !self.too_long {
            self.text.push_str(text);
        }
        if !last {
            return Ok(None);
        }
        let Self { text, too_long } = std::mem::take(self);
        if too_long {
            return Err(format!(
                "the message is longer than {MAX_AGENT_MESSAGE_BYTES} bytes"
            ));
        }
        Ok(Some(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn join(parts: &mut AgentMessageParts, json: &str) -> Vec<Result<Option<String>, String>> {
        agent_message_parts(json)
            .map(|part| {
                let AgentCommand::Part { text, last } = part else {
                    panic!("not a part: {part:?}");
                };
                assert!(text.len() <= AGENT_MESSAGE_PART_BYTES);
                parts.add(&text, last)
            })
            .collect()
    }

    #[test]
    fn a_message_cut_into_parts_is_joined_whole() {
        let mut parts = AgentMessageParts::default();
        // Characters of three bytes, which no part may split.
        let json = "\u{20ac}".repeat(AGENT_MESSAGE_PART_BYTES);
        let joined = join(&mut parts, &json);
        assert_eq!(joined.len(), 4);
        assert!(joined[..3].iter().all(|part| *part == Ok(None)));
        assert_eq!(joined[3], Ok(Some(json)));
        assert_eq!(join(&mut parts, "{}"), [Ok(Some("{}".to_owned()))]);
    }

    #[test]
    fn a_message_too_long_is_refused_and_the_next_one_taken() {
        let mut parts = AgentMessageParts::default();
        let joined = join(&mut parts, &"a".repeat(MAX_AGENT_MESSAGE_BYTES + 1));
        assert!(joined.last().unwrap().is_err());
        assert_eq!(join(&mut parts, "{}"), [Ok(Some("{}".to_owned()))]);
    }
}
