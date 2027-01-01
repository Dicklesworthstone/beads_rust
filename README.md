# br - Beads Rust

<div align="center">
  <img src="docs/assets/br_illustration.webp" alt="br - Fast, non-invasive issue tracker for git repositories" width="600">
</div>

<div align="center">

[![License: MIT](https://img.shields.io/badge/License-MIT%2BOpenAI%2FAnthropic%20Rider-blue.svg)](./LICENSE)
[![Rust](https://img.shields.io/badge/rust-nightly-orange.svg)](https://www.rust-lang.org/)
[![SQLite](https://img.shields.io/badge/storage-SQLite-green.svg)](https://www.sqlite.org/)

</div>

A Rust port of Steve Yegge's [beads](https://github.com/steveyegge/beads), frozen at the "classic" SQLite + JSONL architecture I built my Agent Flywheel tooling around.

[Quick Start](#quick-start) | [Commands](#commands) | [Configuration](#configuration) | [VCS Integration](#vcs-integration) | [FAQ](#faq)

<div align="center">
<h3>Quick Install</h3>

```bash
curl -fsSL "https://raw.githubusercontent.com/Dicklesworthstone/beads_rust/main/install.sh?$(date +%s)" | bash
```

<p><em>Works on Linux, macOS, and Windows (WSL). Auto-detects your platform and downloads the right binary.</em></p>

<p><em>Useful install flags: <code>--skip-skills</code> to skip all Claude Code / Codex skills, or <code>--with-migration-skill</code> to also install the bd-to-br-migration skill (skipped by default; only needed when moving off classic <code>bd</code>).</em></p>
</div>

---

## Why This Project Exists

I (Jeffrey Emanuel) LOVE [Steve Yegge's Beads project](https://github.com/steveyegge/beads). Discovering it and seeing how well it worked together with my [MCP Agent Mail](https://github.com/Dicklesworthstone/mcp_agent_mail) was a truly transformative moment in my development workflows and professional life. This quickly also led to [beads_viewer (bv)](https://github.com/Dicklesworthstone/beads_viewer), which added another layer of analysis to beads that gives swarms of agents the insight into what beads they should work on next to de-bottleneck the development process and increase velocity. I'm very grateful for finding beads when I did and to Steve for making it.

At this point, my [Agent Flywheel](http://agent-flywheel.com/tldr) System is built around beads operating in a specific way. As Steve continues evolving beads toward [GasTown](https://github.com/steveyegge/gastown) and beyond, our use cases have naturally diverged. The hybrid SQLite + JSONL-git architecture that I built my tooling around (and independently mirrored in MCP Agent Mail) is being replaced with approaches better suited to Steve's vision.

Rather than ask Steve to maintain a legacy mode for my niche use case, I created this Rust port that freezes the "classic beads" architecture I depend on. The command is `br` to distinguish it from the original `bd`.

**This isn't a criticism of beads**; Steve's taking it in exciting directions. It's simply that my tooling needs a stable snapshot of the architecture I built around, and maintaining my own fork is the right solution for that. Steve has given his full endorsement of this project.

---

## TL;DR

### The Problem

You need to track issues for your project, but:
- **GitHub/GitLab Issues** require internet, fragment context from code, and don't work offline
- **TODO comments** get lost, have no status tracking, and can't express dependencies
- **External tools** (Jira, Linear) add overhead, require context switching, and cost money

### The Solution

**br** is a local-first issue tracker that stores issues in SQLite with JSONL export for git-friendly collaboration. It provides dependency-aware issue tracking, machine-readable output, sync/recovery tooling, and agent-friendly workflows without leaving your repository.

```bash
br init                              # Initialize in your repo
br create "Fix login timeout" -p 1   # Create high-priority issue
br ready                             # See what's actionable
br coordination status --json        # Inspect hidden in-progress claims
br close br-abc123                   # Close when done; JSONL auto-flushes by default
br sync --flush-only                 # Optional final export check before git commit
```

### Why br?

| Feature | br | GitHub Issues | Jira | TODO comments |
|---------|-----|---------------|------|---------------|
| Works offline | **Yes** | No | No | Yes |
| Lives in repo | **Yes** | No | No | Yes |
| Tracks dependencies | **Yes** | Limited | Yes | No |
| Zero cost | **Yes** | Free tier | No | Yes |
| No account required | **Yes** | No | No | Yes |
| Machine-readable | **Yes** (`--json`) | API only | API only | No |
| Git-friendly sync | **Yes** (JSONL) | N/A | N/A | N/A |
| Non-invasive | **Yes** | N/A | N/A | Yes |
| AI agent integration | **Yes** | Limited | Limited | No |

### Companion skill

The [beads-br skill](https://jeffreys-skills.md/skills/beads-br?utm_source=github&utm_campaign=beads_rust) on Jeffrey's Skills.md teaches Claude Code, Codex and other coding
agents to track tasks, manage dependencies, find ready work and sync issues to git with br.
It needs a paid subscription; br works without it.

---

## Quick Example

```bash
# Initialize br in your project
cd my-project
br init

# Add agent instructions to AGENTS.md (creates file if needed)
br agents --add --force

# Create issues with priority (0=critical, 4=backlog)
br create "Implement user auth" --type feature --priority 1
# Created: br-7f3a2c

br create "Set up database schema" --type task --priority 1
# Created: br-e9b1d4

# Auth depends on database schema
br dep add br-7f3a2c br-e9b1d4

# See what's ready to work on (not blocked)
br ready
# br-e9b1d4  P1  task     Set up database schema

# Claim and complete work
br update br-e9b1d4 --status in_progress
br close br-e9b1d4 --reason "Schema implemented"

# Now auth is unblocked
br ready
# br-7f3a2c  P1  feature  Implement user auth

# Mutations auto-flushed JSONL by default; run an idempotent final export check
br sync --flush-only
git add .beads/ && git commit -m "Update issues"
```

---

## Design Philosophy

### 1. Non-Invasive by Default

For normal issue tracking and sync, br keeps its state in `.beads/` and leaves
git handoff to you. It never commits, pushes, pulls, installs hooks, or runs as a
background service.

Some explicit commands intentionally step outside that default storage boundary:
`br agents` edits requested agent-instruction files, `br doctor --repair` can fix
the project `.gitignore`, `br config edit/set` updates config files,
`br completions -o` writes shell completion files, `br upgrade` updates the
installed binary, and git-reporting commands such as `br changelog`, `br
orphans`, commit-activity `br stats`, and the explicitly requested bounded
`br vcs-status` diagnostic inspect git state/history. For a shared working
tree, `br sync --stage` explicitly stages selected issue and history records,
and `br sync --check` validates the staged pair or a named Git revision.

```bash
# Normal issue state lives under .beads/
ls -la .beads/
# beads.db       # SQLite database
# issues.jsonl   # Git-friendly export
# config.yaml    # Optional config
```

### 2. SQLite + JSONL Hybrid

**SQLite** for fast local queries. **JSONL** for git-friendly collaboration.

```bash
# Local: Fast queries via SQLite
br list --priority 0-1 --status open --assignee alice

# Collaboration: JSONL merges cleanly in git
git diff .beads/issues.jsonl
# +{"id":"br-abc123","title":"New feature",...}
```

### 3. Explicit Over Implicit

Successful mutating commands update SQLite and auto-flush JSONL by default.
Normal issue commands also check for changed local JSONL and import it before
running, unless `--no-auto-import` or `sync.auto_import: false` disables that
check. This includes JSONL changed by your own git pull or merge; `br` never
fetches those changes, commits, pushes, or pulls for you. Git inspection is
limited to explicitly requested reporting commands.

```bash
# Mutations auto-flush .beads/issues.jsonl by default
br close br-abc123 --reason "Done"

# Re-run export after --no-auto-flush/config changes, recovery, or as a final check
br sync --flush-only

# Import local JSONL explicitly when needed; normal issue commands check it automatically
br sync --import-only

# Merge divergent DB and JSONL edits using the saved base snapshot
br sync --merge

# Additively pull JSONL rows the database is missing (previewable, lossless)
br sync --reconcile --dry-run
br sync --reconcile
# Recover JSONL-only rows without deleting SQLite-only rows.
# Review the dry-run receipt, then bind apply to that exact plan.
plan="$(br sync --reconcile-additive --robot)"
plan_sha256="$(printf '%s\n' "$plan" | jq -r .plan_sha256)"
br sync --reconcile-additive --apply \
  --expect-plan-sha256 "$plan_sha256" --robot

# Rebuild SQLite from authoritative JSONL after recovery/corruption
br sync --import-only --rebuild

# Git operations are YOUR responsibility
git add .beads/ && git commit -m "..."
```

### 4. Agent-First Design

Every command supports `--json` for AI coding agents:

```bash
br list --json | jq '.issues[] | select(.priority <= 1)'
br ready --json          # Structured output for agents
br ready --brief --json  # Same rows, without the long free-text fields
br list --json --fields id,title,status,priority   # Same rows, only these keys
br show br-abc123 --json
br capabilities --format json
br capabilities --format json --command "create"
br robot-docs guide
```

For routine operator or agent use, prefer `RUST_LOG=error br ...` to suppress internal Rust dependency logs while preserving normal stdout/JSON output:

```bash
RUST_LOG=error br ready --json
RUST_LOG=error br sync --flush-only
```

### 5. Rich Terminal Output

Interactive terminals get enhanced visual output:

```bash
# Rich mode (default in TTY)
br list           # Formatted tables with colors
br show br-abc    # Styled panels with metadata

# Plain mode (piped or --no-color)
br list | cat     # Clean text, no ANSI codes

# JSON mode (--json on every command; some also offer --robot for automation-oriented envelopes)
br list --json    # Structured output for tools ({issues, total, limit, offset, has_more})
br ready --robot  # --robot exists on: close, reopen, defer, undefer, ready, blocked, orphans,
                  # changelog, stats/status, vcs-status, sync, scheduler, dep import,
                  # gate report/list, capacity *, coordination status
```

Output mode is auto-detected:
- **Rich**: Interactive TTY with color support
- **Plain**: Piped output, `NO_COLOR`, or `TERM=dumb`
- **JSON**: Machine-readable (`--json` flag, or `BR_OUTPUT_FORMAT=json`)
- **TOON**: Token-efficient structured output (`BR_OUTPUT_FORMAT=toon`, or `--format toon` where a command offers it)
- **Quiet**: Minimal output (`--quiet` flag)

### 6. Focused Local Scope

br has grown into a full CLI surface for local issue tracking: routing, recovery,
TOON/JSON schemas, MCP support, conformance checks, and sync safety tools are
all part of the current scope. The focus is still local-first operation, explicit
git/VCS handoff, and no background services installed behind your back.

Agent-facing output contracts have a focused verifier:

```bash
BR_AGENT_CONTRACT_USE_RCH=1 ./scripts/verify-agent-contracts.sh
```

Run it before changing schema command metadata, CLI JSON/TOON output, MCP
resources/tools/prompts, README/docs examples, or `agent_baseline/` artifacts.
With `BR_AGENT_CONTRACT_USE_RCH=1`, the script delegates each Cargo target to
`rch exec --`. The contract tests do not run git, project network calls, live
Agent Mail, MCP clients, or fixture update modes.

---

## Comparison vs Alternatives

### br vs Original beads (Go)

| Aspect | br (Rust) | beads (Go) |
|--------|-----------|------------|
| Git operations | **No automatic commits/pushes/pulls**; reporting commands can inspect git history | Auto-commit, hooks |
| Storage | SQLite + JSONL | Dolt/SQLite |
| Background daemon | **No** | Yes |
| Hook installation | **Manual** | Automatic |
| Binary size | ~26 MiB stripped executable, ~11 MiB compressed (v0.6.0, x86_64 Linux GNU; dynamically linked) | ~30+ MB |
| Scope | Local CLI, sync, recovery, and agent workflows | Feature-rich ecosystem |

**When to use br:** You want a stable, local-first issue tracker with explicit sync, dependency-aware planning, and machine-readable output.

**When to use beads:** You want advanced features like Linear/Jira sync, RPC daemon, automatic hooks.

Linux releases include GNU and musl targets. The v0.6.0 x86_64 GNU executable
is 27,772,512 bytes and its archive is 11,732,979 bytes; the musl executable is
26,657,512 bytes and its archive is 11,684,734 bytes. The musl executable is
statically linked; the GNU executable needs the system's glibc loader. Sizes
vary with the target, version, and enabled features. These figures were read
from the published v0.6.0 archives, whose `.sha256` sidecars both verified.

### br vs GitHub Issues

| Aspect | br | GitHub Issues |
|--------|-----|---------------|
| Works offline | **Yes** | No |
| Lives in repo | **Yes** | Separate |
| Dependencies | **Yes** | Workarounds |
| Custom fields | Via labels | Limited |
| Machine API | `--json` flag | REST API |
| Cost | Free | Free (limits) |

### br vs Linear/Jira

| Aspect | br | Linear/Jira |
|--------|-----|-------------|
| Setup time | 1 command | Account + config |
| Cost | Free | $8-15/user/mo |
| Works offline | **Yes** | Limited |
| Learning curve | CLI | GUI + workflows |
| Git integration | Native | Webhooks |

---

## Installation

### Quick Install (Recommended)

```bash
curl -fsSL "https://raw.githubusercontent.com/Dicklesworthstone/beads_rust/main/install.sh?$(date +%s)" | bash
```

### Homebrew (macOS and Linux)

```bash
brew install dicklesworthstone/tap/br
```

The formula installs the release binary and shell completions. Linux uses the
static musl build.

### Scoop (Windows)

```powershell
scoop bucket add dicklesworthstone https://github.com/Dicklesworthstone/scoop-bucket
scoop install dicklesworthstone/br
```

### From Source

```bash
# Requires Rust nightly
git clone https://github.com/Dicklesworthstone/beads_rust.git
cd beads_rust
cargo build --release
./target/release/br --help

# Or install globally
cargo install --path . --locked
```

### Cargo Install

Install the published release from crates.io with the pinned nightly toolchain:

```bash
rustup toolchain install nightly-2026-08-31 --profile minimal
cargo +nightly-2026-08-31 install beads_rust --locked
```

To install the development version from GitHub:

```bash
cargo +nightly-2026-08-31 install --git https://github.com/Dicklesworthstone/beads_rust.git beads_rust --locked
```

The explicit `beads_rust` package selector avoids ambiguity with the
repository's fuzz package. `--locked` makes Cargo use the dependency versions
validated against the repository's pinned nightly toolchain.

> **Note:** `cargo install` places binaries in `~/.cargo/bin/`, while the install script uses `~/.local/bin/`. If you have both in PATH, ensure the desired location has higher priority to avoid running an outdated version. Run `which br` to verify which binary is active.

### Claude Code Plugin (agent instructions)

The official `br` skill ships as a Claude Code plugin, so agents get the
workflow rules without you copying `SKILL.md` around:

```bash
/plugin marketplace add Dicklesworthstone/beads_rust
/plugin install beads@beads-rust
```

The plugin installs **agent instructions only** — it does not install the `br`
binary, so pair it with one of the install methods above. The optional
`bd-to-br-migration` skill stays opt-in and is not part of the plugin; install
it with `install.sh --with-migration-skill` if you are still migrating from
`bd`. Codex users keep using `install.sh`, which writes the same skill into
`${CODEX_HOME:-~/.codex}/skills`.

### Disable Self-Update

```bash
# Build without self-update feature
cargo build --release --no-default-features

# Or install without it
cargo +nightly-2026-08-31 install --git https://github.com/Dicklesworthstone/beads_rust.git beads_rust --locked --no-default-features
```

### Enable MCP Server Support

`br serve` is optional and is not built by the default feature set. Build with
the `mcp` feature when you want an AI agent to talk to `br` over the Model
Context Protocol instead of shelling out to CLI commands.

```bash
cargo build --release --features mcp

# Or install globally with MCP support
cargo +nightly-2026-08-31 install --git https://github.com/Dicklesworthstone/beads_rust.git beads_rust --locked --features mcp
```

Run it from an initialized beads workspace:

```bash
RUST_LOG=error br serve --actor codex
```

The server uses MCP over stdio. It is launched by an MCP client, does not listen
on a network port, and uses the same SQLite database, JSONL export path, write
locks, audit events, and sync safety model as the normal CLI. It does not run
git. Server startup and read requests observe the existing database without
initializing it or changing schema and migration metadata. In a fresh clone,
run `br sync --import-only` explicitly before starting the server. MCP requires
SQLite storage and rejects `--no-db` and equivalent configuration; ordinary
`br --no-db <command>` invocations remain available for JSONL-only work.
Use shell/JSON
commands for simple scripts; use MCP when an agent benefits from discoverable
tools, resources, prompts, and structured recovery hints. MCP clients can read
`beads://coordination/status` for the same `br.coordination.v1` stale-claim
evidence shape as `br coordination status --json`; use the CLI snapshot flags
when Agent Mail reservation or liveness evidence is required.

The MCP tool surface is `list_issues`, `show_issue`, `create_issue`,
`update_issue`, `close_issue`, `manage_dependencies`, and `project_overview`.
`create_issue` accepts an optional `status` for a single issue or each item in
`issues[]`; it defaults to `open`, as the CLI does. Projects whose workflow
requires a different initial state can pass that state explicitly, such as
`{"title":"Investigate the failure","status":"draft"}`. A configured
`workflow.entry_routes` rule also works through MCP when the request supplies
its matching label and an existing `parent`. Status vocabulary, initial
admission, provenance, and capacity are enforced by the same storage transaction
as CLI creation, and each successful result reports the actual created status.

The resource surface is `beads://project/info`, `beads://issue/{id}`,
`beads://schema`, `beads://labels`, `beads://issues/ready`,
`beads://issues/blocked`, `beads://issues/in_progress`,
`beads://coordination/status`, `beads://issues/deferred`,
`beads://issues/bottlenecks`, `beads://graph/health`, and
`beads://events/recent`.

### Verify Installation

```bash
br --version
# br 0.7.6
```

### Verify Release Signatures

Release archives from v0.4.1 onward ship a `.minisig` sidecar signed with
the current `br` release key (minisign key ID `36B847D11BA5A0D0`):

```bash
minisign -Vm br-<version>-<platform>.tar.gz \
  -P 'RWTQoKUb0Ue4NsqTpPWnABCrIU0+m25zsMlbv6UcRClQ7jmRP3A7NmTB'
```

Every asset also has a mandatory `.sha256` sidecar, which the install
script verifies automatically.

> **Key history:** v0.4.0 used the one-release key
> `RWS7nGFfBYC+MWeZLEaowkjNi77w5FEOk49fEhX2jZ6gpd9uQ4vzVIrF` (key ID
> `31BE80055F619CBB`). v0.4.1 moved to the recoverable DSR key shown above,
> but its release documentation did not record that rotation. From v0.5.1,
> the current key is installed in the DSR release path and verified before
> upload. Releases before v0.4.0 either shipped no
> `.minisig` or used an unrecoverable CI-era key; treat those signatures as
> unverifiable (see GitHub #411).

---

## Quick Start

### 1. Initialize in Your Project

```bash
cd my-project
br init
# Initialized beads workspace in .beads/
```

For automation, `br init --json` returns an initialization receipt with the
resolved workspace and database paths, the stored prefix, and each file's
outcome (`created`, `updated`, or `existing`). `br schema all --format json`
includes its `InitResult` schema.

### 2. Create Your First Issue

```bash
br create "Fix login timeout bug" \
  --type bug \
  --priority 1 \
  --description "Users report login times out after 30 seconds"
# Created: br-a1b2c3
```

### 3. Add Labels

```bash
br label add br-a1b2c3 backend auth
```

### 4. Check Ready Work

```bash
br ready
# Shows issues that are open, not blocked, not deferred
```

### 5. Claim and Work

```bash
br update br-a1b2c3 --status in_progress --assignee "$(git config user.email)"
```

### 6. Close When Done

```bash
br close br-a1b2c3 --reason "Increased timeout to 60s, added retry logic"
```

### 7. Sync to Git

```bash
br sync --flush-only        # Idempotent final JSONL export check
git add .beads/             # Stage changes
git commit -m "Fix: login timeout (br-a1b2c3)"
```

When several sessions share the same working tree, stage the issues for one
commit by their exact IDs. The flush makes every session's changes available in
the working exports. The staging command takes only the named issues and their
history from those exports. It preserves the other issues already in the index.

```bash
br sync --flush-only
br sync --stage br-a1b2c3 br-d4e5f6
br sync --check
git diff --cached --stat
git commit -m "Fix login timeout and add retry coverage"
```

Commit the reviewed index directly. Running `git add .beads/` or `git commit -a`
after selective staging would pick up other sessions' working changes again.

---

## Commands

### Issue Lifecycle

| Command | Description | Example |
|---------|-------------|---------|
| `init` | Initialize workspace | `br init` |
| `create` | Create issue | `br create "Title" -p 1 --type bug` |
| `q` | Quick capture (ID only) | `br q "Fix typo"` |
| `show` | Show issue details | `br show br-abc123` |
| `update` | Update issue | `br update br-abc123 --priority 0` |
| `close` | Close issue | `br close br-abc123 --reason "Done"` |
| `reopen` | Reopen closed issue | `br reopen br-abc123` |
| `delete` | Delete issue (tombstone) | `br delete br-abc123` |
| `defer` | Schedule issue for later | `br defer br-abc123 --until tomorrow` |
| `undefer` | Make deferred issue ready again | `br undefer br-abc123` |

### Querying

| Command | Description | Example |
|---------|-------------|---------|
| `list` | List issues | `br list --status open --priority 0-1` |
| `list --tree` | Group children under their parents with tree connectors | `br list --tree` |
| `list --fields` | Select which keys appear in each JSON/TOON row (columns only, never rows) | `br list --json --fields id,title,priority` |
| `ready` | Actionable work | `br ready` |
| `ready --brief` | Actionable work without long free-text fields (for agents selecting work) | `br ready --brief --json` |
| `blocked` | Blocked issues | `br blocked --json \| jq '.issues[]'` |
| `search` | Full-text search | `br search "authentication"` |
| `stale` | Stale issues | `br stale --days 30` |
| `coordination status` | Hidden in-progress claim diagnosis | `br coordination status --json` |
| `count` | Count with grouping | `br count --by status` |
| `query save` | Save the current filter set under a name | `br query save mine --status open --assignee alice` |
| `query run` | Run a saved query (extra filters override the saved ones) | `br query run mine --priority 0-1` |
| `query list` / `query delete` | List or delete saved queries | `br query delete mine` |

### Dependencies

| Command | Description | Example |
|---------|-------------|---------|
| `dep add` | Add dependency | `br dep add br-child br-parent` |
| `dep import` | Bulk import dependency JSONL | `br dep import edges.jsonl --robot` |
| `dep remove` | Remove one dependency type | `br dep remove br-child br-parent --type blocks` |
| `dep list` | List dependencies | `br dep list br-abc123` |
| `dep tree` | Dependency tree | `br dep tree br-abc123` |
| `dep cycles` | Find cycles | `br dep cycles` |

Different relationship types can connect the same two issues. Removing a
dependency without `--type` succeeds only when that pair has a single type;
otherwise specify the type to preserve the other relationships.

Existing trackers need an explicit `br doctor migrate-schema plan` and reviewed
`apply` to reach the current schema, 21. The migration supports canonical schemas
13–20 and one strictly checked legacy schema-15 layout, preserving parallel typed
edges. Databases created by **v0.7.6 declare schema 19**: their upgrade adds the
gate reporter audit fields (schema 20), portable comment revision metadata
(schema 21), and `jsonl_row_receipts` or `close_metadata.closed_by` when a
database still lacks them. `br doctor migrate-schema plan --json` reports each
addition under `forecast`; apply its reviewed token, or run
`br doctor migrate-schema heal`. `heal --dry-run` and `doctor --json` recognize
the same layout. Reads never perform the upgrade, and migration preserves
issues, typed dependencies, audit history, configuration, and other database-only
records without replaying JSONL.

**Replacing the executable with v0.7.6 is not a safe downgrade.** Retain the complete recovery
bundle; use the upgraded binary's receipt-bound `undo` before further writes,
or restore the complete pre-upgrade database family.
See the [migration reference](docs/CLI_REFERENCE.md#doctor) for eligibility and undo.

### Labels

| Command | Description | Example |
|---------|-------------|---------|
| `label add` | Add labels | `br label add br-abc123 backend urgent` |
| `label remove` | Remove label | `br label remove br-abc123 urgent` |
| `label list` | List issue labels | `br label list br-abc123` |
| `label list-all` | All labels in project | `br label list-all` |
| `label rename` | Rename a label on every issue that carries it | `br label rename backend platform` |

### Comments

| Command | Description | Example |
|---------|-------------|---------|
| `comments add` | Add comment | `br comments add br-abc123 "Found root cause"` |
| `comments list` | List comments | `br comments list br-abc123` |
| `comments edit` | Replace an active comment's text | `br comments edit br-abc123 7 "Corrected summary"` |
| `comments redact` | Remove text, keeping a visible marker | `br comments redact br-abc123 7` |
| `comments delete` | Logically delete, keeping a sync marker | `br comments delete br-abc123 7` |

Comment mutations preserve the original author and record the modifying actor.
They require the original author or an explicit `--force` ownership override;
`--if-revision <HEAD>` guards against a stale edit. Redacted and deleted bodies
remain empty when older comments are imported. Deletion is logical because its
marker must survive synchronization. Current-record changes do **not** erase
existing Git history or backups. See the [comment command reference](docs/CLI_REFERENCE.md#comments)
for revision checks, actor semantics, and privacy limitations.

### Planning & Reporting

| Command | Description | Example |
|---------|-------------|---------|
| `epic` | Manage epic rollups | `br epic status --eligible-only` |
| `graph` | Show what an issue unblocks (its dependents) | `br graph br-abc123` |
| `graph --dependencies` | Show what is blocking an issue | `br graph br-abc123 --dependencies` |
| `lint` | Check issues for missing template sections | `br lint --status all` |
| `orphans` | List open issues referenced in commits | `br orphans` |
| `changelog` | Generate changelog from closed issues | `br changelog --since-tag v0.1.44` |
| `history list` | List bounded local JSONL history backups | `br history list` |
| `history diff` | Diff a backup against the current JSONL | `br history diff issues.2026-09-01T12-00-00.jsonl` |
| `history restore` | Restore a backup (`--force` when issues.jsonl exists) | `br history restore issues.2026-09-01T12-00-00.jsonl --force` |
| `history prune` | Prune old backups | `br history prune --max-bytes 1073741824` |
| `status` | Alias for project statistics | `br status` |

### Agents & Tooling

| Command | Description | Example |
|---------|-------------|---------|
| `agents` | Manage AGENTS.md workflow instructions | `br agents --add --force` |
| `audit` | Record and label agent interactions | `br audit record --kind note` |
| `capabilities` | Describe machine-readable contracts and safety guarantees | `br capabilities --format json` |
| `gate report` | Record a workflow gate verdict for an issue | `br gate report br-abc123 --gate ci_green --provider ci --status pass` |
| `gate list` | Show an issue's recorded gate results | `br gate list br-abc123 --robot` |
| `capacity exempt` | Grant an audited exemption from a status capacity | `br capacity exempt br-abc123 --status blocked --provider lead --reason "hotfix"` |
| `scheduler` | Rank ready work for agent swarms with explainable evidence | `br scheduler --limit 5 --robot` |
| `serve` | Run the MCP server over stdio (binaries built with `--features mcp`) | `br serve --actor mcp` |
| `completions` | Generate shell completions | `br completions zsh` |
| `info` | Show workspace diagnostics | `br info` |
| `robot-docs` | Print concise docs for automation agents | `br robot-docs guide` |
| `schema` | Emit JSON Schemas for outputs | `br schema all --format json` |
| `vcs-status` | Explicit bounded JSONL Git visibility | `br vcs-status --json` |
| `where` | Show active `.beads` directory | `br where` |

### Sync & System

| Command | Description | Example |
|---------|-------------|---------|
| `sync` | Explicit DB ↔ JSONL modes | `br sync --flush-only` |
| `sync --stage` | Stage selected exported issues and their history | `br sync --stage br-a1b2c3 br-d4e5f6` |
| `sync --check` | Validate the staged or committed export pair | `br sync --check HEAD` |
| `sync --witness` | Read-only deterministic JSONL witness | `br sync --witness --robot` |
| `sync --reconcile-additive` | Lossless exact-ID recovery plan/apply | `br sync --reconcile-additive --robot` |
| `sync --migrate-source-repo-path` | Reconcile rows and normalize machine-specific source paths | `br sync --migrate-source-repo-path --robot` |
| `doctor` | Run diagnostics | `br doctor` |
| `doctor migrate-schema` | Plan/apply/undo an explicit receipt-bound schema upgrade | `br doctor migrate-schema plan --json` |
| `doctor health` | Cheap one-line liveness summary; exit code is the verdict | `br doctor health` |
| `doctor --selftest` | Run this binary through a full lifecycle in a throwaway workspace; prints a platform/filesystem receipt | `br doctor --selftest --json` |
| `doctor --bundle` | Write a redacted incident-evidence archive (doctor/health/sync/where captures, listings, database-family hashes, table dumps); `--include-db` / `--include-jsonl` attach payloads | `br doctor --bundle incident.tar.gz --json` |
| `doctor explain` | Expand one finding: registry entry, live observation, fixers, next commands | `br doctor explain fm-configs-unknown-keys` |
| `doctor ls` / `doctor undo` | List repair runs; restore a run's backups | `br doctor undo latest --dry-run` |
| `doctor capabilities` | Machine-readable doctor contract (detectors, fixers, exit codes) | `br doctor capabilities --format json` |
| `stats` | Project statistics | `br stats` |
| `config` | Manage config (`list`, `get`, `set`, `schema`, `delete`, `path`, `edit`) | `br config schema` |
| `upgrade` | Self-update | `br upgrade` |
| `version` | Show version | `br version` |

### Global Flags

| Flag | Description |
|------|-------------|
| `--json` | JSON output (machine-readable) |
| `--quiet` / `-q` | Suppress output |
| `--verbose` / `-v` | Increase verbosity (-vv for debug) |
| `--no-color` | Disable colored output |
| `--db <path>` | Override database path |
| `--actor <name>` | Actor name recorded in the audit trail |
| `--no-auto-flush` | Skip the automatic JSONL export after a mutation |
| `--no-auto-import` | Skip the automatic import check for a newer JSONL |
| `--allow-stale` | Bypass the stale-database freshness warning |
| `--lock-timeout <ms>` | SQLite busy / write-lock wait in milliseconds |
| `--no-db` | JSONL-only mode: never open the SQLite database |
| `--no-daemon` | Accepted for classic `bd` compatibility; br never runs a daemon |

---

## Configuration

br uses layered configuration:

1. **CLI flags** (highest priority)
2. **Environment variables**
3. **Project config**: `.beads/config.yaml`
4. **User config**: `~/.config/beads/config.yaml`
5. **Defaults** (lowest priority)

### Example Config

```yaml
# .beads/config.yaml — the keys br reads; `br config schema` prints the live list
# with types and defaults, and `br config set` warns about keys br does not read.

# Prefix for newly created issue ids (existing ids keep theirs)
issue_prefix: "proj"

# Defaults for `br create` when --priority / --type are not given
default_priority: 2        # 0-4 or P0-P4
default_type: "task"

# Force colored (true) or plain (false) output; unset means auto-detect
# display:
#   color: true

# Sync behavior (these are the defaults; set to false to opt out)
sync:
  auto_flush: true         # export issues.jsonl after each successful mutation
  auto_import: true        # import a newer issues.jsonl before commands run
  history_enabled: true    # keep bounded JSONL snapshots under .beads/.br_history

# Optional
# actor: "alice"           # audit actor when --actor is not given
# claim_exclusive: true    # refuse `br update --claim` on an issue another actor holds
# lock_timeout: 5000       # write-lock wait in milliseconds
# inherited_context:
#   enabled: true          # show ancestors' agent_context on descendant show/claim
```

### Config Commands

```bash
# Show all config
br config list

# Every key br honors, with aliases, types, defaults, and descriptions
br config schema

# Get a specific value
br config get issue_prefix

# Set a value (key=value or key value); unknown keys are written but warned about
br config set default_priority=1

# Remove a key, print the config file path, or open it in $EDITOR
br config delete default_priority
br config path
br config edit
```

### Workflow Policy (`.beads/policy.yaml`)

Workflow behavior is configured separately in `.beads/policy.yaml`. One use is
defining a **configurable ready status group**: which statuses `br ready` treats
as actionable work. By default only `open` is ready, but projects with a review
workflow can widen it so review-returned work (e.g. `rework`) resurfaces through
the same `br ready --json` entrypoint:

```yaml
# .beads/policy.yaml
workflow:
  status_groups:
    ready:
      - open
      - rework
```

- Default (when unset): `[open]` — no change for existing repos.
- Returned issues keep their real status (`{"status":"rework"}` in `--json`).
- The `defer_until` time-gate still applies to non-`deferred` members;
  `--include-deferred` additionally surfaces `deferred` work and drops the gate.
- Under `workflow.strict: true`, the ready group must be a subset of
  `workflow.statuses` or `br ready` rejects it with a clear error.
- `br ready` (text/json/toon/robot) and `br scheduler` all honor the group.

See `docs/CLI_REFERENCE.md` (the `ready` command) for full details.

The same policy file can enforce **atomic repository-level workflow capacity**.
Hard limits are checked inside the same `BEGIN IMMEDIATE` transaction that
creates an issue or changes its status, so two concurrent agents cannot both
claim the final slot:

```yaml
workflow:
  statuses: [open, in_progress, in_review, rework, closed]
  capacity:
    statuses:
      in_progress:
        hard: 3
    groups:
      active_work:
        statuses: [in_progress, in_review, rework]
        hard: 5
    admission:
      - name: drain_review_before_starting
        transitions:
          from: [open]
          to: [in_progress]
        require_below:
          statuses:
            in_review: 2
```

Individual status and named multi-status group limits allow the configured
count and reject only transitions that would exceed it. Admission thresholds
are exclusive (`count < threshold`) and can inspect a different queue before a
matching transition. Rejected multi-field updates roll back completely;
transitions that drain an already-overfull queue remain allowed. Capacity is
disabled when `workflow.capacity` is absent.

Soft thresholds admit the transition but emit actionable evidence. Human output
prints a warning; JSON and TOON preserve their legacy shape when no warning is
present and otherwise return the successful result together with a structured
`warnings` array. Multi-target `update`/`--claim`, `close`, `reopen`, `defer`,
and `undefer` operations preflight the final prospective state and commit every
status mutation for one repository in a single transaction. A capacity-neutral
swap therefore succeeds regardless of request order, while any hard-limit or
validation failure rolls back the complete repository-local batch. Each route
in a multi-repository command is an independent SQLite transaction, so an
earlier repository may already be committed if a later route fails; br does not
claim distributed atomicity across repositories.

Workflows can also require satisfied acceptance criteria and a fresh comment
for an exact transition or every transition entering a target status. This is
enabled by `required_fields` itself and does not require strict status mode:

```yaml
workflow:
  required_fields:
    in_review:
      - transition_comment
    "in_progress -> in_review":
      - acceptance_criteria
      - transition_comment
```

Pass the request-scoped comment with `br update --transition-comment`,
`br close --transition-comment`, `br defer --transition-comment`, or
`br undefer --transition-comment`; `br reopen --reason` is its transition
comment, and `br epic close-eligible --transition-comment` applies one comment
to every epic in its atomic batch. A historical comment never satisfies the
rule. The prospective acceptance-criteria value must be non-empty and contain
no unchecked markdown boxes. Any failure rolls back the status, other field
updates, comments, and every sibling mutation in the repository-local batch.

Named workflow gate verdicts are likewise bound to the issue's current status
revision and an explicit target. Use `br gate report ... --to <STATUS>` when a
gate can authorize multiple targets; the flag is optional only when the policy
has one matching target. Leaving and later re-entering review invalidates prior
passes without deleting their append-only audit history. Pre-v15 unscoped gate
rows remain visible through `br gate list` but can never authorize a transition.

Capacity counts every matching issue by default. `workflow.capacity.counting.
hierarchy` measures occupancy across `parent-child` edges instead, so an
aggregate parent and its executable child do not each consume a slot:

```yaml
workflow:
  capacity:
    counting:
      hierarchy: leaf_work   # all | leaf_work | roots | weighted
```

Under `leaf_work` an active leaf counts one and a parent with active counted
descendants counts zero, so an epic → parent → {child, child} tree consumes
two slots rather than four; the parent starts counting once its last active
descendant leaves. `roots` counts each work stream by its highest active
ancestor, and `weighted` sums explicit `counting.weights` (per issue, then
per type, then a default), where a weight of `0` is the audited way to say a
parent carries no independent execution. Only `parent-child` edges
participate — `blocks` and `related` never affect counting — and the walk
happens inside the same transaction as admission. Under `leaf_work`/`roots`,
capacity evidence reports `counting_mode` plus `aggregate_parents_excluded`.

`br show --json` also exposes a derived `rollup` for any issue with local
children (`{"status": "in_progress", "descendants": {...}}`), letting an epic
stay `open` while reporting that its subtree has started.

Audited issue-specific **capacity exemptions** let one named issue occupy one
named capacity without consuming a slot — the escape hatch for a long-lived
external blocker that legitimately stays in a limited status:

```yaml
workflow:
  statuses: [open, in_progress, blocked, closed]
  capacity:
    statuses:
      blocked:
        hard: 2                 # the limit a granted exemption lifts for one issue
    exemptions:
      providers: [operator]     # who may grant; empty disables granting
      require_expiry: true      # optional: every grant must carry an expiry
```

```bash
br capacity exempt br-abc --status blocked \
  --provider operator \
  --reason "Awaiting an external regulatory decision" \
  --expires +30d
```

Grants, renewals, revocations, and observed expirations are all recorded in an
append-only audit table. Exempt issues stay visible in queue metrics, capacity
evidence reports counted and exempt totals separately, leaving the applicable
status ends the exemption, and expired exemptions count again. See
`docs/CLI_REFERENCE.md` (the `capacity` command) for full semantics.

Optional **multi-agent admission scopes** partition capacity beyond the
repository total — per acting actor, per issue assignee, per self-reported
harness (`--harness`/`BR_HARNESS`) or session (`BR_SESSION`), or per
subtree root over parent-child edges:

```yaml
workflow:
  capacity:
    scopes:
      actor:
        statuses:
          in_progress:
            hard: 2
      harness:
        statuses:
          in_progress:
            hard: 6
```

Every applicable scope composes with the repository limits inside the same
admission transaction; a partition with no key (e.g. no harness reported)
is simply not subject to that scope. This is cooperative admission control,
not process supervision — attribution stays self-reported. Scoped evidence
carries the partition key as `scope_key` and a
`workflow.capacity.scopes.<scope>...` policy path. Once any capacity is
configured, `br stats` and `br coordination status` report per-capacity
occupancy (counted/exempt/limits/remaining/state, including occupied scope
partitions) in human, JSON, and TOON output. See `docs/CLI_REFERENCE.md`
for full semantics and `docs/GH384_ACCEPTANCE_MATRIX.md` for the complete
GitHub #384 acceptance matrix.

### Environment Variables

| Variable | Description |
|----------|-------------|
| `BEADS_DIR` | Use this `.beads` directory instead of discovering one from the working directory |
| `BD_DB` | Open this database file, like `--db` (`--db` wins). A path inside a `.beads/` directory also selects that workspace |
| `BD_DATABASE` / `BEADS_DB` | Select a workspace only: `br` uses the `.beads/` directory that contains this path and opens the database that workspace uses anyway (default `.beads/beads.db`), not the file named here. Ignored when `BD_DB` is set, or when the path has no `.beads/` directory in it. To choose the file, use `--db` or `BD_DB` |
| `BEADS_JSONL` | Override JSONL path (requires `--allow-external-jsonl`) |
| `BR_OUTPUT_FORMAT` | Force `json` or `toon` output for every command |
| `TOON_DEFAULT_FORMAT` | Fallback for `BR_OUTPUT_FORMAT` |
| `TOON_STATS` | Show TOON token-savings stats |
| `NO_COLOR`, `TERM=dumb` | Plain output without ANSI codes |
| `COLUMNS` | Width used for text wrapping when the terminal size is unavailable |
| `BR_AGENT_NAME`, `BR_HARNESS`, `BR_MODEL` | Default agent attribution (`--agent-name`, `--harness`, `--model`) recorded on close |
| `BR_SESSION` | Harness session identity recorded with audit attribution |
| `BR_INHERITED_CONTEXT` | Override `inherited_context.enabled` from config |
| `BR_HISTORY_MAX_BYTES`, `BR_HISTORY_MIN_INTERVAL_SECS` | Size budget and minimum spacing of JSONL history snapshots |
| `BR_DISABLE_PARALLEL_JSONL_EXPORT` | Force the single-threaded JSONL export path |
| `BR_DOCTOR_STALE_LOCK_THRESHOLD_SECS` | Age after which `br doctor` reports `.write.lock` as stale (default 300) |
| `BR_DOCTOR_PATH_WRAPPERS` | `PATH`-style list of intentional `br` wrappers or version-manager shims (the file, or the directory holding it); `br doctor` leaves them out of its duplicate-`br` check |
| `BR_READ_ONLY` | Any value other than empty, `0`, `false`, `no` or `off` makes `br` run only read-only commands (reads, `--dry-run` previews, `sync --status`, `--witness` and `--check`, `doctor` checks without `--repair`, `--bundle` or `--selftest`) with `--no-auto-import --no-auto-flush` implied; every other command is refused before the workspace is opened |
| `EDITOR` / `VISUAL` | Editor for `br config edit` |
| `GITHUB_TOKEN` / `GH_TOKEN` | Authenticate the GitHub API calls made by `br upgrade` |
| `XDG_CACHE_HOME` | Base directory for br's cache (default `~/.cache`) |
| `BEADS_IDENTITY`, `BEADS_FLUSH_DEBOUNCE`, `BEADS_REMOTE_SYNC_INTERVAL`, `BEADS_AUTO_START_DAEMON` | Classic `bd` startup keys, read for compatibility and shown by `br config list` |
| `RUST_LOG` | Logging level (debug, info, warn, error) |

Recommended default for normal CLI use:

```bash
export RUST_LOG=error
```

This keeps successful commands readable by suppressing low-level dependency logging. Remove or override it when debugging `br` internals.

---

## Architecture

```
┌──────────────────────────────────────────────────────────────┐
│                         CLI (br)                              │
│  Commands: create, list, ready, close, sync, etc.            │
└──────────────────────────────────────────────────────────────┘
                              │
                              ▼
┌──────────────────────────────────────────────────────────────┐
│                      Storage Layer                            │
│  ┌─────────────────┐              ┌─────────────────────┐    │
│  │  SqliteStorage  │◄────────────►│  JSONL Export/Import │    │
│  │                 │   sync       │                     │    │
│  │  - WAL mode     │              │  - Atomic publish   │    │
│  │  - Dirty track  │              │  - Content hashing  │    │
│  │  - Blocked cache│              │  - Merge support    │    │
│  └────────┬────────┘              └──────────┬──────────┘    │
└───────────│──────────────────────────────────│───────────────┘
            │                                  │
            ▼                                  ▼
     .beads/beads.db                    .beads/issues.jsonl
     (Primary storage)                  (Git-friendly export)
```

### Data Flow

```
User Action                    br Command              Storage
───────────────────────────────────────────────────────────────
Create issue        ──►      br create        ──►    SQLite INSERT
                                              ──►    Mark dirty

Update issue        ──►      br update        ──►    SQLite UPDATE
                                              ──►    Mark dirty

Query issues        ──►      br list          ──►    SQLite SELECT

Export to git       ──►      br sync --flush-only
                                              ──►    Write JSONL + clear dirty flags

Pull from git       ──►      git pull         ──►    JSONL updated
                    ──►      br sync --import-only
                                              ──►    Merge to SQLite
```

Bare `br sync` is intentionally refused; choose `--flush-only`, `--import-only`,
`--merge`, `--reconcile`, `--reconcile-additive`,
`--migrate-source-repo-path`, `--status`, `--witness`, `--stage`, or `--check`
so the data direction and authority are explicit. `br sync --status` never
probes Git; run `br vcs-status --json` only when Git visibility is explicitly
wanted.

### Safety Model

`br sync` uses explicit guards to preserve issue data and constrain writes:

| Guard | Implementation |
|-----------|----------------|
| Ordinary DB/JSONL sync operates independently of Git | Git access for `--stage` and `--check` requires an explicit request |
| Scoped writes | DB/JSONL modes default to `.beads/`; selective staging publishes two export entries in one Git index update |
| Checked publication and transactions | JSONL/base/manifest publication uses checked temporary replacement; database mutations use transactions and operation-specific rollback |
| Refuse accidental issue loss on export | An empty or stale DB cannot overwrite JSONL rows it lacks unless they were explicitly purged or the operator uses `--force` |

These guards and the failure tests cover specific failure modes; they are not
a universal no-data-loss guarantee. An error after database commit or JSONL
publication can mean the operation took effect but its final verification or
durability check failed. Preserve the reported recovery evidence and inspect
the resulting state before repeating a mutation. See the
[publication contract](docs/ARCHITECTURE.md#atomic-jsonl-export-writes) for these
boundaries.

The storage engine is FrankenSQLite (pure Rust, no C SQLite). How br contains
engine-level risk, which sidecar files belong to a database, and what must
pass before the engine is bumped are documented in
[docs/reliability/ENGINE_OPERATING_MODEL.md](docs/reliability/ENGINE_OPERATING_MODEL.md).

---

## Troubleshooting

### Error: "Database locked"

**Cause:** A competing writer holds exclusive authority, or the storage engine
remains busy beyond the configured wait. Read-only handles can share a database;
another process merely having it open does not establish the cause.

```bash
# Check for other br processes
pgrep -f "br "

# Inspect sync state; this diagnoses the workspace and does not release locks
br sync --status --json
```

Write-lock waits are bounded; `--lock-timeout <ms>` changes the wait budget.
After the competing writer finishes, a pre-mutation timeout can be retried.
For automation, inspect the structured error's `retryable` field. If an error
reports that a mutation committed or publication may have occurred, inspect
the result before retrying it.

### Error: "Issue not found"

**Cause:** Issue ID doesn't exist or was deleted.

```bash
# Check if issue exists
br list --json | jq '.issues[] | select(.id == "br-abc123")'

# Check for similar IDs
br list | grep -i "abc"
```

### Error: "Prefix mismatch"

**Cause:** This now only applies when you explicitly ask br to enforce or rewrite
prefixes during import. Mixed prefixes in a project are supported by default.

```bash
# Check your default creation prefix
br config get issue_prefix

# Import while rewriting IDs into your configured default prefix
br sync --import-only --rename-prefix
```

`--rename-prefix` replaces only the prefix segment and keeps the rest of each
id intact (`oldp-cargo-license-spdx-ay8` -> `newp-cargo-license-spdx-ay8`;
a doubled prefix collapses once: `oldp-oldp-x-3un` -> `newp-x-3un`). The
sync output includes a `prefix_renames` old-id -> new-id mapping so you can
fix up external references, and each old id is stashed in the issue's
`external_ref` when empty. Note: without `--force` the import is skipped when
the JSONL hash is unchanged since the last import, and a following
`br sync --flush-only` needs `--force` to write the renamed ids back out.

If you want to preserve imported IDs exactly as-is, omit `--rename-prefix`.

### Error: "Stale database"

**Cause:** JSONL has issues that don't exist in database.

```bash
# Check sync status
br sync --status

# Lossless recovery: preview, then additively pull the missing/newer rows
# (never deletes, never writes JSONL, preserves all audit events)
br sync --reconcile --dry-run
br sync --reconcile

# Force import (may lose local changes)
br sync --import-only --force

# If JSONL is authoritative, rebuild SQLite to match it exactly
br sync --import-only --rebuild
```

The reconcile path also repairs the "false equal" state where `br sync
--status` reports synchronized (the stored content hash matches the file)
while the JSONL still holds rows the database never imported.

`--rebuild` is an explicit import-mode operation. It is valid only with
`--import-only`; after import it removes database entries that are absent from
JSONL, while preserving deletion tombstones used by sync.

### Error: invalid issue record in JSONL

Normal import deliberately fails closed on malformed or semantically invalid
records. For an inherited historical file that cannot be repaired by hand,
run the explicit salvage operation:

```bash
br sync --import-only --skip-invalid-records --json
```

br first preserves the exact original bytes in a protected
`.beads/.br_history/*pre-salvage*.jsonl` backup that automatic history rotation
does not remove. It then reports every rejected line, refuses if no valid
records would remain, conditionally publishes the validated survivor
generation, and imports that exact snapshot. Salvage is additive and cannot be
combined with `--force`, `--rebuild`, or `--rename-prefix`. If valid database
rows were represented only by rejected JSONL records, the receipt reports how
many were preserved, arms `needs_flush`, and directs you to review them and run
`br sync --merge` to restore JSONL coverage. A plain `br sync --flush-only`
refuses, because the imported JSONL omitted those rows. Unresolved git conflict
markers are never skipped. Explicit history-prune commands can still remove a
protected backup, so retain it until recovery is verified.

### Reconcile portable source repository paths

`source_repo_path` is machine-local: the database keeps the absolute
workspace path for local tooling (`br show --json`, `br list --json`), but
`issues.jsonl` never carries it, so the committed file does not leak local
paths or churn between machines. Older JSONL rows that still carry a path
import normally and lose the field when they are next written; such a legacy
path only fills a row that has none and never replaces this machine's own
path.

To reconcile valid rows from both stores, set every row's local
`source_repo_path` to the canonical current workspace path, and strip legacy
paths from the JSONL in one step, review and apply an exact hash-bound plan:

```bash
plan="$(br sync --migrate-source-repo-path --robot)"
plan_sha256="$(printf '%s\n' "$plan" | jq -r .plan_sha256)"
br sync --migrate-source-repo-path --apply \
  --expect-plan-sha256 "$plan_sha256" --robot
```

The portable `source_repo` name is preserved. Apply uses the durable sync
publication receipt so an interruption after the database commit or JSONL
publication is resumed safely. This migration does not probe Git; use
`br vcs-status --json` separately when staged/worktree state matters.

### Sync Issues After Git Merge

```bash
# 1. Check for JSONL merge conflicts
git status .beads/

# 2. If conflicts, resolve manually then:
br sync --import-only

# 3. If both SQLite and JSONL changed cleanly, run a three-way merge:
br sync --merge

# 4. If database seems stale:
br doctor
```

`br sync --merge` uses `.beads/beads.base.jsonl`, the workspace's last local
export, as its anchor. Switching branches can bring back a JSONL that never
contained that export. A missing JSONL row therefore preserves the local issue,
even when tombstone retention is configured; an explicit JSONL tombstone still
represents deletion. `--force-jsonl` also allows a missing row to delete an
issue present in both the anchor and the database.

If the same issue changed on both sides, br stops and asks for an explicit policy:
`--force-db` keeps the local SQLite version, `--force-jsonl` keeps the JSONL
version, and `--force` keeps the newer timestamp (local wins a tie).

The merge also reports `AmbiguousBase` when a differing external-only revision
has an older or equal timestamp than the anchor or local copy. That might be
an older export, or a legitimate edit from a machine with a slower clock.
The default merge preserves both inputs and applies no issue changes until
you resolve the ambiguity. For the known older-export case, `--force` keeps
the newer local work while accepting unrelated newer JSONL updates. Use
`--force-jsonl` only when the external version should win regardless of time.
Timestamps cannot prove ancestry; br does not obtain one from Git.

If you know the real common ancestor, write that version of the JSONL to a
file and pass it with `--base`. br only reads the file, so you run Git
yourself, for example with `issues.jsonl` holding the other side's version:

```bash
git show "$(git merge-base HEAD MERGE_HEAD)":.beads/issues.jsonl > merge-base.jsonl &&
  br sync --merge --base merge-base.jsonl --allow-external-jsonl
```

The `--base` path may not contain `..`, so write the ancestor inside the
repository (and remove it afterwards) rather than beside it.

With a supplied ancestor the ordinary three-way rules apply: a row the
ancestor holds but the JSONL lacks was deleted on that side, and a change made
only in the JSONL is taken without an `AmbiguousBase` stop. A path outside
`.beads/` needs `--allow-external-jsonl`; a path inside `.git/` is refused.

Comment additions are combined by portable identity. Sequential edits follow
their revision ancestry; concurrent active edits produce a conflict. Redaction
and deletion markers suppress older text regardless of clocks or issue winner
flags. See [comment revision safety](docs/SYNC_SAFETY.md#comment-revisions-and-privacy).
Two clones can also mint the same id for different issues (child ids such as
`<parent>.1` come from each database's own counter). The merge treats a
different `created_at` as a different issue: the earlier one keeps the id, the
other is renumbered (for example to `<parent>.2`) with its relations, and br
prints an `ID collision` warning (`id_collisions` in `--json`). `br sync
--import-only` refuses a JSONL that would drop a local issue this way and
points at `br sync --merge`.

### Error: "database is busy (recovery in progress)"

**Cause:** the WAL index (`.beads/beads.db-shm`) has to be rebuilt before the
engine will read the database. Stock SQLite programs that open the tracker
(bv, the `sqlite3` shell, Python) and br 0.6.0 leave indexes like that; for
those, read commands (including `--no-auto-import --no-auto-flush`, which is
what bv runs) read a private snapshot and mutating commands can rebuild the index, so
you should not see this error. You see it when the index is damaged in some
other way (a torn header, a truncated or overwritten file), which every command
refuses, or while another br process is recovering the database.

```bash
# Rebuild the index; the main database, WAL and issue data are not changed
br doctor migrate-schema recover

# Diagnose
br doctor
```

Each rebuild keeps its pre-recovery state under
`.beads/.br_recovery/schema-migrations/<run>/recovery-before/`. When the WAL
holds no frames (the usual state after a SQLite reader), only the old index is
kept, because the main database file already holds every row and is not
changed. Otherwise the complete database family is kept. br removes completed
recovery runs automatically once they are both outside the five newest for
that database and older than seven days. Failed or interrupted recovery runs,
and schema-migration runs (which `br doctor migrate-schema undo` needs), are
never removed automatically.

### Error: "fsqlite refused its namespace sidecar ... not the current user"

**Cause:** a tracker belongs to one Unix user by default. FrankenSQLite admits
its namespace sidecars (`beads.db-fsqlite-ns-gate`, `beads.db-fsqlite-ns-use`)
only when the user running br owns them, so a second account is refused even
when group permissions would let it read and write the files. Run br as the
workspace owner. Unix users who trust each other can share one tracker by
opting in explicitly with `FSQLITE_TRUSTED_UNIX_DATABASE` and
`FSQLITE_TRUSTED_UNIX_GID`; the required group, ownership and modes, and what
stays refused, are in
[Explicit trusted Unix group sharing](docs/reliability/ENGINE_OPERATING_MODEL.md#explicit-trusted-unix-group-sharing-533).

### Command Output is Garbled

```bash
# Disable colors
br list --no-color

# Or use JSON output
br list --json | jq '.issues'
```

---

## Limitations

br intentionally does **not** support:

| Feature | Reason |
|---------|--------|
| **Automatic git commits** | Non-invasive philosophy |
| **Git hook installation** | User-controlled, add manually if desired |
| **Background daemon** | Simple CLI, no processes to manage |
| **Dolt backend** | SQLite + JSONL only |
| **Linear/Jira sync** | Focused scope |
| **Web UI** | CLI-first (see beads_viewer for TUI) |
| **Automatic multi-repo sync** | Route-aware commands can target configured workspaces, but git/VCS sync remains explicit per repo |
| **Real-time collaboration** | Git-based async collaboration |

---

## FAQ

### Q: How do I integrate with beads_viewer (bv)?

br works seamlessly with [beads_viewer](https://github.com/Dicklesworthstone/beads_viewer):

```bash
# Use bv for interactive TUI
bv

# Use br for CLI/scripting
br ready --json | jq
```

### Q: Can I use br with AI coding agents?

Yes! br is designed for AI agent integration:

```bash
# Agents can use --json for structured output
br list --json
br ready --json
br show br-abc123 --json
br coordination status --json
br capabilities --format json
br capabilities --format json --command "comments add"
br robot-docs guide

# Create issues programmatically
br create "Title" --json  # Returns created issue as JSON
```

When `br ready --json` is empty but `bv --robot-next` or a human operator
suspects work is hidden behind old claims, use `br coordination status --json`
alongside Agent Mail reservations. The command is read-only: it does not call
Agent Mail, does not run git, and never auto-reclaims a bead.

See [AGENTS.md](AGENTS.md) for the complete agent integration guide.

### Q: How do I migrate from the original beads?

br imports classic beads JSONL. Conformance is checked against bd v0.46.0;
br has additional fields, workflow tables, its own plain-text output, and
paginated JSON query results. Its length-prefixed content hashes deliberately
differ from classic bd hashes. Use JSONL interchange rather than assuming
the two tools can share an identical live database schema. See the
[documented conformance differences](docs/TEST_HARNESS.md#known-divergences-from-bd-0460).

```bash
# Copy your existing issues.jsonl
cp /path/to/beads/.beads/issues.jsonl .beads/

# Import into br
br sync --import-only
```

### Q: Why Rust instead of Go?

- **Single executable:** no language runtime, daemon, or Dolt dependency; Linux musl releases are static, while GNU releases use the system's glibc loader
- **Memory safety:** No runtime garbage collection
- **Operational fit:** The CLI, release pipeline, and agent tooling are already Rust-based
- **Personal preference:** The author's flywheel tooling is Rust-based

### Q: How do dependencies work?

```bash
# Issue A depends on Issue B (A is blocked until B is closed)
br dep add br-A br-B

# Now br-A won't appear in `br ready` until br-B is closed
br ready  # Only shows br-B

# Close the blocker
br close br-B

# Now br-A is ready
br ready  # Shows br-A
```

### Q: How do I handle merge conflicts in JSONL?

JSONL is line-based, so conflicts are usually easy to resolve:

```bash
# After git merge with conflicts
git status .beads/issues.jsonl

# Edit to resolve (each line is one issue)
vim .beads/issues.jsonl

# Mark resolved and import
git add .beads/issues.jsonl
br sync --import-only
```

If git merged `.beads/issues.jsonl` without textual conflict markers but both
SQLite and JSONL have independent br changes, use the sync merge path instead:

```bash
br sync --merge

# If br reports semantic conflicts, choose one resolution policy:
br sync --merge --force-db     # keep local SQLite changes
br sync --merge --force-jsonl  # keep JSONL changes
br sync --merge --force        # keep the newer timestamp
```

### Q: Can I customize the issue ID prefix?

Yes:

```bash
br config set issue_prefix=myproj
# New issues: myproj-abc123
```

You can also mix multiple prefixes in the same project. The configured prefix is
the default for newly created issues, not a restriction on existing IDs.

### Q: Where is data stored?

```
.beads/
├── beads.db        # SQLite database (primary storage)
├── issues.jsonl    # JSONL export (for git)
├── config.yaml     # Project configuration
├── routes.jsonl    # Optional cross-project prefix routes
└── metadata.json   # Workspace metadata
```

### Q: Can one workspace refer to issues in another workspace?

Yes, with explicit cross-project routing. Add one JSON object per line to
`.beads/routes.jsonl`:

```jsonl
{"prefix":"api-","path":"../api"}
{"prefix":"ops-","path":"/srv/projects/ops/.beads"}
```

When an issue ID starts with a routed prefix, route-aware commands resolve that
ID against the target workspace's `.beads` directory. The path can point at a
project root or directly at a `.beads`/`_beads` directory; relative paths are
resolved from the workspace root, and town-level routing can also be discovered
from a parent with `mayor/town.json`.

Common route-aware operations include `show`, `update`, `close`, `reopen`,
`delete`, `defer`, `comments`, `label`, `dep`, `graph`, `audit`, and `lint`.
Routed mutations acquire the target workspace write lock and update the target
workspace's storage, not the caller's local database.

This is not automatic multi-repo synchronization. Routed issue operations still
do not push or pull remote repositories, copy issues between repositories, or
provide real-time collaboration. Routes are a local dispatch table for explicit
cross-workspace operations. Commit and synchronize each affected repository's
`.beads/` files through your normal VCS workflow.

External dependency status checks use explicit dependency IDs such as
`external:api:api-123` together with configured `external_projects.<name>` paths.
They let `ready`, `blocked`, `show`, `dep`, and `stats` account for blockers in
other workspaces without importing those issues into the local database.

---

## AI Agent Integration

br is designed for AI coding agents. See [AGENTS.md](AGENTS.md) for:

- JSON output schemas
- Workflow patterns
- Integration with MCP Agent Mail
- Degraded coordination when Agent Mail is unavailable
- Robot mode flags
- Best practices

For CI and release workflow edits, use
[CI_SUPPLY_CHAIN.md](docs/CI_SUPPLY_CHAIN.md) as the canonical maintenance
policy for immutable GitHub Action pins, workflow fragment harnesses, update
audits, and required proof commands.

You can also emit machine-readable JSON Schema documents directly:

```bash
br schema all --format json | jq '.schemas.Issue'
br schema issue-details --format toon
```

---

## VCS Integration

Using non-git version control? See [VCS_INTEGRATION.md](docs/VCS_INTEGRATION.md) for
equivalent commands and workflows.

Quick example:

```bash
# Agent workflow
br ready --json | jq '.[0]'           # Get top priority
br update br-abc --status in_progress # Claim work
# ... do work ...
br close br-abc --reason "Completed"  # Done; JSONL auto-flushes by default
br sync --flush-only                  # Final export check before staging .beads/
```

---

## Community Projects

- [**Beads Task-Issue Tracker**](https://github.com/w3dev33/beads-task-issue-tracker) — A desktop GUI for `br`, built with Tauri + Nuxt. Reads the same SQLite + JSONL files that `br` produces, providing a graphical interface for browsing and managing issues.

---

## About Contributions

Please don't take this the wrong way, but I do not accept outside contributions for any of my projects. I simply don't have the mental bandwidth to review anything, and it's my name on the thing, so I'm responsible for any problems it causes; thus, the risk-reward is highly asymmetric from my perspective. I'd also have to worry about other "stakeholders," which seems unwise for tools I mostly make for myself for free. Feel free to submit issues, and even PRs if you want to illustrate a proposed fix, but know I won't merge them directly. Instead, I'll have Claude or Codex review submissions via `gh` and independently decide whether and how to address them. Bug reports in particular are welcome. Sorry if this offends, but I want to avoid wasted time and hurt feelings. I understand this isn't in sync with the prevailing open-source ethos that seeks community contributions, but it's the only way I can move at this velocity and keep my sanity.

---

## License

MIT License (with OpenAI/Anthropic Rider) — see [LICENSE](LICENSE) for details.

---

<div align="center">
  <sub>Built with Rust. Powered by SQLite. Synced with Git.</sub>
</div>
