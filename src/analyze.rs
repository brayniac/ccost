use std::collections::HashSet;
use std::path::Path;

use crate::Error;
use crate::classify::{AgentClassifier, Classifier};
use crate::price::Pricing;
use crate::report::{self, GroupBy, Inputs, Report};
use crate::scan::{self, Window};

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
    let mut seen = HashSet::new();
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
