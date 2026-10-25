//! Aggregating records into rows and rendering them.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use jiff::{Timestamp, tz::TimeZone};
use serde::Serialize;

use crate::classify::{AgentClass, AgentKey, Bucket, ClassifyStats, ParentLink, Reason};
use crate::price::{ClassCost, Pricing};
use crate::scan::{Record, ScanStats, TranscriptFile, Window};
use crate::transcript::{Tokens, sanitize};

pub const CAVEAT: &str = "Buckets are assigned per transcript file. The main session's own turns \
that read and answer review findings count as main, not review; turn-level classification is not \
implemented.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupBy {
    Bucket,
    Project,
    /// The git repository holding the record's cwd, named from its remote.
    Repo,
    Session,
    Agent,
    Model,
}

/// Calendar period for `--per`, in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Period {
    Day,
    /// ISO 8601 week, Monday to Sunday.
    Week,
    Month,
}

impl Period {
    /// Label of the period holding `ts`: `2026-10-24`, `2026-W43` or
    /// `2026-10`. Labels sort in time order.
    pub fn label(self, ts: Timestamp) -> String {
        let d = ts.to_zoned(TimeZone::UTC).date();
        match self {
            Period::Day => d.to_string(),
            Period::Week => {
                let w = d.iso_week_date();
                format!("{:04}-W{:02}", w.year(), w.week())
            }
            Period::Month => format!("{:04}-{:02}", d.year(), d.month()),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Period::Day => "day",
            Period::Week => "week",
            Period::Month => "month",
        }
    }
}

/// Cost of one row in one period.
#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct PeriodCost {
    pub cost: f64,
    pub calls: u64,
    pub unpriced_calls: u64,
}

impl PeriodCost {
    fn from_row(r: &Row) -> Self {
        Self {
            cost: r.cost,
            calls: r.calls,
            unpriced_calls: r.unpriced_calls,
        }
    }
}

/// Tokens and API calls for one model.
#[derive(Debug, Default, Clone, Copy)]
struct Usage {
    tokens: Tokens,
    calls: u64,
}

/// Per-model usage, split by bucket.
#[derive(Debug, Default, Clone)]
struct Acc {
    by: HashMap<(Bucket, String), Usage>,
}

impl Acc {
    fn add(&mut self, bucket: Bucket, model: &str, tokens: &Tokens) {
        let u = self.by.entry((bucket, model.to_string())).or_default();
        u.tokens.add(tokens);
        u.calls += 1;
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct BucketCost {
    pub main: f64,
    pub review: f64,
    pub other_sub: f64,
}

impl BucketCost {
    fn get_mut(&mut self, b: Bucket) -> &mut f64 {
        match b {
            Bucket::Main => &mut self.main,
            Bucket::Review => &mut self.review,
            Bucket::OtherSub => &mut self.other_sub,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub key: String,
    /// Fraction of total priced cost, 0..=1.
    pub share: f64,
    /// Priced cost in `Report::unit`.
    pub cost: f64,
    pub cost_by_class: ClassCost,
    pub cost_by_bucket: BucketCost,
    /// Deduplicated API responses, priced or not.
    pub calls: u64,
    pub unpriced_calls: u64,
    /// Tokens by class, priced or not.
    pub tokens: Tokens,
    /// Keyed by period label. Present on `rows` with `--per`, holding only
    /// periods in which the row has calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_period: Option<BTreeMap<String, PeriodCost>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentRow {
    pub session: String,
    pub id: String,
    pub bucket: Bucket,
    pub reason: Reason,
    pub depth: Option<u32>,
    pub parent: Option<String>,
    pub parent_link: ParentLink,
    pub agent_type: Option<String>,
    /// Sanitized and truncated.
    pub description: Option<String>,
    pub calls: u64,
    pub unpriced_calls: u64,
    pub cost: f64,
    pub share: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct WindowOut {
    pub since: Option<String>,
    pub until: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub profiles: Vec<String>,
    pub window: WindowOut,
    pub group_by: GroupBy,
    pub per: Option<Period>,
    /// Labels of the periods with records, in time order; empty without
    /// `--per`.
    pub periods: Vec<String>,
    /// All records per period, including rows cut by `--top`. Present with
    /// `--per`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period_totals: Option<BTreeMap<String, PeriodCost>>,
    /// `input-equivalents` or `usd`.
    pub unit: &'static str,
    pub total_cost: f64,
    pub total_calls: u64,
    pub buckets: Vec<Row>,
    pub rows: Vec<Row>,
    pub rows_omitted: usize,
    pub rows_omitted_share: f64,
    pub models: Vec<Row>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<AgentRow>>,
    pub scan: ScanStats,
    pub classify: ClassifyStats,
    pub warnings: Vec<String>,
    pub caveat: &'static str,
}

pub struct Inputs<'a> {
    pub profiles: Vec<String>,
    pub window: Window,
    pub group_by: GroupBy,
    pub per: Option<Period>,
    pub top: Option<usize>,
    pub list_agents: bool,
    pub pricing: &'a Pricing,
    pub files: &'a [TranscriptFile],
    pub records: &'a [Record],
    /// Bucket of each agent file, keyed as in [`AgentKey`].
    pub agents: &'a HashMap<AgentKey, AgentClass>,
    /// `--by repo` key of each record `cwd`; see [`crate::repo::key`].
    pub repos: &'a HashMap<String, String>,
    pub scan: ScanStats,
    pub classify: ClassifyStats,
}

const UNKNOWN_MODEL: &str = "unknown";
const MAIN_SESSION_KEY: &str = "(main session)";
const NO_CWD_KEY: &str = "(no cwd)";

pub fn agent_key(f: &TranscriptFile) -> Option<AgentKey> {
    let id = f.agent.as_ref()?;
    Some((f.path.parent()?.to_path_buf(), id.clone()))
}

pub fn build(i: Inputs<'_>) -> Report {
    let bucket_of = |f: &TranscriptFile| -> Bucket {
        match agent_key(f) {
            None => Bucket::Main,
            Some(k) => i.agents.get(&k).map_or(Bucket::OtherSub, |a| a.bucket),
        }
    };

    let mut groups: HashMap<String, Acc> = HashMap::new();
    let mut buckets: HashMap<String, Acc> = HashMap::new();
    let mut models: HashMap<String, Acc> = HashMap::new();
    let mut per_agent: HashMap<AgentKey, Acc> = HashMap::new();
    let mut per_period: HashMap<String, BTreeMap<String, Acc>> = HashMap::new();
    let mut period_totals: BTreeMap<String, Acc> = BTreeMap::new();
    for r in i.records {
        let f = &i.files[r.file];
        let bucket = bucket_of(f);
        let model = r.model.as_deref().unwrap_or(UNKNOWN_MODEL);
        // Keys are sanitized before grouping, so strings that print the
        // same share a row.
        let key = match i.group_by {
            GroupBy::Bucket => bucket.name().to_string(),
            GroupBy::Project => sanitize(r.cwd.as_deref().unwrap_or(&f.project_dir)),
            GroupBy::Repo => match r.cwd.as_deref() {
                Some(c) => sanitize(i.repos.get(c).map_or(c, String::as_str)),
                None => NO_CWD_KEY.to_string(),
            },
            GroupBy::Session => sanitize(r.session_id.as_deref().unwrap_or(&f.session)),
            GroupBy::Model => sanitize(model),
            GroupBy::Agent => match agent_key(f) {
                None => MAIN_SESSION_KEY.to_string(),
                Some(k) => match i.agents.get(&k).and_then(|a| a.description.as_deref()) {
                    Some(d) if sanitize(d) == MAIN_SESSION_KEY => {
                        format!("{MAIN_SESSION_KEY} [agent]")
                    }
                    Some(d) => sanitize(d),
                    None => sanitize(&format!("(no description) agent-{}", k.1)),
                },
            },
        };
        // `scan` drops records without a timestamp, so every record lands in
        // a period.
        if let (Some(per), Some(ts)) = (i.per, r.ts) {
            let label = per.label(ts);
            per_period
                .entry(key.clone())
                .or_default()
                .entry(label.clone())
                .or_default()
                .add(bucket, model, &r.tokens);
            period_totals
                .entry(label)
                .or_default()
                .add(bucket, model, &r.tokens);
        }
        groups.entry(key).or_default().add(bucket, model, &r.tokens);
        buckets
            .entry(bucket.name().to_string())
            .or_default()
            .add(bucket, model, &r.tokens);
        models
            .entry(sanitize(model))
            .or_default()
            .add(bucket, model, &r.tokens);
        if let Some(k) = agent_key(f) {
            per_agent
                .entry(k)
                .or_default()
                .add(bucket, model, &r.tokens);
        }
    }

    let mut bucket_rows = rows(i.pricing, buckets);
    // fold, not sum: an empty f64 sum is -0.0.
    let total_cost = bucket_rows.iter().fold(0.0, |a, r| a + r.cost);
    let total_calls: u64 = bucket_rows.iter().map(|r| r.calls).sum();
    // Always list all three buckets, in a fixed order.
    for b in Bucket::ALL {
        if !bucket_rows.iter().any(|r| r.key == b.name()) {
            bucket_rows.push(empty_row(b.name()));
        }
    }
    bucket_rows.sort_by_key(|r| Bucket::ALL.iter().position(|b| b.name() == r.key));

    let mut group_rows = if i.group_by == GroupBy::Bucket {
        bucket_rows.clone()
    } else {
        rows(i.pricing, groups)
    };
    let mut model_rows = rows(i.pricing, models);
    for r in group_rows
        .iter_mut()
        .chain(bucket_rows.iter_mut())
        .chain(model_rows.iter_mut())
    {
        r.share = share(r.cost, total_cost);
    }

    let period_costs = |accs: &BTreeMap<String, Acc>| -> BTreeMap<String, PeriodCost> {
        accs.iter()
            .map(|(p, acc)| {
                (
                    p.clone(),
                    PeriodCost::from_row(&row(i.pricing, p.clone(), acc)),
                )
            })
            .collect()
    };
    if i.per.is_some() {
        for r in &mut group_rows {
            r.by_period = Some(per_period.get(&r.key).map(period_costs).unwrap_or_default());
        }
    }
    let period_totals = i.per.map(|_| period_costs(&period_totals));

    let mut rows_omitted = 0;
    let mut rows_omitted_share = 0.0;
    if let Some(n) = i.top
        && i.group_by != GroupBy::Bucket
        && group_rows.len() > n
    {
        let rest = group_rows.split_off(n);
        rows_omitted = rest.len();
        rows_omitted_share = rest.iter().map(|r| r.share).sum();
    }

    let agents = i.list_agents.then(|| {
        let mut out: Vec<AgentRow> = per_agent
            .into_iter()
            .map(|(k, acc)| {
                let class = i.agents.get(&k);
                let mut row = row(i.pricing, String::new(), &acc);
                row.share = share(row.cost, total_cost);
                let session =
                    k.0.parent()
                        .and_then(|p| p.file_name())
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                AgentRow {
                    session: sanitize(&session),
                    id: sanitize(&k.1),
                    bucket: class.map_or(Bucket::OtherSub, |c| c.bucket),
                    reason: class.map_or(Reason::NoMatch, |c| c.reason),
                    depth: class.and_then(|c| c.depth),
                    parent: class.and_then(|c| c.parent.as_deref().map(sanitize)),
                    parent_link: class.map_or(ParentLink::None, |c| c.parent_link),
                    agent_type: class.and_then(|c| c.agent_type.as_deref().map(sanitize)),
                    description: class.and_then(|c| c.description.as_deref().map(sanitize)),
                    calls: row.calls,
                    unpriced_calls: row.unpriced_calls,
                    cost: row.cost,
                    share: row.share,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            a.bucket
                .cmp(&b.bucket)
                .then(b.cost.total_cmp(&a.cost))
                .then(a.id.cmp(&b.id))
        });
        out
    });

    let warnings = warnings(i.pricing, &model_rows, &i.scan, &i.classify);
    Report {
        profiles: i.profiles,
        window: WindowOut {
            since: i.window.since.map(|t| t.to_string()),
            until: i.window.until.map(|t| t.to_string()),
        },
        group_by: i.group_by,
        per: i.per,
        periods: period_totals
            .iter()
            .flat_map(|t| t.keys().cloned())
            .collect(),
        period_totals,
        unit: i.pricing.unit(),
        total_cost,
        total_calls,
        buckets: bucket_rows,
        rows: group_rows,
        rows_omitted,
        rows_omitted_share,
        models: model_rows,
        agents,
        scan: i.scan,
        classify: i.classify,
        warnings,
        caveat: CAVEAT,
    }
}

fn share(cost: f64, total: f64) -> f64 {
    if total > 0.0 { cost / total } else { 0.0 }
}

fn empty_row(key: &str) -> Row {
    Row {
        key: key.to_string(),
        share: 0.0,
        cost: 0.0,
        cost_by_class: ClassCost::default(),
        cost_by_bucket: BucketCost::default(),
        calls: 0,
        unpriced_calls: 0,
        tokens: Tokens::default(),
        by_period: None,
    }
}

fn row(pricing: &Pricing, key: String, acc: &Acc) -> Row {
    let mut r = empty_row(&key);
    for ((bucket, model), u) in &acc.by {
        r.calls += u.calls;
        r.tokens.add(&u.tokens);
        match pricing.cost(model, &u.tokens) {
            Some(c) => {
                r.cost_by_class.add(&c);
                *r.cost_by_bucket.get_mut(*bucket) += c.total();
            }
            None => r.unpriced_calls += u.calls,
        }
    }
    r.cost = r.cost_by_class.total();
    r
}

/// Rows sorted by cost, then calls, then key.
fn rows(pricing: &Pricing, groups: HashMap<String, Acc>) -> Vec<Row> {
    let mut out: Vec<Row> = groups
        .into_iter()
        .map(|(k, acc)| row(pricing, k, &acc))
        .collect();
    out.sort_by(|a, b| {
        b.cost
            .total_cmp(&a.cost)
            .then(b.calls.cmp(&a.calls))
            .then(a.key.cmp(&b.key))
    });
    out
}

fn warnings(
    pricing: &Pricing,
    models: &[Row],
    scan: &ScanStats,
    classify: &ClassifyStats,
) -> Vec<String> {
    let mut w = Vec::new();
    let calls: u64 = models.iter().map(|m| m.calls).sum();
    match pricing {
        Pricing::Relative if models.len() > 1 => {
            let list: Vec<String> = models
                .iter()
                .map(|m| format!("{} {:.1}%", m.key, pct(m.calls, calls)))
                .collect();
            w.push(format!(
                "{} models appear (share of calls: {}). Relative shares assume equal per-token \
                 prices across models; use --prices for a per-model estimate.",
                models.len(),
                list.join(", ")
            ));
        }
        Pricing::Dollars(_) => {
            let unpriced: Vec<String> = models
                .iter()
                .filter(|m| m.unpriced_calls > 0)
                .map(|m| format!("{} ({} calls)", m.key, m.unpriced_calls))
                .collect();
            if !unpriced.is_empty() {
                w.push(format!(
                    "no price for {}; excluded from dollar totals and shares.",
                    unpriced.join(", ")
                ));
            }
        }
        _ => {}
    }
    if scan.nonstandard_speed > 0 {
        w.push(format!(
            "{} responses have a usage.speed other than \"standard\"; they are priced at standard \
             rates.",
            scan.nonstandard_speed
        ));
    }
    if scan.sidechain_mismatch > 0 {
        w.push(format!(
            "{} responses have an isSidechain value that disagrees with their file's location; \
             they are bucketed by location.",
            scan.sidechain_mismatch
        ));
    }
    if scan.missing.cache_creation_split > 0 {
        w.push(format!(
            "{} responses lack a 5m/1h cache-write split; their writes are priced as 1h in main \
             sessions and 5m in subagents.",
            scan.missing.cache_creation_split
        ));
    }
    if classify.parent_unresolved > 0 {
        w.push(format!(
            "{} depth-2 agents have no resolvable parent and are classified on their own \
             description and prompt.",
            classify.parent_unresolved
        ));
    }
    w
}

fn pct(n: u64, d: u64) -> f64 {
    if d == 0 {
        0.0
    } else {
        100.0 * n as f64 / d as f64
    }
}

fn fmt_cost(unit: &str, v: f64) -> String {
    if unit == "usd" {
        return format!("${}", group_digits(&format!("{v:.2}")));
    }
    if v >= 1e9 {
        format!("{:.2}G", v / 1e9)
    } else if v >= 1e6 {
        format!("{:.1}M", v / 1e6)
    } else if v >= 1e3 {
        format!("{:.1}k", v / 1e3)
    } else {
        format!("{v:.0}")
    }
}

fn group_digits(s: &str) -> String {
    let (int, frac) = s.split_once('.').map_or((s, None), |(a, b)| (a, Some(b)));
    let mut out = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if let Some(f) = frac {
        out.push('.');
        out.push_str(f);
    }
    out
}

/// A cost cell: `unpriced` when no call was priced, a trailing `*` when
/// some were not.
fn cost_cell(unit: &str, cost: f64, calls: u64, unpriced: u64) -> String {
    if calls > 0 && unpriced == calls {
        "unpriced".to_string()
    } else if unpriced > 0 {
        format!("{}*", fmt_cost(unit, cost))
    } else {
        fmt_cost(unit, cost)
    }
}

fn fmt_pct(part: f64, whole: f64) -> String {
    format!("{:.1}%", 100.0 * share(part, whole))
}

/// A column-aligned text table.
struct Table {
    rows: Vec<Vec<String>>,
    /// Per column: right-aligned if true.
    right: Vec<bool>,
}

impl Table {
    fn render(&self, out: &mut String) {
        let width: Vec<usize> = (0..self.right.len())
            .map(|c| {
                self.rows
                    .iter()
                    .map(|r| r.get(c).map_or(0, |s| s.chars().count()))
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        for r in &self.rows {
            let mut line = String::new();
            for (c, cell) in r.iter().enumerate() {
                if c > 0 {
                    line.push_str("  ");
                }
                if self.right[c] {
                    let _ = write!(line, "{cell:>w$}", w = width[c]);
                } else {
                    let _ = write!(line, "{cell:<w$}", w = width[c]);
                }
            }
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
}

pub fn render(r: &Report) -> String {
    let mut out = String::new();
    let cost_col = if r.unit == "usd" { "USD" } else { "INPUT-EQ" };
    let first = match r.group_by {
        GroupBy::Bucket => "BUCKET",
        GroupBy::Project => "PROJECT",
        GroupBy::Repo => "REPO",
        GroupBy::Session => "SESSION",
        GroupBy::Agent => "AGENT",
        GroupBy::Model => "MODEL",
    };
    if r.per.is_some() {
        render_periods(&mut out, r, first);
    } else {
        render_rows(&mut out, r, first, cost_col);
    }

    if let Some(agents) = &r.agents {
        render_agents(&mut out, agents, r.unit);
    }

    render_footer(&mut out, r);
    out
}

fn render_rows(out: &mut String, r: &Report, first: &str, cost_col: &str) {
    let by_bucket = r.group_by != GroupBy::Bucket;
    let mut header: Vec<String> = [first, "SHARE", cost_col, "CALLS"]
        .map(String::from)
        .to_vec();
    if by_bucket {
        header.extend(["MAIN", "REVIEW", "OTHER-SUB"].map(String::from));
    }
    header.extend(["CACHE-READ", "CACHE-WRITE", "OUTPUT", "INPUT"].map(String::from));
    let mut right = vec![true; header.len()];
    right[0] = false;
    let mut t = Table {
        rows: vec![header],
        right,
    };
    let mut partly_unpriced = false;
    for row in &r.rows {
        let c = &row.cost_by_class;
        let cost = cost_cell(r.unit, row.cost, row.calls, row.unpriced_calls);
        partly_unpriced |= cost.ends_with('*');
        let mut cells = vec![
            row.key.clone(),
            format!("{:.1}%", 100.0 * row.share),
            cost,
            group_digits(&row.calls.to_string()),
        ];
        if by_bucket {
            let b = &row.cost_by_bucket;
            for v in [b.main, b.review, b.other_sub] {
                cells.push(fmt_pct(v, row.cost));
            }
        }
        for v in [
            c.cache_read,
            c.cache_write_5m + c.cache_write_1h,
            c.output,
            c.input,
        ] {
            cells.push(fmt_pct(v, row.cost));
        }
        t.rows.push(cells);
    }
    t.render(out);
    if partly_unpriced {
        let _ = writeln!(out, "* excludes calls to unpriced models");
    }
    render_omitted(out, r);
    let _ = writeln!(
        out,
        "\n{}token-class columns are percentages of the row's cost.",
        if by_bucket {
            "MAIN/REVIEW/OTHER-SUB and the "
        } else {
            "The "
        }
    );
}

fn render_omitted(out: &mut String, r: &Report) {
    if r.rows_omitted > 0 {
        let _ = writeln!(
            out,
            "({} more rows, {:.1}% of cost; raise --top to show them)",
            r.rows_omitted,
            100.0 * r.rows_omitted_share
        );
    }
}

/// One row per group, one column per period, then the row total and share.
fn render_periods(out: &mut String, r: &Report, first: &str) {
    let mut header = vec![first.to_string()];
    header.extend(r.periods.iter().cloned());
    header.extend(["TOTAL", "SHARE"].map(String::from));
    let mut right = vec![true; header.len()];
    right[0] = false;
    let mut t = Table {
        rows: vec![header],
        right,
    };
    let mut partly_unpriced = false;
    let mut cell = |c: Option<&PeriodCost>| match c {
        Some(c) if c.calls > 0 => {
            let s = cost_cell(r.unit, c.cost, c.calls, c.unpriced_calls);
            partly_unpriced |= s.ends_with('*');
            s
        }
        _ => "-".to_string(),
    };
    for row in &r.rows {
        let mut cells = vec![row.key.clone()];
        let by_period = row.by_period.as_ref();
        cells.extend(
            r.periods
                .iter()
                .map(|p| cell(by_period.and_then(|b| b.get(p)))),
        );
        cells.push(cell(Some(&PeriodCost::from_row(row))));
        cells.push(format!("{:.1}%", 100.0 * row.share));
        t.rows.push(cells);
    }
    let mut cells = vec!["total".to_string()];
    let totals = r.period_totals.as_ref();
    cells.extend(
        r.periods
            .iter()
            .map(|p| cell(totals.and_then(|t| t.get(p)))),
    );
    let all: u64 = r.buckets.iter().map(|b| b.unpriced_calls).sum();
    cells.push(cell(Some(&PeriodCost {
        cost: r.total_cost,
        calls: r.total_calls,
        unpriced_calls: all,
    })));
    cells.push(fmt_pct(r.total_cost, r.total_cost));
    t.rows.push(cells);
    t.render(out);
    if partly_unpriced {
        let _ = writeln!(out, "* excludes calls to unpriced models");
    }
    render_omitted(out, r);
    let _ = writeln!(
        out,
        "\nCells are {} per {} (UTC), assigned by each response's earliest line.",
        r.unit,
        r.per.map_or("period", Period::name)
    );
}

fn render_footer(out: &mut String, r: &Report) {
    let s = &r.scan;
    let c = &r.classify;
    let mut f = String::new();
    let _ = writeln!(f, "profiles  {}", r.profiles.join(", "));
    let _ = writeln!(
        f,
        "window    {} .. {} (record timestamps, UTC, end exclusive)",
        r.window.since.as_deref().unwrap_or("start"),
        r.window.until.as_deref().unwrap_or("now")
    );
    let _ = writeln!(
        f,
        "total     {} {}, {} API calls",
        fmt_cost(r.unit, r.total_cost),
        r.unit,
        group_digits(&r.total_calls.to_string())
    );
    let _ = writeln!(
        f,
        "files     {} found, {} scanned, {} skipped by mtime, {} unreadable",
        s.files_found, s.files_scanned, s.files_skipped_by_mtime, s.files_unreadable
    );
    let _ = writeln!(
        f,
        "lines     {} read, {} unparseable (skipped), {} synthetic (skipped)",
        group_digits(&s.lines.to_string()),
        s.unparseable_lines,
        s.synthetic_lines
    );
    let _ = writeln!(
        f,
        "records   {} billable lines, {} duplicate lines removed, {} responses outside window, {} in window",
        group_digits(&s.billable_lines.to_string()),
        group_digits(&s.duplicates_removed.to_string()),
        group_digits(&s.out_of_window.to_string()),
        group_digits(&s.records.to_string())
    );
    let m = &s.missing;
    let missing: Vec<String> = [
        ("timestamp (excluded)", m.timestamp),
        ("message.id", m.message_id),
        ("message.id and requestId", m.dedup_key),
        ("model", m.model),
        ("cache_creation split", m.cache_creation_split),
        ("sessionId", m.session_id),
        ("cwd", m.cwd),
        ("isSidechain", m.is_sidechain),
    ]
    .iter()
    .filter(|(_, n)| *n > 0)
    .map(|(k, n)| format!("{k} {n}"))
    .collect();
    let _ = writeln!(
        f,
        "missing   {}",
        if missing.is_empty() {
            "no in-window record lacked a field that ccost reads".to_string()
        } else {
            missing.join(", ")
        }
    );
    let _ = writeln!(
        f,
        "agents    {} classified; meta missing {}, unparseable {}, without description {}, \
         without spawnDepth {}; depth-2 {} (parent via parentAgentId {}, via toolUseId {}, \
         spawned by main session {}, unresolved {})",
        c.agents,
        c.meta_missing,
        c.meta_unparseable,
        c.description_missing,
        c.spawn_depth_missing,
        c.depth2,
        c.parent_via_meta,
        c.parent_via_tool_use,
        c.parent_main_session,
        c.parent_unresolved
    );
    out.push('\n');
    out.push_str(&f);
    for w in &r.warnings {
        let _ = writeln!(out, "warning: {w}");
    }
    let _ = writeln!(out, "caveat: {}", r.caveat);
}

fn render_agents(out: &mut String, agents: &[AgentRow], unit: &str) {
    let mut by_bucket: BTreeMap<Bucket, Vec<&AgentRow>> = BTreeMap::new();
    for a in agents {
        by_bucket.entry(a.bucket).or_default().push(a);
    }
    let mut partly_unpriced = false;
    for (bucket, list) in by_bucket {
        let title = match bucket {
            Bucket::Review => "review agents",
            _ => "other-sub agents",
        };
        let _ = writeln!(out, "\n{title}: {}", list.len());
        let mut t = Table {
            rows: vec![
                [
                    "SHARE",
                    if unit == "usd" { "USD" } else { "INPUT-EQ" },
                    "CALLS",
                    "REASON",
                    "DEPTH",
                    "TYPE",
                    "DESCRIPTION",
                ]
                .map(String::from)
                .to_vec(),
            ],
            right: vec![true, true, true, false, true, false, false],
        };
        for a in list {
            let reason = match (a.reason, &a.parent) {
                (Reason::Parent, Some(p)) => format!("parent {p}"),
                (Reason::Description, _) => "description".into(),
                (Reason::Prompt, _) => "prompt".into(),
                (Reason::Parent, None) => "parent".into(),
                (Reason::NoMatch, _) => "-".into(),
            };
            t.rows.push(vec![
                format!("{:.2}%", 100.0 * a.share),
                {
                    let c = cost_cell(unit, a.cost, a.calls, a.unpriced_calls);
                    partly_unpriced |= c.ends_with('*');
                    c
                },
                a.calls.to_string(),
                reason,
                a.depth.map_or("-".into(), |d| d.to_string()),
                a.agent_type.clone().unwrap_or_else(|| "-".into()),
                a.description
                    .clone()
                    .unwrap_or_else(|| format!("(no description) agent-{}", a.id)),
            ]);
        }
        t.render(out);
    }
    if partly_unpriced {
        let _ = writeln!(out, "* excludes calls to unpriced models");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn period_labels_use_utc_and_iso_week_years() {
        let label = |p: Period, s: &str| p.label(s.parse().unwrap());
        for (ts, week) in [
            ("2026-12-31T12:00:00Z", "2026-W53"),
            ("2027-01-01T12:00:00Z", "2026-W53"),
            ("2027-01-03T23:59:59Z", "2026-W53"),
            ("2027-01-04T00:00:00Z", "2027-W01"),
            ("2025-12-29T00:00:00Z", "2026-W01"),
        ] {
            assert_eq!(label(Period::Week, ts), week, "{ts}");
        }
        // 23:30 at UTC-5 is 04:30 UTC the next day, in the next month.
        let ts = "2026-10-31T23:30:00-05:00";
        assert_eq!(label(Period::Day, ts), "2026-11-01");
        assert_eq!(label(Period::Month, ts), "2026-11");
    }

    #[test]
    fn group_digits_inserts_thousands_separators() {
        assert_eq!(group_digits("1234567.89"), "1,234,567.89");
        assert_eq!(group_digits("123"), "123");
        assert_eq!(group_digits("1000"), "1,000");
    }
}
