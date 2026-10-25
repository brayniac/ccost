//! Finding transcript files under a profile and reading billable records
//! out of them.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};
use rayon::prelude::*;
use serde::Serialize;

use crate::Error;
use crate::transcript::{ByteLines, Line, Origin, Tokens};

/// One transcript file, located by its place in the profile layout.
#[derive(Debug, Clone)]
pub struct TranscriptFile {
    pub path: PathBuf,
    /// The `projects/<sanitized-cwd>` directory name.
    pub project_dir: String,
    /// The session uuid, from the file or directory name.
    pub session: String,
    /// `Some(id)` for `subagents/agent-<id>.jsonl`.
    pub agent: Option<String>,
}

impl TranscriptFile {
    pub fn origin(&self) -> Origin {
        match self.agent {
            Some(_) => Origin::Subagent,
            None => Origin::Main,
        }
    }
}

/// List every main-session and subagent transcript under `profile`,
/// sorted by path.
pub fn discover(profile: &Path) -> Result<Vec<TranscriptFile>, Error> {
    let projects = profile.join("projects");
    let mut out = Vec::new();
    for project in read_dir(&projects)? {
        if !project.is_dir() {
            continue;
        }
        let project_dir = file_name(&project);
        for entry in read_dir(&project)? {
            let name = file_name(&entry);
            if entry.is_file() {
                if let Some(session) = name.strip_suffix(".jsonl") {
                    out.push(TranscriptFile {
                        session: session.to_string(),
                        project_dir: project_dir.clone(),
                        agent: None,
                        path: entry,
                    });
                }
                continue;
            }
            let subagents = entry.join("subagents");
            if !subagents.is_dir() {
                continue;
            }
            for agent in read_dir(&subagents)? {
                let agent_name = file_name(&agent);
                let Some(id) = agent_name
                    .strip_prefix("agent-")
                    .and_then(|s| s.strip_suffix(".jsonl"))
                else {
                    continue;
                };
                out.push(TranscriptFile {
                    session: name.clone(),
                    project_dir: project_dir.clone(),
                    agent: Some(id.to_string()),
                    path: agent,
                });
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn read_dir(dir: &Path) -> Result<Vec<PathBuf>, Error> {
    let io = |source| Error::Io {
        path: dir.to_path_buf(),
        source,
    };
    let mut v = Vec::new();
    for e in std::fs::read_dir(dir).map_err(io)? {
        v.push(e.map_err(io)?.path());
    }
    Ok(v)
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Half-open time window `[since, until)` applied to record timestamps.
#[derive(Debug, Clone, Copy, Default)]
pub struct Window {
    pub since: Option<Timestamp>,
    pub until: Option<Timestamp>,
}

impl Window {
    pub fn contains(&self, ts: Timestamp) -> bool {
        self.since.is_none_or(|s| ts >= s) && self.until.is_none_or(|u| ts < u)
    }
}

/// Bits recording which fields a record lacked.
pub mod missing {
    pub const TIMESTAMP: u8 = 1 << 0;
    pub const MESSAGE_ID: u8 = 1 << 1;
    pub const DEDUP_KEY: u8 = 1 << 2;
    pub const MODEL: u8 = 1 << 3;
    pub const CACHE_SPLIT: u8 = 1 << 4;
    pub const SESSION_ID: u8 = 1 << 5;
    pub const CWD: u8 = 1 << 6;
    pub const IS_SIDECHAIN: u8 = 1 << 7;
}

/// One deduplicated API response.
#[derive(Debug, Clone)]
pub struct Record {
    pub key: Option<String>,
    /// Earliest timestamp among the response's lines.
    pub ts: Option<Timestamp>,
    pub model: Option<String>,
    pub tokens: Tokens,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub nonstandard_speed: bool,
    /// `isSidechain` disagreed with the file's location.
    pub sidechain_mismatch: bool,
    pub missing: u8,
    /// Index into the file list passed to [`scan`].
    pub file: usize,
}

/// Counts of records that lacked each field, over in-window records.
#[derive(Debug, Default, Clone, Serialize)]
pub struct MissingCounts {
    /// Excluded: cannot be placed in the window.
    pub timestamp: u64,
    /// Deduplicated on `requestId` instead.
    pub message_id: u64,
    /// Neither `message.id` nor `requestId`: counted without deduplication.
    pub dedup_key: u64,
    /// Reported under model `unknown`.
    pub model: u64,
    /// Cache writes lacking a 5m/1h split, assigned by file origin.
    pub cache_creation_split: u64,
    pub session_id: u64,
    pub cwd: u64,
    pub is_sidechain: u64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct ScanStats {
    pub files_found: u64,
    /// Skipped because their mtime is more than [`MTIME_SLACK`] before the
    /// window start.
    pub files_skipped_by_mtime: u64,
    pub files_scanned: u64,
    pub files_unreadable: u64,
    pub lines: u64,
    pub unparseable_lines: u64,
    /// Billable lines read, before deduplication and windowing.
    pub billable_lines: u64,
    pub synthetic_lines: u64,
    /// Lines merged into an earlier line of the same response.
    pub duplicates_removed: u64,
    /// Deduplicated responses outside the window.
    pub out_of_window: u64,
    /// In-window responses kept.
    pub records: u64,
    pub sidechain_mismatch: u64,
    pub nonstandard_speed: u64,
    pub missing: MissingCounts,
}

/// Margin on the mtime skip against clock changes. A record is stamped
/// before its line is written, so a file's mtime is normally at or after
/// every record in it.
pub const MTIME_SLACK: SignedDuration = SignedDuration::from_hours(1);

#[derive(Default)]
struct FileScan {
    records: Vec<Record>,
    lines: u64,
    unparseable: u64,
    synthetic: u64,
}

/// Read every billable line of one file. Unparseable lines are counted and
/// skipped.
fn scan_file(file: &TranscriptFile, index: usize) -> io::Result<FileScan> {
    let origin = file.origin();
    let mut out = FileScan::default();
    for buf in ByteLines::new(BufReader::new(File::open(&file.path)?)) {
        let buf = buf?;
        if buf.trim_ascii().is_empty() {
            continue;
        }
        out.lines += 1;
        let line: Line = match serde_json::from_slice(&buf) {
            Ok(l) => l,
            Err(_) => {
                out.unparseable += 1;
                continue;
            }
        };
        if line.is_synthetic() {
            out.synthetic += 1;
            continue;
        }
        let Some(usage) = line.billable_usage() else {
            continue;
        };
        let (tokens, unsplit) = usage.tokens(origin);
        let mut m = 0u8;
        let ts = line.timestamp.as_deref().and_then(|s| s.parse().ok());
        if ts.is_none() {
            m |= missing::TIMESTAMP;
        }
        let message = line.message.as_ref();
        if message.and_then(|m| m.id.as_ref()).is_none() {
            m |= missing::MESSAGE_ID;
        }
        let key = line.dedup_key().map(str::to_string);
        if key.is_none() {
            m |= missing::DEDUP_KEY;
        }
        let model = message.and_then(|m| m.model.clone());
        if model.is_none() {
            m |= missing::MODEL;
        }
        if unsplit {
            m |= missing::CACHE_SPLIT;
        }
        if line.session_id.is_none() {
            m |= missing::SESSION_ID;
        }
        if line.cwd.is_none() {
            m |= missing::CWD;
        }
        let nonstandard_speed = usage.speed.as_deref().is_some_and(|s| s != "standard");
        let sidechain_mismatch = match line.is_sidechain {
            None => {
                m |= missing::IS_SIDECHAIN;
                false
            }
            Some(s) => s != (origin == Origin::Subagent),
        };
        out.records.push(Record {
            key,
            ts,
            model,
            tokens,
            session_id: line.session_id,
            cwd: line.cwd,
            nonstandard_speed,
            sidechain_mismatch,
            missing: m,
            file: index,
        });
    }
    Ok(out)
}

fn mtime_before(path: &Path, cutoff: Timestamp) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| Timestamp::try_from(t).ok())
        .is_some_and(|mtime| mtime < cutoff)
}

/// Scan `files` in parallel, deduplicate responses across all of them, and
/// keep those whose earliest line falls in `window`.
///
/// Deduplication is global so that a response copied into another file (a
/// resumed session, a fork agent) counts once. The response is attributed
/// to the file holding its earliest line; on equal timestamps, to a
/// main-session file over a subagent file, then to the file that comes first
/// in `files`. Pass `files` sorted by path, as `analyze` does, so
/// attribution does not depend on thread scheduling or profile order.
/// `sessionId` and `cwd`, and whether they were missing, come from the
/// owning line.
pub fn scan(files: &[TranscriptFile], window: Window) -> (Vec<Record>, ScanStats) {
    let cutoff = window.since.and_then(|s| s.checked_sub(MTIME_SLACK).ok());
    let results: Vec<Option<io::Result<FileScan>>> = files
        .par_iter()
        .enumerate()
        .map(|(i, f)| {
            if cutoff.is_some_and(|c| mtime_before(&f.path, c)) {
                None
            } else {
                Some(scan_file(f, i))
            }
        })
        .collect();

    let mut stats = ScanStats {
        files_found: files.len() as u64,
        ..Default::default()
    };
    let mut merged: Vec<Record> = Vec::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for r in results {
        let fs = match r {
            None => {
                stats.files_skipped_by_mtime += 1;
                continue;
            }
            Some(Err(_)) => {
                stats.files_unreadable += 1;
                continue;
            }
            Some(Ok(fs)) => fs,
        };
        stats.files_scanned += 1;
        stats.lines += fs.lines;
        stats.unparseable_lines += fs.unparseable;
        stats.synthetic_lines += fs.synthetic;
        stats.billable_lines += fs.records.len() as u64;
        for rec in fs.records {
            let Some(key) = rec.key.clone() else {
                merged.push(rec);
                continue;
            };
            match by_key.get(&key) {
                Some(&i) => {
                    stats.duplicates_removed += 1;
                    let kept = &mut merged[i];
                    kept.tokens.max_assign(&rec.tokens);
                    // Ownership goes to the earliest line; on equal
                    // timestamps, to a main-session file over a subagent
                    // file, then to the file seen first. A fork agent copies
                    // the spawning response's tool_use line with its
                    // original timestamp, and a resumed session copies
                    // lines with their original timestamps.
                    let rank = |r: &Record| (r.ts.is_none(), r.ts, files[r.file].agent.is_some());
                    let moved = rank(&rec) < rank(kept);
                    let owner_bits = missing::SESSION_ID | missing::CWD;
                    let rest = rec.missing & !missing::TIMESTAMP & !owner_bits;
                    if moved {
                        kept.ts = rec.ts;
                        kept.file = rec.file;
                        kept.session_id = rec.session_id;
                        kept.cwd = rec.cwd;
                        kept.missing = (kept.missing & !owner_bits) | (rec.missing & owner_bits);
                    }
                    kept.missing |= rest;
                    if kept.ts.is_some() {
                        kept.missing &= !missing::TIMESTAMP;
                    }
                    kept.nonstandard_speed |= rec.nonstandard_speed;
                    kept.sidechain_mismatch |= rec.sidechain_mismatch;
                }
                None => {
                    by_key.insert(key, merged.len());
                    merged.push(rec);
                }
            }
        }
    }

    let mut kept = Vec::with_capacity(merged.len());
    for rec in merged {
        let Some(ts) = rec.ts else {
            stats.missing.timestamp += 1;
            continue;
        };
        if !window.contains(ts) {
            stats.out_of_window += 1;
            continue;
        }
        let m = &mut stats.missing;
        let has = |bit| u64::from(rec.missing & bit != 0);
        m.message_id += has(missing::MESSAGE_ID);
        m.dedup_key += has(missing::DEDUP_KEY);
        m.model += has(missing::MODEL);
        m.cache_creation_split += has(missing::CACHE_SPLIT);
        m.session_id += has(missing::SESSION_ID);
        m.cwd += has(missing::CWD);
        m.is_sidechain += has(missing::IS_SIDECHAIN);
        stats.sidechain_mismatch += u64::from(rec.sidechain_mismatch);
        stats.nonstandard_speed += u64::from(rec.nonstandard_speed);
        kept.push(rec);
    }
    stats.records = kept.len() as u64;
    (kept, stats)
}
