//! Estimate Claude Code spend from local session transcripts and split it by
//! who incurred it: the main session, review subagents, and other
//! subagents.

use std::path::{Path, PathBuf};

pub mod classify;
pub mod price;
pub mod report;
pub mod scan;
pub mod transcript;

use classify::{AgentClassifier, Classifier};
use price::Pricing;
use report::{GroupBy, Inputs, Report};
use scan::Window;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{}: {source}", path.display())]
    Toml {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid review pattern: {0}")]
    Pattern(#[from] regex::Error),
}

pub struct Options<'a> {
    pub profile: &'a Path,
    pub window: Window,
    pub group_by: GroupBy,
    pub top: Option<usize>,
    pub pricing: &'a Pricing,
    pub review_pattern: &'a str,
    pub list_agents: bool,
}

/// Scan a profile and build the report.
pub fn analyze(o: &Options<'_>) -> Result<Report, Error> {
    let classifier = Classifier::new(o.review_pattern)?;
    let files = scan::discover(o.profile)?;
    let (records, scan_stats) = scan::scan(&files, o.window);

    // Classify only agents that have in-window records; parents are pulled
    // in by the classifier as needed.
    let mut ac = AgentClassifier::new(&classifier);
    let mut seen = std::collections::HashSet::new();
    for r in &records {
        if seen.insert(r.file)
            && let Some((dir, id)) = report::agent_key(&files[r.file])
        {
            ac.classify(&dir, &id);
        }
    }
    let (agents, classify_stats) = ac.into_agents();

    Ok(report::build(Inputs {
        profile: o.profile.display().to_string(),
        window: o.window,
        group_by: o.group_by,
        top: o.top,
        list_agents: o.list_agents,
        pricing: o.pricing,
        files: &files,
        records: &records,
        agents: &agents,
        scan: scan_stats,
        classify: classify_stats,
    }))
}
