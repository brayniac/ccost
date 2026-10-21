//! The on-disk format of Claude Code transcripts and agent metadata.
//!
//! Every field is optional because Claude Code versions add and remove
//! fields. Message content is deserialized only by `ContentLine`. Of the
//! fields read, only `description`, `agentType`, `parentAgentId`, `cwd`,
//! `sessionId` and `model` are printed, and callers must pass each through
//! [`sanitize`].

use std::io::{self, BufRead};

use serde::Deserialize;

/// Lines of a JSONL file as bytes. A line that is not valid UTF-8, such as
/// one cut mid-character by a concurrent write, is returned like any other
/// and fails to parse as JSON; it does not end the iteration.
pub struct ByteLines<R> {
    reader: R,
}

impl<R: BufRead> ByteLines<R> {
    pub fn new(reader: R) -> Self {
        Self { reader }
    }
}

impl<R: BufRead> Iterator for ByteLines<R> {
    type Item = io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut buf = Vec::new();
        match self.reader.read_until(b'\n', &mut buf) {
            Ok(0) => None,
            Ok(_) => Some(Ok(buf)),
            Err(e) => Some(Err(e)),
        }
    }
}

/// One line of a transcript, with only the fields needed for accounting.
/// Message content is not deserialized into this struct.
#[derive(Debug, Deserialize)]
pub struct Line {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub timestamp: Option<String>,
    #[serde(rename = "sessionId")]
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    #[serde(rename = "requestId")]
    pub request_id: Option<String>,
    #[serde(rename = "isSidechain")]
    pub is_sidechain: Option<bool>,
    pub message: Option<Message>,
}

#[derive(Debug, Deserialize)]
pub struct Message {
    pub id: Option<String>,
    pub model: Option<String>,
    pub usage: Option<Usage>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_creation: Option<CacheCreation>,
    /// `standard` or absent on every record seen so far. Any other value is
    /// a pricing mode this tool does not model, so it is counted and warned.
    pub speed: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CacheCreation {
    pub ephemeral_5m_input_tokens: Option<u64>,
    pub ephemeral_1h_input_tokens: Option<u64>,
}

/// Model name Claude Code writes for entries that were never sent to the API.
pub const SYNTHETIC_MODEL: &str = "<synthetic>";

impl Line {
    /// The usage of a billable record: an `assistant` line with
    /// `message.usage` whose model is not `<synthetic>`.
    pub fn billable_usage(&self) -> Option<&Usage> {
        if self.kind.as_deref() != Some("assistant") {
            return None;
        }
        let message = self.message.as_ref()?;
        if message.model.as_deref() == Some(SYNTHETIC_MODEL) {
            return None;
        }
        message.usage.as_ref()
    }

    pub fn is_synthetic(&self) -> bool {
        self.kind.as_deref() == Some("assistant")
            && self.message.as_ref().and_then(|m| m.model.as_deref()) == Some(SYNTHETIC_MODEL)
    }

    /// Deduplication key: `message.id`, falling back to `requestId`.
    pub fn dedup_key(&self) -> Option<&str> {
        self.message
            .as_ref()
            .and_then(|m| m.id.as_deref())
            .or(self.request_id.as_deref())
    }
}

/// Token counts by price class.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
}

impl Tokens {
    pub fn add(&mut self, o: &Tokens) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write_5m += o.cache_write_5m;
        self.cache_write_1h += o.cache_write_1h;
    }

    /// Lines of one streamed response repeat its usage, but earlier lines
    /// can carry a partial `output_tokens` that later lines raise. Counts
    /// never decrease within a response, so the field-wise max is the
    /// final value.
    pub fn max_assign(&mut self, o: &Tokens) {
        self.input = self.input.max(o.input);
        self.output = self.output.max(o.output);
        self.cache_read = self.cache_read.max(o.cache_read);
        self.cache_write_5m = self.cache_write_5m.max(o.cache_write_5m);
        self.cache_write_1h = self.cache_write_1h.max(o.cache_write_1h);
    }
}

/// Where a transcript file sits in the profile. Used to place cache writes
/// that the record does not split into 5m and 1h, and to check
/// `isSidechain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Main,
    Subagent,
}

impl Usage {
    /// Convert to token classes. Returns the tokens and whether part of
    /// `cache_creation_input_tokens` lacked a 5m/1h split. Unsplit writes
    /// are assigned by origin: main sessions write 1h cache and subagents
    /// write 5m cache.
    pub fn tokens(&self, origin: Origin) -> (Tokens, bool) {
        let cc = self.cache_creation.as_ref();
        let w5 = cc.and_then(|c| c.ephemeral_5m_input_tokens).unwrap_or(0);
        let w1 = cc.and_then(|c| c.ephemeral_1h_input_tokens).unwrap_or(0);
        let total = self.cache_creation_input_tokens.unwrap_or(w5 + w1);
        let rest = total.saturating_sub(w5 + w1);
        let mut t = Tokens {
            input: self.input_tokens.unwrap_or(0),
            output: self.output_tokens.unwrap_or(0),
            cache_read: self.cache_read_input_tokens.unwrap_or(0),
            cache_write_5m: w5,
            cache_write_1h: w1,
        };
        match origin {
            Origin::Main => t.cache_write_1h += rest,
            Origin::Subagent => t.cache_write_5m += rest,
        }
        (t, rest > 0)
    }
}

/// `agent-<id>.meta.json`.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct AgentMeta {
    #[serde(rename = "agentType")]
    pub agent_type: Option<String>,
    pub description: Option<String>,
    #[serde(rename = "spawnDepth")]
    pub spawn_depth: Option<u32>,
    #[serde(rename = "toolUseId")]
    pub tool_use_id: Option<String>,
    /// Present on every depth-2 meta seen (Claude Code 2.1.281 to 2.1.301).
    #[serde(rename = "parentAgentId")]
    pub parent_agent_id: Option<String>,
}

/// A line read for its message content. Used only to find an agent's first
/// prompt and the `tool_use` ids in a transcript; the text is matched, never
/// printed.
#[derive(Debug, Deserialize)]
pub struct ContentLine {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub message: Option<ContentMessage>,
}

#[derive(Debug, Deserialize)]
pub struct ContentMessage {
    pub content: Option<Content>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Debug, Deserialize)]
pub struct Block {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub text: Option<String>,
    pub id: Option<String>,
}

impl ContentLine {
    /// The concatenated text of a message, if it has any.
    pub fn text(&self) -> Option<String> {
        match self.message.as_ref()?.content.as_ref()? {
            Content::Text(s) => Some(s.clone()),
            Content::Blocks(blocks) => {
                let parts: Vec<&str> = blocks.iter().filter_map(|b| b.text.as_deref()).collect();
                (!parts.is_empty()).then(|| parts.join("\n"))
            }
        }
    }

    pub fn tool_use_ids(&self) -> impl Iterator<Item = &str> {
        let blocks = match self.message.as_ref().and_then(|m| m.content.as_ref()) {
            Some(Content::Blocks(b)) => b.as_slice(),
            _ => &[],
        };
        blocks
            .iter()
            .filter(|b| b.kind.as_deref() == Some("tool_use"))
            .filter_map(|b| b.id.as_deref())
    }
}

/// Maximum printed length of an untrusted string.
pub const MAX_PRINT_CHARS: usize = 80;

/// Make an untrusted string safe to print to a terminal: control
/// characters and bidirectional marks, embeddings, overrides and isolates
/// become spaces, runs of whitespace
/// collapse, and the result is truncated to [`MAX_PRINT_CHARS`].
pub fn sanitize(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_control() || is_bidi_control(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_PRINT_CHARS)
        .collect()
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_lines_survive_invalid_utf8() {
        let data: &[u8] = b"{\"a\":1}\n{\"b\":\"caf\xc3\n{\"c\":2}";
        let lines: Vec<Vec<u8>> = ByteLines::new(data).map(Result::unwrap).collect();
        assert_eq!(lines.len(), 3);
        assert!(serde_json::from_slice::<serde_json::Value>(&lines[1]).is_err());
        assert!(serde_json::from_slice::<serde_json::Value>(&lines[2]).is_ok());
    }

    #[test]
    fn unsplit_cache_write_follows_origin() {
        let u = Usage {
            cache_creation_input_tokens: Some(100),
            cache_creation: Some(CacheCreation {
                ephemeral_5m_input_tokens: Some(30),
                ephemeral_1h_input_tokens: None,
            }),
            ..Default::default()
        };
        let (main, missing) = u.tokens(Origin::Main);
        assert!(missing);
        assert_eq!((main.cache_write_5m, main.cache_write_1h), (30, 70));
        let (sub, _) = u.tokens(Origin::Subagent);
        assert_eq!((sub.cache_write_5m, sub.cache_write_1h), (100, 0));
    }

    #[test]
    fn split_cache_write_is_kept_separate() {
        let line: Line = serde_json::from_str(
            r#"{"type":"assistant","message":{"id":"m","model":"x","usage":{
                "input_tokens":1,"output_tokens":2,"cache_read_input_tokens":3,
                "cache_creation_input_tokens":9,
                "cache_creation":{"ephemeral_5m_input_tokens":4,"ephemeral_1h_input_tokens":5},
                "iterations":[{"input_tokens":1,"output_tokens":2}]}}}"#,
        )
        .unwrap();
        let (t, missing) = line.billable_usage().unwrap().tokens(Origin::Main);
        assert!(!missing);
        assert_eq!(
            t,
            Tokens {
                input: 1,
                output: 2,
                cache_read: 3,
                cache_write_5m: 4,
                cache_write_1h: 5
            }
        );
    }

    #[test]
    fn sanitize_strips_control_and_truncates() {
        assert_eq!(sanitize("a\x1b[31mb\nc\u{202e}d"), "a [31mb c d");
        assert_eq!(sanitize(&"x".repeat(200)).chars().count(), MAX_PRINT_CHARS);
    }
}
