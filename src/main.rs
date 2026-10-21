use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Parser;
use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};
use serde::Deserialize;

use ccost::classify::DEFAULT_REVIEW_PATTERN;
use ccost::price::Pricing;
use ccost::report::{self, GroupBy};
use ccost::scan::Window;

/// Estimate Claude Code spend from local session transcripts, split into the
/// main session, review subagents, and other subagents.
#[derive(Parser, Debug)]
#[command(version, about)]
struct Cli {
    /// Claude Code config directory to read.
    #[arg(long, value_name = "DIR", default_value = "~/.claude")]
    profile: String,

    /// Window start: `7d`, `12h`, `2026-10-14` (00:00 UTC), an RFC 3339
    /// timestamp, or `all`.
    #[arg(long, value_name = "WHEN", default_value = "7d")]
    since: String,

    /// Window end, exclusive. Same forms as --since; a bare date means
    /// 00:00 UTC on that date. Default: no end.
    #[arg(long, value_name = "WHEN")]
    until: Option<String>,

    /// Row grouping.
    #[arg(long, value_enum, default_value_t = GroupBy::Bucket)]
    by: GroupBy,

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
        since: parse_when(&cli.since, now).context("--since")?,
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
        .or(config.review_pattern)
        .unwrap_or_else(|| DEFAULT_REVIEW_PATTERN.to_string());
    let top = match (cli.top, cli.by) {
        (Some(0), _) => None,
        (Some(n), _) => Some(n),
        (None, GroupBy::Bucket) => None,
        (None, _) => Some(20),
    };

    let profile = expand(&cli.profile);
    check_profile(&profile)?;
    let report = ccost::analyze(&ccost::Options {
        profile: &profile,
        window,
        group_by: cli.by,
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
