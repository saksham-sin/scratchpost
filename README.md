<div align="center">

<img src="ui/icon.svg" alt="ScratchPost" width="120">

# ScratchPost

### Stop parallel agents from scratching the same file.

The Rust Git multiplexer & pre-PR conflict broker for AI coding swarms.
Keep parallel agents in their own lanes, so they don't overwrite each other's work.

[![CI](https://github.com/saksham-sin/scratchpost/actions/workflows/ci.yml/badge.svg)](https://github.com/saksham-sin/scratchpost/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.75%2B-orange.svg)](https://www.rust-lang.org)

[The problem](#the-problem) · [The solution](#the-solution) · [How it works](#how-it-works) · [Why it's fast](#why-its-fast) · [Get started](#get-started)

</div>

---

## The problem

### 5+ agents. One repo. Pure chaos.

| | | |
|---|---|---|
| **Overwritten branches** | **Crashing test servers** | **Silent deploy bugs** |
| One agent switches branches and wipes out another's work. | Port 8080 clashes when agents run tests at the same time. | Duplicate database migration IDs slip through unnoticed. |

```text
agent_1  git checkout -b feat/oauth     →  .git/HEAD now says feat/oauth
agent_2  git checkout -b feat/mfa       →  .git/HEAD now says feat/mfa
                                            agent_1 is committing onto agent_2's branch
```

## The problem with Git

### Git checks text lines, not logic.

```text
$ git merge feat/agent-2
Auto-merging dbchangelog.xml — exit 0

✓ Merged cleanly. Zero warnings.
✗ Duplicate ID 200 → production breaks later.
```

| | |
|---|---|
| **Same ID, no warning** | **Breaks in production** |
| Two agents each claim migration ID `200`. Git only compares lines of text, so it merges them with zero warnings. | The clash only shows up after the code is merged and live, when it's costly to fix. |

Git is a **text**-merge tool. It has no concept of a *semantic* collision — two changes that are textually disjoint but logically exclusive. The build breaks later, at deploy time, in a different repository, for a different team.

<details>
<summary><b>Measured: ten agents, one repository, the same collisions attempted</b></summary>

Reproduce with `bash scripts/ten-agent-sim.sh`.

| | Plain `git` | ScratchPost |
|---|---|---|
| Agents that could start a test server | 1 / 10 | **10 / 10** |
| Branches that survived | 1 (shared `HEAD`) | **10** (isolated worktrees) |
| Merges reporting success | 2 / 10 | **10 / 10** |
| Duplicate Liquibase `id=200` on `main` | **2** | **0** |
| Post-merge migration validator | **FAILED** | **passed** |
| Agents stuck on a textual conflict | 8 / 10 | **0 / 10** |
| Human intervention required | yes | **none** |

</details>

## The solution

### Give every agent its own lane.

| | | |
|---|---|---|
| **Isolated workspaces** | **Dedicated test ports** | **Smart commit gate** |
| Separate folder & branch per agent. | Zero port clashes. | Blocks duplicate IDs before commit. |

No shared `HEAD` means no branch to hijack. Ten agents cost one repository's worth of objects, not ten.

```text
/workspace/auth-service                                          8b9205f [main]
/workspace/.scratchpost/sessions/agent_1/workspace/auth-service  24323d1 [sp/agent_1/1a1e51c0c36]
/workspace/.scratchpost/sessions/agent_2/workspace/auth-service  f1f16ea [sp/agent_2/1a1e51c0d20]
...
```

Each session also gets a disjoint port band, so ten concurrent `npm test` runs do not fight over 8080:

| Variable | agent_1 | agent_2 | agent_10 |
|---|---|---|---|
| `SP_PORT_BASE` | 31000 | 31100 | 31900 |
| `SERVER_PORT` | 31000 | 31100 | 31900 |
| `COMPOSE_PROJECT_NAME` | `sp_agent_1_1` | `sp_agent_2_2` | `sp_agent_10_10` |

## How it works

### Agents fix their own conflicts.

| | | |
|---|---|---|
| **1. Agent 1 claims ID 200** | **2. Agent 2 tries ID 200 — blocked** | **3. Agent 2 switches to 201** |
| It commits. All good. | ScratchPost replies: *"200 is taken, use 201."* | It commits with zero human help. |

When an agent commits, the daemon parses the staged tree with deterministic rule engines and compares it against the sequence registry and the merge base. No model, no heuristic, no API call.

```mermaid
sequenceDiagram
    participant A as Agent
    participant S as git shim
    participant D as scratchpostd
    participant G as real git

    A->>S: git commit -m "..."
    S->>S: snapshot index (immutable)
    S->>D: commit.prepare(index_tree, head_oid, staged_paths)
    D->>D: parse tree · check claims · check merge base
    alt collision
        D-->>S: allowed=false + ConflictReport
        S-->>A: exit 1 · SP_BLOCKED v1 · SP_CONFLICT_JSON
    else clean
        D-->>S: allowed=true + CommitPermit
        S->>G: git commit (GIT_INDEX_FILE=snapshot)
        S->>D: commit.record(permit, commit_oid)
        S-->>A: exit 0
    end
```

A blocked commit is a **repair instruction**, not an error. The agent does not need to reason about the conflict — it needs to run three commands. This is the real stderr, unabridged:

```text
SP_BLOCKED v1 code=SP_SEQUENCE_COLLISION conflict_id=0343007fad240001
agent=agent_2 repo=auth-service branch=sp/agent_2/1a1e51c0d20 operation=git.commit

Your commit was NOT created. A deterministic repository check failed.
This is a coordination conflict, not a transient Git error.

EVIDENCE
  rule: liquibase.changeset_id
  namespace: auth-service:src/main/resources/db/dbchangelog.xml
  file: src/main/resources/db/dbchangelog.xml
  line: 11
  requested value: 200
  reserved by: agent_1 (intent/claim 1)
  lowest_free: 201

RESOLUTION
  1. Change the value at src/main/resources/db/dbchangelog.xml:11 from 200 to 201.
       sp resequence --agent agent_2 --file auth-service/src/main/resources/db/dbchangelog.xml --from 200 --to 201
  2. Re-stage the edited file.
       git -C auth-service add -- src/main/resources/db/dbchangelog.xml
  3. Retry the original commit.
       git commit -m "<your original message>"

RETRY CONTRACT
  mode: rerun_original_command
  validation: automatic_on_retry
  max_attempts: 3
  idempotent: true

SP_CONFLICT_JSON={"schema":"sp.conflict.v1","code":"SP_SEQUENCE_COLLISION", ... }
```

The last line is the machine contract. In the ten-agent run, agents 2 through 10 each parse it, resequence, and retry — landing on `201` through `209` with zero human input.

## Why it's fast

### Tiny, fast, and free to run.

| **869 KB** | **~3.6 MB** | **~2.9 ms** | **$0.00** |
|:---:|:---:|:---:|:---:|
| Tiny single file | Runs invisibly in background | Instant conflict checks | Zero extra LLM calls |

| Metric | Value |
|---|---|
| Stripped release binary, macOS arm64 | **869 KB** |
| Stripped release binary, Linux x86_64 | **1.13 MB** |
| Daemon RSS, idle | **~3.6 MB** |
| Daemon RSS, 10 concurrent agents | **~4.5 MB** |
| Seqlock mmap status read | **~2.9 ms** |
| Commit gate overhead | **~105 ms p50** |
| External LLM API calls | **0** |

The binary is larger on Linux because glibc pulls in more than libSystem; the same source, same profile (`opt-level="z"`, `lto="fat"`, `strip="symbols"`).

The gate overhead is above the original 50 ms target — atomic subprocess plumbing and WAL fsync. It is documented honestly rather than hidden; see [DEMO_REPORT.md](DEMO_REPORT.md) §7.1.

## Works with your tools

### Plugs into your existing tools.

| | | |
|---|---|---|
| **Claude Code, Cursor & GitHub Copilot** | **Live web dashboard** | **Auto-generated audit log** |
| Native support, your agents plug in out of the box. | Watch every agent and conflict in real time, in your browser. | Every allowed, blocked and fixed change is recorded for you. |

ScratchPost is built for agents, not for humans typing commands. `sp init` scaffolds every harness, each pointing at one source of truth:

| File | Harness |
|---|---|
| `scratchpost-agent-prompt.md` | **Any** — paste into the chat once |
| `AGENT_INSTRUCTIONS.md` | The full contract |
| `.github/copilot-instructions.md` | GitHub Copilot Workspace / coding agent |
| `.cursorrules` | Cursor IDE |
| `.claude/skills/scratchpost/` | Claude Code skill |

Attach the bootstrap prompt once and the agent knows: attach to a session, never invent a sequence number, and how to parse `SP_BLOCKED`.

<details>
<summary><b>MCP stdio server — <code>sp --mcp</code></b></summary>

Shell-less agents use `sp --mcp` (JSON-RPC over stdio):

| Tool | Purpose |
|---|---|
| `sp_status` | Workspace health, active slots, open barriers |
| `sp_claim` | Register an advisory or mandatory path/sequence claim |
| `sp_resequence` | Resolve a sequence collision by shifting IDs |
| `sp_barrier_arrive` | Synchronize completion in barrier modes |
| `sp_commit` | Commit through the same gate as the Git shim |
| `sp_notices` · `sp_sequence_next` · `sp_sync` · `sp_config_set` · `sp_evict` | The rest of the surface |

A blocked tool returns `isError: true` with the identical `sp.conflict.v1` contract in `structuredContent` — the same payload the CLI prints.

</details>

<details>
<summary><b>Mission Control — <code>sp ui</code></b></summary>

`sp ui` serves an embedded dashboard on `http://127.0.0.1:19200`. No external assets, no CDN, no network. It streams state over SSE from the same seqlock mmap snapshot the agents read.

| Panel | What it shows |
|---|---|
| **Live agent lanes** | Every session: slot, `SP_PORT_BASE`, worktree, per-repo branch, lease heartbeat |
| **Mergeability radar** | Conflict components — which agents are contending for which paths |
| **Sequence registry** | Every claim: rule engine, namespace, key, state |
| **Operator overrides** | Live mode switching, barrier release, agent eviction — no restart |

<div align="center">
<img src="demo-artifacts/screenshots/03-ten-agent-mission-control.png" alt="Mission Control with ten agent lanes, a mergeability radar, and the live sequence registry" width="900">
<br/>
<sub>Mission Control: ten live agent lanes, the mergeability radar, and the sequence registry reading <code>200, 201, 202 … 209</code> — the ten agents, ordered.</sub>
</div>

</details>

<details>
<summary><b>Coordination modes</b></summary>

```sh
sp config --mode fcfs                 # first-come-first-serve, live broadcast to peers
sp config --mode barrier-stacked      # agents wait for their component, daemon orders commits
sp config --mode barrier-integration  # all branches merge into one integration branch
sp config --barrier-scope component   # only agents touching overlapping paths wait
```

Mode changes apply immediately — the daemon updates the seqlock snapshot and the UI reflects it without a restart.

</details>

## Get started

### 1. Install

```sh
curl -sSL https://raw.githubusercontent.com/saksham-sin/scratchpost/main/install.sh | sh
```

The installer verifies the release's published SHA-256 before installing and
refuses to install a binary that does not match. Set `SP_REQUIRE_CHECKSUM=1` to
also refuse releases that publish no checksum. Re-run the same command to
update; it always resolves the latest release.

### 2. Initialize your master folder

```sh
cd /path/to/your/master/folder
sp init
```

`sp init` discovers your child repositories, installs the managed Git hooks, starts
the daemon, and writes the agent scaffolds — including
`scratchpost-agent-prompt.md`, the bootstrap contract.

### 3. Hand the workspace to your agent

You do not run ScratchPost. Your agent does. Attach the bootstrap file to the
agent's chat and tell it to pick the workspace up:

> Read `scratchpost-agent-prompt.md` and take ownership of this ScratchPost
> workspace. Attach yourself to a session, then follow the contract for every
> commit.

That is the whole setup. The agent reads the contract, attaches itself with
`sp run --agent <name> -- bash` (or `sp --mcp` if its harness speaks MCP), and
from then on every `git commit` it makes is gated. You never type a coordination
command again.

<details>
<summary><b>What the agent does with that prompt</b></summary>

1. **Attaches to a session** — `sp run --agent <name> -- bash` provisions a private
   worktree, a disjoint `SP_PORT_BASE` band, and isolated caches.
2. **Asks before inventing a sequence** — `sp sequence next --namespace <repo>:<path>`
   returns the key to use, so it never guesses `200`.
3. **Commits through the gate** — a collision returns `exit 1` with `SP_BLOCKED v1`
   and the `SP_CONFLICT_JSON` footer.
4. **Self-corrects** — it parses the footer, runs `sp resequence`, re-stages, and
   retries. No human in the loop.

The same contract is scaffolded for each harness, so the agent may already have it:
`.github/copilot-instructions.md`, `.cursorrules`, and
`.claude/skills/scratchpost/` all point back at `scratchpost-agent-prompt.md`.

</details>

<details>
<summary><b>Build from source instead</b></summary>

```sh
git clone https://github.com/saksham-sin/scratchpost
cd scratchpost
cargo build --release
install -m755 target/release/sp /usr/local/bin/sp
```

Requires Rust 1.75+. No Node, no Python runtime, no network access at runtime.
</details>

> [!IMPORTANT]
> **macOS and Linux only.** ScratchPost does not build on Windows today — the
> IPC layer uses Unix domain sockets, the daemon lock uses `flock`, and the
> `git` shim is a symlink. See [Platform support](#platform-support).

## Platform support

| Platform | Status |
|---|---|
| macOS (arm64, x86_64) | **Supported**, tested in CI |
| Linux (x86_64, aarch64) | **Supported**, tested in CI |
| Windows | **Not supported** — does not compile |

Windows is not a configuration gap; it is a port that has not been done. The current source fails to build for `x86_64-pc-windows-msvc` with 16 errors, all from Unix-only APIs:

| Blocker | Where | Why it is load-bearing |
|---|---|---|
| `std::os::unix::net::{UnixStream, UnixListener}` | `src/client.rs`, `src/daemon.rs` | The entire client↔daemon IPC transport |
| `libc::flock` | `src/daemon.rs` | Single-daemon guard; needs `LockFileEx` |
| `libc::getuid` | `src/workspace.rs` | Per-user socket directory |
| `PermissionsExt::set_mode` | `src/workspace.rs`, `src/daemon.rs` | `0600` on the capability token |
| `std::os::unix::fs::symlink` | `src/workspace.rs` | The `sp` / `git` shim links |
| `#!/bin/sh` hook bodies | `src/workspace.rs` | The commit gate itself |

Two further assumptions would need auditing even after those compile: `PATH` is split on `':'` (`src/git_engine.rs`, `src/shim.rs`), and the socket lives under `/tmp`. `install.sh` is POSIX `sh` and needs WSL or Git Bash.

What already works unchanged: the copy-on-write path degrades to `fs::copy` via its `#[cfg(not(any(target_os = "macos", target_os = "linux")))]` arm, Git is invoked with an explicit argument vector and no shell, and the seqlock ledger is portable.

If you want Windows support, the work is roughly: an `ipc` module with `#[cfg]`-gated named-pipe and Unix-socket implementations behind one trait, `LockFileEx` for the daemon lock, `.cmd` shims instead of symlinks, a per-user state directory instead of `getuid`, and a `windows-latest` CI job. Open an issue if you want to take it on.

## Documentation

| Document | What it covers |
|---|---|
| [DEMO_REPORT_10_AGENTS.md](DEMO_REPORT_10_AGENTS.md) | **Start here.** Ten-agent stress test, install guide, Copilot setup, transcripts |
| [DEMO_REPORT.md](DEMO_REPORT.md) | The five-agent enterprise simulation and the empirical scorecard |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Process topology, module map, state layout, the commit gate |
| [SCRATCHPOST_RFC.md](SCRATCHPOST_RFC.md) | Architecture, failure-mode analysis, wire protocol, ledger schema |
| [SCRATCHPOST_RFC_REVIEW.md](SCRATCHPOST_RFC_REVIEW.md) | Adversarial review of the design |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Build, test, lint, and the ground rules |
| [SECURITY.md](SECURITY.md) | Threat model — what ScratchPost does and does not defend against |
| [CHANGELOG.md](CHANGELOG.md) | Release history |

## CLI

```sh
# workspace
sp init                                  # discover repos, install hooks, start daemon
sp daemon                                # run the singleton daemon
sp status [--json]                       # workspace health
sp ui                                    # Mission Control on 127.0.0.1:19200

# sessions
sp shell --agent <name>                  # isolated worktree + port band + caches
sp run --agent <name> -- <command...>    # one command in a session
sp env --agent <name>                    # print the session env as a source-able snippet
sp evict --agent <name>                  # revoke an abandoned lease

# coordination
sp claims [--json]
sp claim --agent <name> --repo <repo> --path <path> [--strength advisory|mandatory]
sp claim --agent <name> --release
sp barrier status|arrive|release [--scope workspace|component]
sp notices [--json]

# sequences
sp sequence next --namespace <name> --after <n>
sp resequence --agent <name> --file <relative> --from <key> --to <key>
sp sync --rebase --agent <name> [--repo <name>]

# configuration
sp config --mode <fcfs|barrier-stacked|barrier-integration>
sp instructions [--print]
sp --mcp
```

## Verification

```sh
cargo test                    # 18 unit tests
bash scripts/verify-e2e.sh    # two-agent acceptance harness → "E2E PASS"
bash scripts/ten-agent-sim.sh # ten-agent stress simulation → "SIM PASS"
bash scripts/enterprise-sim.sh# five agents, three microservices → "SIM PASS"
bash scripts/chaos-control.sh # the same failures without ScratchPost
bash scripts/bench.sh         # regenerate the scorecard on your hardware
```

Every number in this README is regenerated by one of those scripts. Nothing is hand-entered.

## Security model

The shim snapshots the index and passes an immutable `GIT_INDEX_FILE` to the real Git process; the daemon binds a short-lived `CommitPermit` to that tree, and managed `pre-commit`/`pre-push` hooks reject unmanaged Git invocations. This stops accidental agent bypasses and TOCTOU index changes.

The shim reads the **subcommand**, not `argv[1]`, so a global option in front of it (`git -c user.email=… commit`, `git --no-pager commit`, `git --attr-source HEAD commit`, `git -C sub/repo commit`) is still gated. It also refuses command-line config that would relocate the gate — `-c core.hooksPath=…`, `-c alias.x=…`, `-c include.path=…`, `--config-env=core.hooksPath=…`, and `git config core.hooksPath` writes — and strips `GIT_CONFIG_PARAMETERS`/`GIT_CONFIG`/`GIT_CONFIG_GLOBAL` from the real-Git environment, so the managed hook cannot be pointed at a hook-less directory. The push guard resolves the **refspec destination** rather than the current branch, so `git push origin HEAD:main`, `git push origin +main`, `--all`, and `--mirror` are all refused. Mandatory path claims are enforced by the gate: a commit touching a path claimed by another agent is blocked with `SP_INTENT_CONFLICT` (`evidence.kind = path_claim`).

`bash scripts/gate-audit.sh` runs the adversarial matrix above against a throwaway workspace.

ScratchPost is a **coordination** tool, not a sandbox. The gate defends against ordinary Git invocations, not a determined escape: an agent that runs the real Git binary with `--no-verify`, or that rewrites `.git/config` outside a session, can still evade a user-level hook. Run agents inside `sp shell` so the shim is authoritative. It intentionally does not attempt kernel-level isolation. See [SECURITY.md](SECURITY.md).

## License

[Apache License 2.0](LICENSE).

<div align="center">
<sub>
The ScratchPost mark is a cat resting on a laptop by
<a href="https://thenounproject.com/browse/icons/term/cat/">inmyheart</a> from
Noun Project, used under
<a href="https://creativecommons.org/licenses/by/3.0/">CC BY 3.0</a>.
</sub>
</div>
