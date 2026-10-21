//! Assigning each subagent to the `review` or `other-sub` bucket.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Serialize;

use crate::Error;
use crate::transcript::{AgentMeta, ByteLines, ContentLine};

pub const DEFAULT_REVIEW_PATTERN: &str =
    r"(?i)review|adversar|verif|re-review|fact-check|audit|try to break";

/// Lines read from the head of an agent transcript looking for its prompt.
const PROMPT_SEARCH_LINES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Bucket {
    Main,
    Review,
    OtherSub,
}

impl Bucket {
    pub const ALL: [Bucket; 3] = [Bucket::Main, Bucket::Review, Bucket::OtherSub];

    pub fn name(self) -> &'static str {
        match self {
            Bucket::Main => "main",
            Bucket::Review => "review",
            Bucket::OtherSub => "other-sub",
        }
    }
}

/// Why an agent landed in its bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reason {
    /// The meta `description` matched the review pattern.
    Description,
    /// The first user message began with "Review" or "Adversarial", or
    /// contained "try to break".
    Prompt,
    /// Depth-2 agent placed in its parent's bucket.
    Parent,
    /// Nothing matched.
    NoMatch,
}

/// How a depth-2 agent's parent was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ParentLink {
    /// Depth 1 (or no depth recorded): no parent lookup.
    None,
    /// `parentAgentId` in the meta.
    MetaParentId,
    /// The agent's `toolUseId` found in a sibling agent transcript.
    ToolUseId,
    /// The `toolUseId` was found in the main session, so the agent was in
    /// fact spawned by the main session.
    MainSession,
    /// No parent found; classified on its own description and prompt.
    Unresolved,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentClass {
    pub id: String,
    pub agent_type: Option<String>,
    /// Raw description; callers sanitize before printing.
    pub description: Option<String>,
    pub depth: Option<u32>,
    pub parent: Option<String>,
    pub parent_link: ParentLink,
    pub bucket: Bucket,
    pub reason: Reason,
    pub meta_found: bool,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct ClassifyStats {
    pub agents: u64,
    pub meta_missing: u64,
    pub meta_unparseable: u64,
    pub description_missing: u64,
    pub spawn_depth_missing: u64,
    pub prompt_missing: u64,
    /// Agents with `spawnDepth` >= 2 or a `parentAgentId`.
    pub depth2: u64,
    pub parent_via_meta: u64,
    pub parent_via_tool_use: u64,
    /// `toolUseId` found in the main session: treated as depth 1.
    pub parent_main_session: u64,
    pub parent_unresolved: u64,
}

pub struct Classifier {
    pattern: Regex,
}

impl Classifier {
    pub fn new(pattern: &str) -> Result<Self, Error> {
        Ok(Self {
            pattern: Regex::new(pattern)?,
        })
    }

    pub fn description_matches(&self, d: &str) -> bool {
        self.pattern.is_match(d)
    }
}

/// The prompt rule: the agent's first user message begins with "Review" or
/// "Adversarial", or contains "try to break".
pub fn prompt_is_review(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("Review") || t.starts_with("Adversarial") || t.contains("try to break")
}

/// An agent is identified by its `subagents` directory and its id.
pub type AgentKey = (PathBuf, String);

/// Classifies agents on demand, memoizing results and the per-directory
/// `toolUseId` index.
pub struct AgentClassifier<'a> {
    classifier: &'a Classifier,
    done: HashMap<AgentKey, AgentClass>,
    tool_use_index: HashMap<PathBuf, HashMap<String, String>>,
    pub stats: ClassifyStats,
}

impl<'a> AgentClassifier<'a> {
    pub fn new(classifier: &'a Classifier) -> Self {
        Self {
            classifier,
            done: HashMap::new(),
            tool_use_index: HashMap::new(),
            stats: ClassifyStats::default(),
        }
    }

    pub fn into_agents(self) -> (HashMap<AgentKey, AgentClass>, ClassifyStats) {
        (self.done, self.stats)
    }

    /// Classify agent `id` whose files live in `dir` (a `subagents`
    /// directory).
    pub fn classify(&mut self, dir: &Path, id: &str) -> Bucket {
        self.resolve(dir, id, &mut HashSet::new())
    }

    fn resolve(&mut self, dir: &Path, id: &str, visiting: &mut HashSet<String>) -> Bucket {
        let key = (dir.to_path_buf(), id.to_string());
        if let Some(c) = self.done.get(&key) {
            return c.bucket;
        }
        visiting.insert(id.to_string());

        self.stats.agents += 1;
        let meta = self.read_meta(dir, id);
        let meta_found = meta.is_some();
        let meta = meta.unwrap_or_default();
        if meta.description.is_none() {
            self.stats.description_missing += 1;
        }
        if meta.spawn_depth.is_none() {
            self.stats.spawn_depth_missing += 1;
        }

        let mut class = AgentClass {
            id: id.to_string(),
            agent_type: meta.agent_type.clone(),
            description: meta.description.clone(),
            depth: meta.spawn_depth,
            parent: None,
            parent_link: ParentLink::None,
            bucket: Bucket::OtherSub,
            reason: Reason::NoMatch,
            meta_found,
        };

        let mut parent_bucket = None;
        if meta.spawn_depth.is_some_and(|d| d >= 2) || meta.parent_agent_id.is_some() {
            self.stats.depth2 += 1;
            let (parent, link) = self.find_parent(dir, id, &meta);
            class.parent_link = link;
            match link {
                ParentLink::MetaParentId => self.stats.parent_via_meta += 1,
                ParentLink::ToolUseId => self.stats.parent_via_tool_use += 1,
                ParentLink::MainSession => self.stats.parent_main_session += 1,
                ParentLink::Unresolved => self.stats.parent_unresolved += 1,
                ParentLink::None => {}
            }
            if let Some(p) = parent {
                if !visiting.contains(&p) {
                    parent_bucket = Some(self.resolve(dir, &p, visiting));
                }
                class.parent = Some(p);
            }
        }

        match parent_bucket {
            Some(b) => {
                class.bucket = b;
                class.reason = Reason::Parent;
            }
            None => {
                let (bucket, reason) = self.own_bucket(dir, id, &meta);
                class.bucket = bucket;
                class.reason = reason;
            }
        }
        visiting.remove(id);
        let bucket = class.bucket;
        self.done.insert(key, class);
        bucket
    }

    fn own_bucket(&mut self, dir: &Path, id: &str, meta: &AgentMeta) -> (Bucket, Reason) {
        if meta
            .description
            .as_deref()
            .is_some_and(|d| self.classifier.description_matches(d))
        {
            return (Bucket::Review, Reason::Description);
        }
        match first_prompt(&dir.join(format!("agent-{id}.jsonl"))) {
            Some(p) if prompt_is_review(&p) => (Bucket::Review, Reason::Prompt),
            Some(_) => (Bucket::OtherSub, Reason::NoMatch),
            None => {
                self.stats.prompt_missing += 1;
                (Bucket::OtherSub, Reason::NoMatch)
            }
        }
    }

    fn read_meta(&mut self, dir: &Path, id: &str) -> Option<AgentMeta> {
        let Ok(text) = std::fs::read_to_string(dir.join(format!("agent-{id}.meta.json"))) else {
            self.stats.meta_missing += 1;
            return None;
        };
        match serde_json::from_str(&text) {
            Ok(m) => Some(m),
            Err(_) => {
                self.stats.meta_unparseable += 1;
                None
            }
        }
    }

    fn find_parent(
        &mut self,
        dir: &Path,
        id: &str,
        meta: &AgentMeta,
    ) -> (Option<String>, ParentLink) {
        if let Some(p) = &meta.parent_agent_id {
            let exists = dir.join(format!("agent-{p}.meta.json")).exists()
                || dir.join(format!("agent-{p}.jsonl")).exists();
            if exists && p != id {
                return (Some(p.clone()), ParentLink::MetaParentId);
            }
        }
        let Some(tool_use) = &meta.tool_use_id else {
            return (None, ParentLink::Unresolved);
        };
        let index = self
            .tool_use_index
            .entry(dir.to_path_buf())
            .or_insert_with(|| build_tool_use_index(dir));
        match index.get(tool_use) {
            Some(owner) if owner == MAIN_SESSION => (None, ParentLink::MainSession),
            Some(owner) if owner != id => (Some(owner.clone()), ParentLink::ToolUseId),
            _ => (None, ParentLink::Unresolved),
        }
    }
}

/// Owner name used in the tool-use index for the main session transcript.
const MAIN_SESSION: &str = "";

/// Map every `tool_use` id in the agent transcripts of `dir`, and in the
/// main session transcript beside it, to the agent that issued it.
fn build_tool_use_index(dir: &Path) -> HashMap<String, String> {
    let mut index = HashMap::new();
    let mut sources: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(id) = name
                .strip_prefix("agent-")
                .and_then(|s| s.strip_suffix(".jsonl"))
            {
                sources.push((id.to_string(), e.path()));
            }
        }
    }
    // dir is <project>/<session>/subagents; the session file is
    // <project>/<session>.jsonl.
    if let Some(session_dir) = dir.parent() {
        sources.push((
            MAIN_SESSION.to_string(),
            session_dir.with_extension("jsonl"),
        ));
    }
    sources.sort();
    for (owner, path) in sources {
        let Ok(f) = File::open(&path) else { continue };
        for line in ByteLines::new(BufReader::new(f)) {
            let Ok(line) = line else { break };
            if !line.windows(10).any(|w| w == b"\"tool_use\"") {
                continue;
            }
            let Ok(cl) = serde_json::from_slice::<ContentLine>(&line) else {
                continue;
            };
            if cl.kind.as_deref() != Some("assistant") {
                continue;
            }
            for t in cl.tool_use_ids() {
                index.entry(t.to_string()).or_insert_with(|| owner.clone());
            }
        }
    }
    index
}

/// The text of the first `user` message in a transcript.
pub fn first_prompt(path: &Path) -> Option<String> {
    let f = File::open(path).ok()?;
    for line in ByteLines::new(BufReader::new(f)).take(PROMPT_SEARCH_LINES) {
        let Ok(line) = line else { return None };
        let Ok(cl) = serde_json::from_slice::<ContentLine>(&line) else {
            continue;
        };
        if cl.kind.as_deref() == Some("user") {
            return cl.text();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_rule_matches_review_openings_and_try_to_break() {
        assert!(prompt_is_review("  Review the diff"));
        assert!(prompt_is_review("Adversarial pass over ..."));
        assert!(prompt_is_review("Read this and try to break it"));
        assert!(!prompt_is_review("Please review the diff"));
        assert!(!prompt_is_review("Summarize the logs"));
    }

    #[test]
    fn default_pattern_matches_review_descriptions() {
        let c = Classifier::new(DEFAULT_REVIEW_PATTERN).unwrap();
        for d in [
            "Adversarial review of parser",
            "Re-review fix",
            "Verify claims",
            "fact-check README",
            "Audit unsafe blocks",
        ] {
            assert!(c.description_matches(d), "{d}");
        }
        assert!(!c.description_matches("Find call sites of the helper"));
    }
}
