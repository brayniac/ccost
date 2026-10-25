# ccost

Estimate Claude Code spend from local session transcripts and split it by
who incurred it: the main session, review subagents, and other subagents.

```
$ ccost --profile ~/.claude --since 2026-10-14
BUCKET     SHARE  INPUT-EQ   CALLS  CACHE-READ  CACHE-WRITE  OUTPUT  INPUT
main       50.6%    422.5M  10,489       69.5%        19.5%   11.0%   0.0%
review     26.7%    222.8M  10,999       57.5%        24.2%   18.2%   0.0%
other-sub  22.7%    189.8M   4,424       62.8%        27.6%    9.6%   0.0%
...
```

`ccost` reads files only. It makes no network requests and does not print
message content.

## Usage

```
ccost [--profile DIR]... [--since WHEN] [--until WHEN]
      [--by bucket|project|repo|session|agent|model] [--per day|week|month]
      [--top N]
      [--prices FILE] [--review-pattern REGEX] [--config FILE]
      [--json] [--list-agents]
```

| Flag | Default | Meaning |
|---|---|---|
| `--profile DIR` | `profiles` from the config file, else `~/.claude` | Claude Code config dir, e.g. `~/.claude-work`. Repeat to read several as one; see [Several profiles](#several-profiles). |
| `--since WHEN` | `7d`, or `all` with `--per` | Window start: `7d`, `12h`, `2026-10-14` (00:00 UTC), an RFC 3339 timestamp, or `all`. Counts must be non-negative. |
| `--until WHEN` | none | Window end, exclusive, and later than `--since`. A bare date means 00:00 UTC on that date, so `--until 2026-10-21` excludes the 21st. |
| `--by` | `bucket` | Row grouping. `project` uses the record's `cwd`; `repo` uses the git repository holding it (see [Repositories](#repositories)); `agent` groups by agent description, with main-session records under `(main session)`. |
| `--per PERIOD` | none | Split each row's cost into calendar periods in UTC: `day`, `week` (ISO 8601, Monday to Sunday) or `month`. See [Periods](#periods). |
| `--top N` | 20 | Rows shown for groupings other than `bucket`; `0` shows all. |
| `--prices FILE` | none | Per-model $/MTok table; see [Pricing](#pricing). |
| `--review-pattern REGEX` | see below | Pattern for review-agent descriptions. |
| `--config FILE` | `$XDG_CONFIG_HOME/ccost/config.toml`, else `~/.config/ccost/config.toml` | Config file; a missing default file is ignored. |
| `--json` | | Emit the report as JSON. |
| `--list-agents` | | List every agent with records in the window, its bucket, and the rule that put it there. |

Each table row shows its share of total cost, the cost, the number of
deduplicated API calls, and the share of the row's cost in each token class.
Groupings other than `bucket` also show the row's split across buckets.
Below the table are the window, file and line counts, duplicates removed,
unparseable lines, fields missing from in-window records, agent
classification counts, warnings, and the classifier caveat. `--json` emits
the same data, plus raw token counts per class.

```
$ ccost --by repo --per month --prices prices/anthropic-api.toml
REPO                                        2026-09    2026-10       TOTAL   SHARE
iopsystems/rezolus                        $1,015.59  $4,111.18   $5,126.76   46.1%
iopsystems/experiments                    $1,469.40    $966.61   $2,436.01   21.9%
...
total                                     $3,699.57  $7,421.98  $11,121.55  100.0%
```

The config file accepts three keys; command-line flags override them.
Relative `profiles` and `prices` paths resolve against the config file's
directory.

```toml
profiles = ["~/.claude", "~/.claude-work"]
review_pattern = "(?i)review|audit"
prices = "~/.config/ccost/prices.toml"
```

### Several profiles

Several profiles are read as one: their transcripts are pooled before
deduplication, so a response present in two profiles counts once, and rows
do not distinguish profiles. Every profile must contain `projects/`; one
that does not is an error. A directory named twice, by another spelling or
through a symlink, is read once. When two profiles hold the same response,
its owner is chosen by the rule in
[How records are counted](#how-records-are-counted), as within one profile,
so it does not depend on the order the profiles were given in. The footer
lists the profiles read, as canonical paths.

## Data layout

Verified against Claude Code 2.1.306. A profile is a Claude Code config dir.
Under it:

- `projects/<sanitized-cwd>/<session-uuid>.jsonl` is a main-session
  transcript, one JSON object per line.
- `projects/<sanitized-cwd>/<session-uuid>/subagents/agent-<id>.jsonl` is one
  subagent's transcript, with lines in the same shape and
  `"isSidechain": true`.
- `.../subagents/agent-<id>.meta.json` holds that agent's metadata:
  `agentType`, `description` (the Agent call's short description),
  `spawnDepth` (1 = spawned by the main session, 2 = spawned by a subagent),
  `toolUseId`, and on depth-2 agents `parentAgentId`. Fork agents
  (`agentType: fork`) copy the `tool_use` line of the main-session response
  that spawned them into their own transcript, with its original timestamp
  and a partial `output_tokens`.

Billable records are lines with `"type": "assistant"` that carry
`message.usage`, except those whose `message.model` is `<synthetic>`. The
fields read are `timestamp`, `sessionId`, `cwd`, `requestId`, `isSidechain`,
`message.id`, `message.model`, and from `message.usage`: `input_tokens`,
`output_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens`,
`cache_creation.ephemeral_5m_input_tokens`,
`cache_creation.ephemeral_1h_input_tokens` and `speed`. `usage.iterations`
repeats the same totals and is ignored.

Every field is optional. The report counts in-window records that lacked
each field. The effect of a missing field:

| Missing | Effect |
|---|---|
| `timestamp` | Record excluded; it cannot be placed in the window. |
| `message.id` | Deduplicated on `requestId` instead. |
| `message.id` and `requestId` | Counted without deduplication. |
| `message.model` | Reported as model `unknown`. |
| 5m/1h split of cache writes | Unsplit writes priced as 1h in main sessions and 5m in subagents, which is what each writes in practice. |

### How records are counted

One API response is written as several lines, one per content block, with
the same `message.id`. `ccost` merges lines by `message.id` (falling back to
`requestId`) across all files, so a response copied into another file counts
once. Resumed sessions and fork agents both copy response lines, keeping
their original timestamps. A response belongs to the file holding its
earliest line. On equal timestamps a main-session file wins over a subagent
file, so a fork's copy stays with the main session; between two files of the
same kind, the file that sorts first by path wins.

The lines of one response do not always carry the same usage. On the two
profiles tested, earlier lines carry a partial `output_tokens` (for example
2, 2, then 271) in 38% and 50% of multi-line responses. Within one file,
no other field that `ccost` reads differs between lines, except that `speed`
appears only on the final line or lines. Within one file, counts never
decrease; a copy in another file can carry zeros. `ccost` keeps the maximum
of each field. Taking the first line
instead undercounts output, by enough to move bucket shares by 3 to 4 points
on the profiles this was tested on.

A response is in the window if its earliest line's timestamp is in
`[since, until)`. File mtime is used only to skip files last written more
than an hour before `since`. A record is stamped before its line is written,
so those files cannot hold in-window records; the hour is a margin against
clock changes.

Lines that fail to parse, such as the last line of a session still being
written, are counted and skipped. This includes lines cut inside a
multi-byte character.

## Repositories

`--by repo` maps each record's `cwd` to a repository by walking up from it
to the nearest directory holding a `.git` entry. The directory need not
still exist, so a removed worktree under the repository resolves to it. A
`.git` file (a linked worktree or submodule) is followed to its git
directory, and a linked worktree's `commondir` to the repository it belongs
to, so worktrees and the main checkout share a row.

The row is named from the repository config's remotes: `upstream` if
present, else `origin`, else the remote whose name sorts first. A fork
cloned with the original as `upstream` is therefore reported under the
original. Clones whose preferred remote names the same repository share a
row; a fork clone with only `origin` gets the fork's row. Names are compared
as printed, so `O/R` and `o/r` are separate rows. The URL is shown
as `owner/repo` for GitHub and as `host/path` for other hosts, without
credentials, port or `.git` suffix.

| Case | Row |
|---|---|
| Remote found | `owner/repo` or `host/path` |
| Repository without a remote | `(local) <main checkout path>`, or the repository directory if it is bare |
| No `.git` above `cwd`, or `cwd` not absolute | `(no repo) <cwd>` |
| Record without `cwd` | `(no cwd)` |

An unreadable or malformed `.git` file is skipped, and the walk continues
upward. `ccost` reads `.git` and the config as files of at most 1 MiB and
runs no `git` process, since `cwd` comes from the transcript. It does not
follow config `include` directives, `insteadOf` rewrites, or the legacy
`[remote.<name>]` header. Everything in a remote URL up to the last `@` is
dropped, as are the port, query and fragment, so credentials are not
printed.

Keys are truncated to 80 characters before grouping, like every printed
string, so `(no repo)` and `(local)` paths that share their first 80
characters share a row.

## Periods

`--per` adds a column per calendar period, labelled `2026-10-24`, `2026-W43`
or `2026-10`, followed by the row total and share, and a `total` row over all
records including rows cut by `--top`. A response falls in the period of its
earliest line, in UTC. `-` marks a period in which the row has no calls. The
first and last columns cover only the part of their period inside the
window. With `--per`, `--json` gives each row a `by_period` map and the
report a `period_totals` map, keyed by label and holding only periods with
calls.

Claude Code deletes transcripts older than `cleanupPeriodDays` in its
`settings.json` (30 days when unset), so a monthly report covers only what is
still on disk. Raise that setting to keep a longer history.

## Classification

Each response belongs to exactly one bucket:

- `main`: it comes from a session file, not from a subagent file.
- `review`: it comes from a subagent whose meta `description` matches the
  review pattern, or whose first user message begins with "Review" or
  "Adversarial", or contains "try to break". The default pattern is
  `(?i)review|adversar|verif|re-review|fact-check|audit|try to break`.
- `other-sub`: every other subagent.

A depth-2 subagent goes in its parent's bucket, whichever bucket its own
description would give it. A review agent spawned by a non-review agent
therefore counts as `other-sub`. The parent is found from `parentAgentId` in
the meta. Without that field, `ccost` searches the sibling agent transcripts
and the main session transcript for a `tool_use` block whose id is the
agent's `toolUseId`. A match in the main session means the main session
spawned the agent; it is classified on its own description and prompt, and
the report counts it under "spawned by main session". If neither finds a
parent, the agent is classified on its own description and prompt, and the
report counts it as unresolved. An agent with `parentAgentId` but no
`spawnDepth` is treated as depth 2.

`--list-agents` prints every agent in the window, grouped by bucket, with the
reason (`description`, `prompt`, `parent <id>`, or `-` for no match), depth,
type and description. Use it to check the pattern.

Limitation: buckets are assigned per transcript file. The main session's own
turns that read and answer review findings count as `main`, not `review`.
Turn-level classification is not implemented.

Descriptions are untrusted text. Before printing, `ccost` replaces control
characters and bidirectional marks, embeddings, overrides and isolates with
spaces, and truncates to 80 characters. Project paths, session ids, agent
types and model names are treated the same way. Rows are grouped after this
step, so two strings that print the same share a row.

## Pricing

No dollar price is built in.

**Relative (default).** Each token class is weighted relative to the base
input price:

| Class | Weight |
|---|---|
| input | 1 |
| output | 5 |
| cache read | 0.1 |
| cache write, 5m | 1.25 |
| cache write, 1h | 2 |

Cost is reported in input-token-equivalents, and shares need no price table.
The shares equal dollar shares when every model in the window has these
price ratios and the same input price. Current models do not all have them:
cache reads cost 0.05x input on Claude Opus 5.5 and Sonnet 5.5, and 0.025x
on Claude Fable 5.1. When more than one model appears,
`ccost` warns that the shares assume equal per-token prices across models.

**Dollars (`--prices FILE`).** A TOML table of $/MTok for each model, keyed by
the exact `message.model` string:

```toml
[models.claude-opus-5-5]
input = 0.0          # fill in $/MTok for each class
output = 0.0
cache_read = 0.0
cache_write_5m = 0.0
cache_write_1h = 0.0
```

`prices/anthropic-api.toml` holds Claude API list prices copied from the
pricing page on the date in its header. Of its keys, `claude-opus-5-5`,
`claude-opus-5`, `claude-fable-5-1`, `claude-sonnet-5-5` and
`claude-haiku-4-5-20251001` were seen in transcripts; the others are API
model ids assumed to match `message.model`.
Check it against the page before relying on a total. It omits Claude Haiku
5.5, whose rates depend on prompt length.

All five rates are required. A model absent from the table is reported as
unpriced. Its calls and tokens still appear, but it is excluded from dollar
totals and shares, and `ccost` warns naming it. Prices are never guessed,
including for a dated variant of a listed model.

## What is not counted

- API calls that Claude Code makes without writing an assistant record, such
  as background title generation. On the profiles tested, Claude Code's own
  per-session cost records (`cost-state` lines) put these at about 0.03% of
  cost.
- Pricing modes that the record does not identify. `usage.speed` values
  other than `standard` are counted and warned about but priced at standard
  rates. Claude Code's `cost-state` lines distinguish 1M-context model
  variants (`claude-opus-5[1m]`), but `message.model` does not, so
  long-context pricing cannot be applied. The pricing page lists no
  long-context rate for any model in `prices/anthropic-api.toml`.
- API usage outside Claude Code.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
