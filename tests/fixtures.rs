//! Tests driven by the scrubbed transcript samples in `tests/fixtures/`.
//!
//! The profile holds one main session (a 3-line response, a 1-line response,
//! a `<synthetic>` entry and a truncated final line) and three agents:
//! `afc34d3511f4fbf11`, a depth-1 review; `a3499bf6fe176ffa7`, a depth-2
//! child of it whose own description does not match; and
//! `a0c53865379c1c6d5`, a depth-1 non-review. Expected values were computed
//! from the fixture files independently of this crate.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ccost::classify::{
    AgentClassifier, Bucket, Classifier, DEFAULT_REVIEW_PATTERN, ParentLink, Reason,
};
use ccost::price::Pricing;
use ccost::report::{GroupBy, Report};
use ccost::scan::{self, Window};

const SESSION: &str = "326c020d-d63a-4686-8973-836d6aef7efa";
const PARENT: &str = "afc34d3511f4fbf11";
const CHILD: &str = "a3499bf6fe176ffa7";
const OTHER: &str = "a0c53865379c1c6d5";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/profile")
}

fn subagents(profile: &Path) -> PathBuf {
    profile
        .join("projects/-work-proj")
        .join(SESSION)
        .join("subagents")
}

/// Copy the fixture profile into a temporary directory for tests that edit it.
fn copy_fixture() -> tempfile::TempDir {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let dst = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                copy(&e.path(), &dst);
            } else {
                std::fs::copy(e.path(), dst).unwrap();
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    copy(&fixture(), dir.path());
    dir
}

fn ts(s: &str) -> Option<jiff::Timestamp> {
    Some(s.parse().unwrap())
}

fn analyze(profile: &Path, window: Window, pricing: &Pricing) -> Report {
    ccost::analyze(&ccost::Options {
        profile,
        window,
        group_by: GroupBy::Bucket,
        top: None,
        pricing,
        review_pattern: DEFAULT_REVIEW_PATTERN,
        list_agents: true,
    })
    .unwrap()
}

fn bucket(r: &Report, b: Bucket) -> &ccost::report::Row {
    r.buckets.iter().find(|row| row.key == b.name()).unwrap()
}

#[test]
fn dedup_collapses_streamed_lines() {
    let files = scan::discover(&fixture()).unwrap();
    let (records, stats) = scan::scan(&files, Window::default());
    assert_eq!(stats.billable_lines, 22);
    assert_eq!(records.len(), 9);
    assert_eq!(stats.duplicates_removed, 13);

    // The main session's 3-line response counts once.
    let main_calls = records
        .iter()
        .filter(|r| files[r.file].agent.is_none())
        .count();
    assert_eq!(main_calls, 2);
}

#[test]
fn dedup_keeps_final_output_count() {
    // The child's response ptfaSjNL streams output_tokens 2, 2, 271.
    let files = scan::discover(&fixture()).unwrap();
    let (records, _) = scan::scan(&files, Window::default());
    let r = records
        .iter()
        .find(|r| r.key.as_deref().is_some_and(|k| k.ends_with("ptfaSjNL")))
        .unwrap();
    assert_eq!(r.tokens.output, 271);
    assert_eq!(r.ts, ts("2026-09-29T16:56:47.369Z"));
}

#[test]
fn window_uses_record_timestamps() {
    // The fixture files' mtimes are later than every window here, so only
    // record timestamps can exclude anything.
    let files = scan::discover(&fixture()).unwrap();
    let w = Window {
        since: ts("2026-09-28T17:05:00Z"),
        until: ts("2026-09-28T20:00:00Z"),
    };
    let (records, stats) = scan::scan(&files, w);
    let mut keys: Vec<&str> = records.iter().filter_map(|r| r.key.as_deref()).collect();
    keys.sort();
    assert_eq!(keys.len(), 3, "{keys:?}");
    assert!(keys.iter().any(|k| k.ends_with("C5C1rrs9")));
    assert!(keys.iter().any(|k| k.ends_with("6DQyqnX5")));
    assert!(keys.iter().any(|k| k.ends_with("h5VsmhwA")));
    assert_eq!(stats.out_of_window, 6);
    assert_eq!(stats.files_skipped_by_mtime, 0);

    let w = Window {
        since: ts("2026-09-29T00:00:00Z"),
        until: None,
    };
    assert_eq!(scan::scan(&files, w).0.len(), 5);
}

#[test]
fn mtime_skips_only_files_older_than_window() {
    let dir = copy_fixture();
    let main = dir
        .path()
        .join("projects/-work-proj")
        .join(format!("{SESSION}.jsonl"));
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    std::fs::File::options()
        .write(true)
        .open(&main)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let files = scan::discover(dir.path()).unwrap();
    let w = Window {
        since: ts("2026-09-01T00:00:00Z"),
        until: None,
    };
    let (records, stats) = scan::scan(&files, w);
    assert_eq!(stats.files_skipped_by_mtime, 1);
    assert_eq!(records.len(), 7);
}

#[test]
fn cache_write_split_by_bucket() {
    let r = analyze(&fixture(), Window::default(), &Pricing::Relative);
    let main = bucket(&r, Bucket::Main).tokens;
    let review = bucket(&r, Bucket::Review).tokens;
    let other = bucket(&r, Bucket::OtherSub).tokens;
    assert_eq!(
        (main.cache_write_5m, main.cache_write_1h),
        (0, 28_822 + 591)
    );
    assert_eq!(
        (review.cache_write_5m, review.cache_write_1h),
        (24_581 + 44_169 + 3_057 + 21_882 + 1_936, 0)
    );
    assert_eq!(
        (other.cache_write_5m, other.cache_write_1h),
        (40_170 + 2_584, 0)
    );

    // 5m and 1h writes carry different weights.
    let c = bucket(&r, Bucket::Main).cost_by_class;
    assert_eq!(c.cache_write_1h, 2.0 * (28_822 + 591) as f64);
    assert_eq!(c.cache_write_5m, 0.0);
}

#[test]
fn buckets_and_depth2_inheritance() {
    let r = analyze(&fixture(), Window::default(), &Pricing::Relative);
    assert_eq!(bucket(&r, Bucket::Main).calls, 2);
    assert_eq!(bucket(&r, Bucket::Review).calls, 5);
    assert_eq!(bucket(&r, Bucket::OtherSub).calls, 2);

    let agents: HashMap<&str, _> = r
        .agents
        .as_ref()
        .unwrap()
        .iter()
        .map(|a| (a.id.as_str(), a))
        .collect();
    assert_eq!(agents[PARENT].reason, Reason::Description);
    let child = agents[CHILD];
    assert_eq!(child.bucket, Bucket::Review);
    assert_eq!(child.reason, Reason::Parent);
    assert_eq!(child.parent.as_deref(), Some(PARENT));
    assert_eq!(child.parent_link, ParentLink::MetaParentId);
    assert_eq!(agents[OTHER].bucket, Bucket::OtherSub);
    assert_eq!(r.classify.depth2, 1);
}

fn edit_meta(
    profile: &Path,
    id: &str,
    f: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) {
    let path = subagents(profile).join(format!("agent-{id}.meta.json"));
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    f(v.as_object_mut().unwrap());
    std::fs::write(&path, v.to_string()).unwrap();
}

fn classify_with_stats(
    profile: &Path,
    id: &str,
) -> (ccost::classify::AgentClass, ccost::classify::ClassifyStats) {
    let c = Classifier::new(DEFAULT_REVIEW_PATTERN).unwrap();
    let mut ac = AgentClassifier::new(&c);
    let dir = subagents(profile);
    ac.classify(&dir, id);
    let (agents, stats) = ac.into_agents();
    (agents[&(dir, id.to_string())].clone(), stats)
}

fn classify(profile: &Path, id: &str) -> ccost::classify::AgentClass {
    classify_with_stats(profile, id).0
}

#[test]
fn depth2_parent_found_by_tool_use_id() {
    // A meta without parentAgentId falls back to toolUseId, which appears as
    // a tool_use block in the parent's transcript.
    let dir = copy_fixture();
    edit_meta(dir.path(), CHILD, |m| {
        m.remove("parentAgentId");
    });
    let c = classify(dir.path(), CHILD);
    assert_eq!(c.parent_link, ParentLink::ToolUseId);
    assert_eq!(c.parent.as_deref(), Some(PARENT));
    assert_eq!(c.bucket, Bucket::Review);
}

#[test]
fn depth2_without_parent_uses_own_description() {
    let dir = copy_fixture();
    edit_meta(dir.path(), CHILD, |m| {
        m.remove("parentAgentId");
        m.insert("toolUseId".into(), "toolu_not_in_any_transcript".into());
    });
    let c = classify(dir.path(), CHILD);
    assert_eq!(c.parent_link, ParentLink::Unresolved);
    assert_eq!(c.bucket, Bucket::OtherSub);
    assert_eq!(c.reason, Reason::NoMatch);
}

#[test]
fn prompt_rule_classifies_review() {
    let dir = copy_fixture();
    let path = subagents(dir.path()).join(format!("agent-{OTHER}.jsonl"));
    let text = std::fs::read_to_string(&path).unwrap();
    // The scrubbed prompt is a plain string placeholder on the first line.
    let (first, rest) = text.split_once('\n').unwrap();
    let mut v: serde_json::Value = serde_json::from_str(first).unwrap();
    assert_eq!(v["type"], "user");
    v["message"]["content"] = "Review the change below.".into();
    std::fs::write(&path, format!("{v}\n{rest}")).unwrap();

    let c = classify(dir.path(), OTHER);
    assert_eq!(c.bucket, Bucket::Review);
    assert_eq!(c.reason, Reason::Prompt);
}

#[test]
fn review_pattern_is_configurable() {
    let c = Classifier::new("(?i)benchmark").unwrap();
    let mut ac = AgentClassifier::new(&c);
    let dir = subagents(&fixture());
    assert_eq!(ac.classify(&dir, OTHER), Bucket::Review);
    assert_eq!(ac.classify(&dir, PARENT), Bucket::OtherSub);
}

#[test]
fn unknown_model_is_unpriced() {
    // Only claude-fable-5-1 is priced; the child runs on a haiku model.
    let pricing = Pricing::parse(
        r#"
        [models.claude-fable-5-1]
        input = 1.0
        output = 1.0
        cache_read = 1.0
        cache_write_5m = 1.0
        cache_write_1h = 1.0
        "#,
    )
    .unwrap();
    let r = analyze(&fixture(), Window::default(), &pricing);
    let review = bucket(&r, Bucket::Review);
    assert_eq!(review.calls, 5);
    assert_eq!(review.unpriced_calls, 2);
    // Tokens of the three priced parent responses, at $1/MTok each class.
    let priced: u64 = [
        [32, 2401, 62823, 24581],
        [2, 230, 0, 44169],
        [32, 177, 44169, 3057],
    ]
    .iter()
    .flatten()
    .sum();
    assert!((review.cost - priced as f64 / 1e6).abs() < 1e-12);
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains("no price for claude-haiku-4-5-20251001 (2 calls)")),
        "{:?}",
        r.warnings
    );
    let agents = r.agents.as_ref().unwrap();
    assert_eq!(
        agents
            .iter()
            .find(|a| a.id == CHILD)
            .unwrap()
            .unpriced_calls,
        2
    );
    let text = ccost::report::render(&r);
    let line = text
        .lines()
        .find(|l| l.contains("Find call sites"))
        .unwrap();
    assert!(line.contains("unpriced"), "{line}");
    // The unpriced child's tokens are still reported.
    assert_eq!(review.tokens.output, 2401 + 230 + 177 + 251 + 271);
}

#[test]
fn truncated_line_is_counted_and_skipped() {
    let r = analyze(&fixture(), Window::default(), &Pricing::Relative);
    assert_eq!(r.scan.unparseable_lines, 1);
    assert_eq!(r.scan.synthetic_lines, 1);
    assert_eq!(r.total_calls, 9);
}

#[test]
fn shares_sum_to_one() {
    let r = analyze(&fixture(), Window::default(), &Pricing::Relative);
    let s: f64 = r.buckets.iter().map(|b| b.share).sum();
    assert!((s - 1.0).abs() < 1e-12);
    assert!(r.warnings.iter().any(|w| w.contains("2 models appear")));
}

fn main_file(profile: &Path) -> PathBuf {
    profile
        .join("projects/-work-proj")
        .join(format!("{SESSION}.jsonl"))
}

fn agent_file(profile: &Path, id: &str) -> PathBuf {
    subagents(profile).join(format!("agent-{id}.jsonl"))
}

fn append(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[test]
fn truncated_line_with_invalid_utf8_keeps_rest_of_file() {
    // A write cut inside a multi-byte character leaves invalid UTF-8.
    let dir = copy_fixture();
    append(
        &main_file(dir.path()),
        b"\n{\"type\":\"user\",\"message\":{\"content\":\"caf\xc3",
    );
    let r = analyze(dir.path(), Window::default(), &Pricing::Relative);
    assert_eq!(r.scan.files_unreadable, 0);
    assert_eq!(r.scan.unparseable_lines, 2);
    assert_eq!(bucket(&r, Bucket::Main).calls, 2);
}

#[test]
fn copied_response_stays_with_earliest_file() {
    // A copy of a main-session line with a later timestamp and a partial
    // usage, in an agent file, which sorts before the session file.
    let dir = copy_fixture();
    let text = std::fs::read_to_string(main_file(dir.path())).unwrap();
    let line = text.lines().find(|l| l.contains("ELBt5o")).unwrap();
    let mut v: serde_json::Value = serde_json::from_str(line).unwrap();
    v["timestamp"] = "2026-09-29T00:00:00.000Z".into();
    v["isSidechain"] = true.into();
    v["message"]["usage"]["output_tokens"] = 8.into();
    append(&agent_file(dir.path(), OTHER), format!("{v}\n").as_bytes());

    let before = analyze(&fixture(), Window::default(), &Pricing::Relative);
    let after = analyze(dir.path(), Window::default(), &Pricing::Relative);
    for b in Bucket::ALL {
        assert_eq!(bucket(&after, b).calls, bucket(&before, b).calls, "{b:?}");
        assert_eq!(bucket(&after, b).tokens, bucket(&before, b).tokens, "{b:?}");
    }
}

#[test]
fn printed_strings_are_sanitized() {
    let dir = copy_fixture();
    let evil = "\u{1b}[31mred\nline\u{202e}x";
    edit_meta(dir.path(), OTHER, |m| {
        m.insert("description".into(), evil.into());
    });
    let opts = |by| ccost::Options {
        profile: dir.path(),
        window: Window::default(),
        group_by: by,
        top: None,
        pricing: &Pricing::Relative,
        review_pattern: DEFAULT_REVIEW_PATTERN,
        list_agents: true,
    };
    let r = ccost::analyze(&opts(GroupBy::Agent)).unwrap();
    let clean = "[31mred line x";
    assert!(r.rows.iter().any(|row| row.key == clean));
    let agents = r.agents.as_ref().unwrap();
    let a = agents.iter().find(|a| a.id == OTHER).unwrap();
    assert_eq!(a.description.as_deref(), Some(clean));
    let text = ccost::report::render(&r);
    assert!(!text.contains('\u{1b}') && !text.contains('\u{202e}'));
}

#[test]
fn mtime_slightly_before_window_is_still_scanned() {
    // After a clock change, a file with an mtime within MTIME_SLACK before
    // `since` may still hold in-window records.
    let dir = copy_fixture();
    let since: jiff::Timestamp = "2026-09-28T17:05:00Z".parse().unwrap();
    let mtime = since
        .checked_sub(jiff::SignedDuration::from_mins(30))
        .unwrap();
    std::fs::File::options()
        .write(true)
        .open(main_file(dir.path()))
        .unwrap()
        .set_modified(mtime.into())
        .unwrap();
    let files = scan::discover(dir.path()).unwrap();
    let (records, stats) = scan::scan(
        &files,
        Window {
            since: Some(since),
            until: None,
        },
    );
    assert_eq!(stats.files_skipped_by_mtime, 0);
    assert!(
        records
            .iter()
            .any(|r| r.key.as_deref().is_some_and(|k| k.ends_with("C5C1rrs9")))
    );
}

#[test]
fn parent_cycle_terminates() {
    let dir = copy_fixture();
    edit_meta(dir.path(), PARENT, |m| {
        m.insert("spawnDepth".into(), 2.into());
        m.insert("parentAgentId".into(), CHILD.into());
    });
    let c = classify(dir.path(), CHILD);
    // The cycle is cut at the first repeat; each agent is still classified.
    assert_eq!(c.parent.as_deref(), Some(PARENT));
    assert_eq!(classify(dir.path(), PARENT).parent.as_deref(), Some(CHILD));
}

#[test]
fn tool_use_in_main_session_means_depth_one() {
    let dir = copy_fixture();
    edit_meta(dir.path(), CHILD, |m| {
        m.remove("parentAgentId");
        m.insert("toolUseId".into(), "toolu_0189vozmtxcYZE5S3Vq93rxx".into());
    });
    let (c, stats) = classify_with_stats(dir.path(), CHILD);
    assert_eq!(stats.parent_main_session, 1);
    assert_eq!(c.parent_link, ParentLink::MainSession);
    assert_eq!(c.parent, None);
    assert_eq!(c.bucket, Bucket::OtherSub);
}

#[test]
fn empty_window_total_is_positive_zero() {
    let w = Window {
        since: ts("2030-01-01T00:00:00Z"),
        until: None,
    };
    let r = analyze(&fixture(), w, &Pricing::Relative);
    assert_eq!(r.total_calls, 0);
    assert!(r.total_cost.is_sign_positive());
    let text = ccost::report::render(&r);
    let total = text.lines().find(|l| l.starts_with("total")).unwrap();
    assert!(total.starts_with("total     0 "), "{total}");
}

#[test]
fn copied_line_with_equal_timestamp_stays_with_main_session() {
    // A fork agent copies the spawning response's tool_use line with the
    // same timestamp. Make that line the main response's only line, so the
    // copy ties the original; the agent file sorts first.
    let dir = copy_fixture();
    let main = main_file(dir.path());
    let text = std::fs::read_to_string(&main).unwrap();
    let elb: Vec<&str> = text.lines().filter(|l| l.contains("ELBt5o")).collect();
    let last = *elb.last().unwrap();
    let kept: String = text
        .split_inclusive('\n')
        .filter(|l| !l.contains("ELBt5o") || l.trim_end() == last)
        .collect();
    std::fs::write(&main, kept).unwrap();
    let mut v: serde_json::Value = serde_json::from_str(last).unwrap();
    v["isSidechain"] = true.into();
    append(&agent_file(dir.path(), OTHER), format!("{v}\n").as_bytes());

    let r = analyze(dir.path(), Window::default(), &Pricing::Relative);
    assert_eq!(bucket(&r, Bucket::Main).calls, 2);
    assert_eq!(bucket(&r, Bucket::OtherSub).calls, 2);
}

#[test]
fn parent_agent_id_without_spawn_depth_inherits() {
    let dir = copy_fixture();
    edit_meta(dir.path(), CHILD, |m| {
        m.remove("spawnDepth");
    });
    let c = classify(dir.path(), CHILD);
    assert_eq!(c.parent_link, ParentLink::MetaParentId);
    assert_eq!(c.bucket, Bucket::Review);
}

#[test]
fn agent_named_main_session_does_not_merge_with_main() {
    let dir = copy_fixture();
    edit_meta(dir.path(), OTHER, |m| {
        m.insert("description".into(), "(main session)".into());
    });
    let r = ccost::analyze(&ccost::Options {
        profile: dir.path(),
        window: Window::default(),
        group_by: GroupBy::Agent,
        top: None,
        pricing: &Pricing::Relative,
        review_pattern: DEFAULT_REVIEW_PATTERN,
        list_agents: false,
    })
    .unwrap();
    let main = r
        .rows
        .iter()
        .find(|row| row.key == "(main session)")
        .unwrap();
    assert_eq!(main.calls, 2);
    let agent = r
        .rows
        .iter()
        .find(|row| row.key == "(main session) [agent]")
        .unwrap();
    assert_eq!(agent.calls, 2);
}

#[test]
fn model_keys_are_sanitized() {
    let dir = copy_fixture();
    let path = agent_file(dir.path(), OTHER);
    let text = std::fs::read_to_string(&path).unwrap().replace(
        "\"model\":\"claude-fable-5-1\"",
        "\"model\":\"evil\\u001b[2Jmodel\"",
    );
    std::fs::write(&path, text).unwrap();
    let r = analyze(dir.path(), Window::default(), &Pricing::Relative);
    assert!(
        r.models.iter().any(|m| m.key == "evil [2Jmodel"),
        "{:?}",
        r.models.iter().map(|m| &m.key).collect::<Vec<_>>()
    );
    assert!(r.models.iter().all(|m| !m.key.contains('\u{1b}')));
}
