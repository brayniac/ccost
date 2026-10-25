use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Parser;
use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};
use serde::Deserialize;

use ccost::classify::DEFAULT_REVIEW_PATTERN;
use ccost::price::Pricing;
use ccost::report::{self, GroupBy, Period};
use ccost::scan::Window;

/// Estimate Claude Code spend from local session transcripts, split into the
/// main session, review subagents, and other subagents.
#[derive(Parser, Debug)]
#[command(version, about)]
struct Cli {
    /// Claude Code config directory to read. Repeat to merge several.
    /// Default: `profiles` from the config file, else ~/.claude.
    #[arg(long, value_name = "DIR")]
    profile: Vec<String>,

    /// Window start: `7d`, `12h`, `2026-10-14` (00:00 UTC), an RFC 3339
    /// timestamp, or `all`. Default: `7d`, or `all` with --per.
    #[arg(long, value_name = "WHEN")]
    since: Option<String>,

    /// Window end, exclusive. Same forms as --since; a bare date means
    /// 00:00 UTC on that date. Default: no end.
    #[arg(long, value_name = "WHEN")]
    until: Option<String>,

    /// Row grouping.
    #[arg(long, value_enum, default_value_t = GroupBy::Bucket)]
    by: GroupBy,

    /// Split each row's cost into calendar periods (UTC), one column each.
    #[arg(long, value_enum, value_name = "PERIOD")]
    per: Option<Period>,

    /// Show at most N rows (0 = all). Default 20 for groupings other than
    /// bucket.
    #[arg(long, value_name = "N")]
    top: Option<usize>,

    /// TOML file of per-model $/MTok prices. Without it, cost is in
    /// input-token-equivalents.
    #[arg(long, value_name = "FILE")]
    prices: Option<String>,

    /// Regex matched against agent descriptions to find review agents.
    #[arg(long, value_name = "REGEX")]
    review_pattern: Option<String>,

    /// Config file. Default: $XDG_CONFIG_HOME/ccost/config.toml or
    /// ~/.config/ccost/config.toml, if present.
    #[arg(long, value_name = "FILE")]
    config: Option<String>,

    /// Emit JSON instead of a table.
    #[arg(long)]
    json: bool,

    /// List every agent in the window with its bucket and the rule that
    /// placed it there.
    #[arg(long)]
    list_agents: bool,
}

/// Settings read from the config file; command-line flags override them.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// Profiles read when --profile is not given.
    profiles: Option<Vec<String>>,
    review_pattern: Option<String>,
    /// Relative paths resolve against the config file's directory.
    prices: Option<String>,
    #[serde(skip)]
    dir: Option<PathBuf>,
}

impl Config {
    fn resolve(&self, p: &str) -> PathBuf {
        let p = expand(p);
        match &self.dir {
            Some(d) if p.is_relative() => d.join(p),
            _ => p,
        }
    }
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn expand(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), home()) {
        (Some(rest), Some(h)) => h.join(rest),
        _ if p == "~" => home().unwrap_or_else(|| PathBuf::from(p)),
        _ => PathBuf::from(p),
    }
}

fn load_config(explicit: Option<&str>) -> Result<Config> {
    let (path, required) = match explicit {
        Some(p) => (expand(p), true),
        None => {
            let base = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| home().map(|h| h.join(".config")));
            match base {
                Some(b) => (b.join("ccost/config.toml"), false),
                None => return Ok(Config::default()),
            }
        }
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if !required && e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Config::default());
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut config: Config =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    config.dir = path.parent().map(Path::to_path_buf);
    Ok(config)
}

/// `--since` when not given: a week, or everything when splitting by period.
fn default_since(per: Option<Period>) -> &'static str {
    if per.is_some() { "all" } else { "7d" }
}

/// Parse a window bound relative to `now`. `None` means unbounded.
fn parse_when(s: &str, now: Timestamp) -> Result<Option<Timestamp>> {
    if s == "all" {
        return Ok(None);
    }
    for (suffix, unit) in [("d", 86_400), ("h", 3_600)] {
        if let Some(n) = s.strip_suffix(suffix).and_then(|n| n.parse::<u32>().ok()) {
            let ago = SignedDuration::from_secs(i64::from(n) * unit);
            return Ok(Some(now.checked_sub(ago)?));
        }
    }
    if let Ok(d) = s.parse::<Date>() {
        return Ok(Some(d.to_zoned(TimeZone::UTC)?.timestamp()));
    }
    match s.parse::<Timestamp>() {
        Ok(t) => Ok(Some(t)),
        Err(_) => bail!(
            "cannot parse {s:?}: expected a non-negative count of days or hours (7d, 12h), \
             a date (2026-10-14), an RFC 3339 timestamp, or all"
        ),
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = load_config(cli.config.as_deref())?;

    let now = Timestamp::now();
    let window = Window {
        since: parse_when(cli.since.as_deref().unwrap_or(default_since(cli.per)), now)
            .context("--since")?,
        until: match &cli.until {
            Some(u) => parse_when(u, now).context("--until")?,
            None => None,
        },
    };

    check_window(&window)?;

    let prices = match (cli.prices.as_deref(), &config.prices) {
        (Some(p), _) => Some(expand(p)),
        (None, Some(p)) => Some(config.resolve(p)),
        (None, None) => None,
    };
    let pricing = match prices {
        Some(p) => Pricing::load(&p)?,
        None => Pricing::Relative,
    };
    let pattern = cli
        .review_pattern
        .or(config.review_pattern.clone())
        .unwrap_or_else(|| DEFAULT_REVIEW_PATTERN.to_string());
    let top = match (cli.top, cli.by) {
        (Some(0), _) => None,
        (Some(n), _) => Some(n),
        (None, GroupBy::Bucket) => None,
        (None, _) => Some(20),
    };

    let profiles = select_profiles(&cli.profile, &config)?;
    let report = ccost::analyze(&ccost::Options {
        profiles: &profiles,
        window,
        group_by: cli.by,
        per: cli.per,
        top,
        pricing: &pricing,
        review_pattern: &pattern,
        list_agents: cli.list_agents,
    })?;

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", report::render(&report));
    }
    Ok(())
}

fn check_window(w: &Window) -> Result<()> {
    if let (Some(s), Some(u)) = (w.since, w.until)
        && u <= s
    {
        bail!("--until ({u}) must be after --since ({s})");
    }
    Ok(())
}

/// The profiles to read: --profile if given, else the config file's
/// `profiles`, else ~/.claude. Each must be a Claude Code config dir. They
/// are canonicalized, sorted and deduplicated, so one directory reached
/// through two spellings or a symlink is read once.
fn select_profiles(cli: &[String], config: &Config) -> Result<Vec<PathBuf>> {
    let given: Vec<PathBuf> = match (cli.is_empty(), &config.profiles) {
        (false, _) => cli.iter().map(|p| expand(p)).collect(),
        (true, Some(ps)) => ps.iter().map(|p| config.resolve(p)).collect(),
        (true, None) => vec![expand("~/.claude")],
    };
    if given.is_empty() {
        bail!("the config file's profiles list is empty");
    }
    let mut out = Vec::new();
    for p in given {
        check_profile(&p)?;
        out.push(std::fs::canonicalize(&p).with_context(|| format!("resolving {}", p.display()))?);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn check_profile(profile: &Path) -> Result<()> {
    if !profile.join("projects").is_dir() {
        bail!(
            "{} has no projects/ directory; is it a Claude Code config dir?",
            profile.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_when_accepts_documented_forms_and_rejects_others() {
        let now: Timestamp = "2026-10-21T12:00:00Z".parse().unwrap();
        let p = |s| parse_when(s, now).unwrap().map(|t| t.to_string());
        assert_eq!(p("7d").as_deref(), Some("2026-10-14T12:00:00Z"));
        assert_eq!(p("12h").as_deref(), Some("2026-10-21T00:00:00Z"));
        assert_eq!(p("2026-10-14").as_deref(), Some("2026-10-14T00:00:00Z"));
        assert_eq!(
            p("2026-10-14T03:00:00Z").as_deref(),
            Some("2026-10-14T03:00:00Z")
        );
        assert_eq!(p("all"), None);
        assert!(parse_when("last week", now).is_err());
        assert!(parse_when("-3d", now).is_err());
        assert!(parse_when("200000000000000d", now).is_err());
    }

    #[test]
    fn since_defaults_to_all_with_per() {
        assert_eq!(default_since(None), "7d");
        assert_eq!(default_since(Some(Period::Month)), "all");
    }

    #[test]
    #[cfg(unix)]
    fn profile_flags_override_config_and_spellings_collapse() {
        let tmp = tempfile::tempdir().unwrap();
        let mk = |name: &str| {
            let p = tmp.path().join(name);
            std::fs::create_dir_all(p.join("projects")).unwrap();
            std::fs::canonicalize(p).unwrap()
        };
        let (a, b) = (mk("a"), mk("b"));
        std::os::unix::fs::symlink(&a, tmp.path().join("a-link")).unwrap();
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let config = Config {
            profiles: Some(vec!["b".into(), "a/".into()]),
            dir: Some(tmp.path().to_path_buf()),
            ..Default::default()
        };

        // Config profiles resolve against its directory and come out sorted.
        assert_eq!(
            select_profiles(&[], &config).unwrap(),
            [a.clone(), b.clone()]
        );
        // --profile wins over the config; a symlink and a trailing slash
        // name the same directory.
        let cli = [s(&a), s(&tmp.path().join("a-link")), format!("{}/", s(&a))];
        assert_eq!(
            select_profiles(&cli, &config).unwrap(),
            std::slice::from_ref(&a)
        );

        let empty = Config {
            profiles: Some(vec![]),
            ..Default::default()
        };
        assert!(select_profiles(&[], &empty).is_err());
        assert!(select_profiles(&[s(&tmp.path().join("missing"))], &empty).is_err());
        assert!(select_profiles(&[s(&a), s(tmp.path())], &empty).is_err());
    }

    #[test]
    fn until_must_be_after_since() {
        let t = |s: &str| Some(s.parse::<Timestamp>().unwrap());
        let w = |since, until| Window { since, until };
        assert!(check_window(&w(t("2026-10-14T00:00:00Z"), t("2026-10-15T00:00:00Z"))).is_ok());
        assert!(check_window(&w(t("2026-10-14T00:00:00Z"), t("2026-10-14T00:00:00Z"))).is_err());
        assert!(check_window(&w(t("2026-10-15T00:00:00Z"), t("2026-10-14T00:00:00Z"))).is_err());
        assert!(check_window(&w(None, t("2026-10-14T00:00:00Z"))).is_ok());
    }

    #[test]
    fn config_prices_path_resolves_against_config_dir() {
        let c = Config {
            dir: Some(PathBuf::from("/etc/ccost")),
            ..Default::default()
        };
        assert_eq!(
            c.resolve("prices.toml"),
            PathBuf::from("/etc/ccost/prices.toml")
        );
        assert_eq!(c.resolve("/abs/p.toml"), PathBuf::from("/abs/p.toml"));
        assert!(c.resolve("~/p.toml").is_absolute());
    }
}
