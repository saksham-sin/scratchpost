# Architecture

ScratchPost is one binary that behaves as four programs depending on how it is
invoked:

| `argv[0]` / flag | Role |
|---|---|
| `sp` | CLI client |
| `scratchpostd` | the singleton daemon |
| `git` | the interception shim |
| `sp --mcp` | MCP JSON-RPC server over stdio |

The daemon is the only writer of state. Everything else is a client of it over a
Unix-domain socket.

## Process topology

```mermaid
graph TD
    subgraph agents["Agent sessions"]
        A1["agent_1<br/>worktree + port band"]
        A2["agent_2<br/>worktree + port band"]
        A3["agent_N<br/>worktree + port band"]
    end

    subgraph shim["git shim (argv[0] == git)"]
        S["snapshot index<br/>GIT_INDEX_FILE"]
    end

    subgraph daemon["scratchpostd (single writer)"]
        G["commit gate<br/>TOCTOU-safe"]
        R["rule engine<br/>Liquibase / Flyway"]
        C["claims + barriers"]
        L["ledger<br/>WAL + seqlock mmap"]
    end

    A1 --> S
    A2 --> S
    A3 --> S
    S -->|"commit.prepare"| G
    G --> R
    G --> C
    G --> L
    L -->|"seqlock snapshot"| UI["Mission Control<br/>HTTP + SSE"]
    L -->|"seqlock snapshot"| MCP["sp --mcp"]
```

## Modules

| Module | Responsibility |
|---|---|
| `protocol` | Versioned ledger, RPC, permit, conflict, and notice types |
| `workspace` | Master discovery, state layout, socket endpoint, hooks, CoW copies |
| `ledger` | Double-buffered seqlock mmap snapshot and append-only WAL |
| `git_engine` | Sanitized real-Git subprocesses and worktree operations |
| `rules` | Liquibase/Flyway sequence extraction and allocation |
| `prompt` | Deterministic passive conflict-resolution output |
| `session` | Worktree, context, cache, and resource-band provisioning |
| `daemon` | Single-writer authority, commit gate, claims, barriers, WAL replay |
| `shim` | `git` interception, index snapshot, hooks, permit execution |
| `client` | Unix-domain socket RPC and notice cursor |
| `agents` | Agent-first documentation and harness scaffold generator |
| `audit` | Append-only audit log and `RUNNING_REPORT.md` renderer |
| `style` | Terminal presentation: colour gating, headers, aligned key/value blocks |
| `mcp` | MCP JSON-RPC stdio transport and tools |
| `ui` | Embedded HTTP/SSE Mission Control server |
| `cli` | Command surface and session child environment |

## State layout

```text
.scratchpost/
├── config.json          # mode, barrier scope, port bands, ui_port
├── ledger.wal           # append-only recovery source (authoritative)
├── ledger.mmap          # double-buffered seqlock snapshot (read path)
├── audit.log            # JSONL coordination audit trail
├── bulletin.md          # mutation broadcast for peers
├── daemon.lock          # flock guard, one daemon per master folder
├── hooks/               # managed core.hooksPath
├── bin/                 # sp, scratchpostd, git shim
├── run/
│   ├── endpoint         # Unix socket path
│   ├── token            # capability token, mode 0600
│   └── daemon.pid
└── sessions/
    └── <agent>/
        ├── workspace/   # physical session root
        └── index-*.snapshot
```

The Unix socket lives at `/tmp/sp/<uid>/<workspace-hash>.sock`, outside the
workspace, so a long path cannot exceed the socket path limit.

## The commit gate

The gate is the reason the project exists. It runs in two places, so an agent
that calls the real `git` binary directly is still stopped.

```mermaid
sequenceDiagram
    participant A as Agent
    participant S as git shim
    participant D as scratchpostd
    participant G as real git

    A->>S: git commit -m "..."
    S->>S: copy index to immutable snapshot
    S->>D: commit.prepare(agent, repo, branch, index_tree, head_oid, staged_paths)
    D->>D: parse staged tree with rule engines
    D->>D: compare against sequence claims + merge-base
    alt collision
        D-->>S: allowed=false + ConflictReport
        S-->>A: exit 1, SP_BLOCKED v1 + SP_CONFLICT_JSON
    else clean
        D-->>S: allowed=true + CommitPermit
        S->>G: git commit with GIT_INDEX_FILE=snapshot
        G-->>S: exit 0
        S->>D: commit.record(permit_id, commit_oid, tree_oid)
        S-->>A: exit 0
    end
```

The permit is bound to the exact tree that was validated. If the index changes
between validation and execution, the permit no longer matches and the commit is
rejected — this is the TOCTOU defence.

### Invocation surface

The gate only holds if every path into `git` reaches it. The shim therefore:

- **Resolves the subcommand, not `argv[1]`.** Global options (`-c`, `-C`,
  `--git-dir`, `--no-pager`, `--attr-source`, `--exec-path`, …) precede the
  subcommand and their values are consumed, so `git --attr-source HEAD commit`
  is recognised as a commit. Treating `argv[1]` as the subcommand silently
  downgraded those invocations to unmanaged `git`.
- **Refuses config that relocates the gate.** `-c core.hooksPath=…`,
  `-c alias.ci=commit`, `-c include.path=…`, `--config-env=core.hooksPath=…`,
  and `safe.*` are rejected; identity config (`user.name`, `commit.gpgsign`, …)
  stays allowed. The same keys are refused on `git config` writes.
- **Pins the hook path in the real-Git environment.** `core.hooksPath` is set
  through `GIT_CONFIG_COUNT/KEY_0/VALUE_0`, and `GIT_CONFIG_PARAMETERS`,
  `GIT_CONFIG`, `GIT_CONFIG_GLOBAL`, and `GIT_CONFIG_SYSTEM` are removed, because
  any of them outranks the pin and an `include.path` inside them can redirect
  the hook. The hook is what catches an agent that reaches the real binary.
- **Gates against the repository the invocation names.** `-C <dir>` and
  `--git-dir=<dir>` resolve the target repo and the commit is validated against
  it, provided it stays inside the session workspace.

### The push guard

The push guard resolves the **destination** of each refspec instead of the
current branch. `git push origin main` and `git push origin HEAD:main` both land
on the canonical branch; a `+` force marker is stripped before comparing, and
`--all`/`--mirror`/`--branches` are treated as writing every branch. Pushes to
the agent's own session branch remain allowed.

### Path claims at the gate

`Mandatory` path claims are enforced by the gate. `conflicting_path_claim`
finds another agent's live claim whose path equals, or is a path prefix of, a
changed path, and both `commit.prepare` (the shim) and `commit.validate` (the
hook) block with `SP_INTENT_CONFLICT` and `evidence.kind = "path_claim"`.
Advisory claims are informational and never block.

## Ledger

State is written only by `scratchpostd`:

- **WAL** (`.scratchpost/ledger.wal`) — append-only, the recovery source. Replayed
  on daemon start.
- **mmap snapshot** (`.scratchpost/ledger.mmap`) — double-buffered seqlock. Readers
  never block and never take a lock; a torn read is detected by the sequence
  counter and retried.

Status reads are ~2.9 ms. The daemon runs a fixed 16-thread RPC pool; it never
spawns a thread per connection.

## Coordination modes

| Mode | Behaviour |
|---|---|
| `fcfs` | First-come-first-serve. A commit is admitted as soon as it validates; peers are notified to rebase. |
| `barrier-stacked` | Agents arriving at a barrier wait for their conflict component. The daemon orders commits and assigns stacked sequence keys. |
| `barrier-integration` | All agent branches merge into one consolidated `integration/<feature>` branch per repository. |

Barrier scope is `workspace` (all agents) or `component` (only agents touching
overlapping paths), so orthogonal agents never wait on each other.

## Design contracts

The full architecture, failure-mode analysis, wire protocol, ledger schema, and
passive conflict prompt contract are in
[SCRATCHPOST_RFC.md](../SCRATCHPOST_RFC.md). Internal modules use
systems-engineering terminology; the ScratchPost name and tagline are the only
product-level metaphor.
