use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::Error;
use crate::classify::{AgentClassifier, Classifier};
use crate::price::Pricing;
use crate::report::{self, GroupBy, Inputs, Period, Report};
use crate::scan::{self, Window};

pub struct Options<'a> {
    /// Claude Code config directories, read as one: a response copied
    /// between them counts once.
    pub profiles: &'a [PathBuf],
    pub window: Window,
    pub group_by: GroupBy,
    pub per: Option<Period>,
    pub top: Option<usize>,
    pub pricing: &'a Pricing,
    pub review_pattern: &'a str,
    pub list_agents: bool,
}

/// Scan the profiles and build the report.
pub fn analyze(o: &Options<'_>) -> Result<Report, Error> {
    let classifier = Classifier::new(o.review_pattern)?;
    let mut files = Vec::new();
    for p in o.profiles {
        files.extend(scan::discover(p)?);
    }
    // Sorted across profiles, so ownership of a response copied between
    // them does not depend on the order the profiles were given in.
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files.dedup_by(|a, b| a.path == b.path);
    let (records, scan_stats) = scan::scan(&files, o.window);

    // Classify only agents that have in-window records; parents are pulled
    // in by the classifier as needed.
    let mut ac = AgentClassifier::new(&classifier);
    let mut seen = HashSet::new();
    for r in &records {
        if seen.insert(r.file)
            && let Some((dir, id)) = report::agent_key(&files[r.file])
        {
            ac.classify(&dir, &id);
        }
    }
    let (agents, classify_stats) = ac.into_agents();

    let mut repos = HashMap::new();
    if o.group_by == GroupBy::Repo {
        for cwd in records.iter().filter_map(|r| r.cwd.as_deref()) {
            if !repos.contains_key(cwd) {
                repos.insert(cwd.to_string(), crate::repo::key(cwd));
            }
        }
    }

    Ok(report::build(Inputs {
        profiles: o.profiles.iter().map(|p| p.display().to_string()).collect(),
        window: o.window,
        group_by: o.group_by,
        per: o.per,
        top: o.top,
        list_agents: o.list_agents,
        pricing: o.pricing,
        files: &files,
        records: &records,
        agents: &agents,
        repos: &repos,
        scan: scan_stats,
        classify: classify_stats,
    }))
}
