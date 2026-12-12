# Changelog

All notable changes to ScratchPost are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project adheres
to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- **`git commit` behind a global option is gated again.** The shim compared
  `argv[1]` against `commit`/`push`, so `git -c user.email=… commit`,
  `git --no-pager commit`, and `git --attr-source HEAD commit` fell through to
  the ungated real `git`; the pre-commit hook then blamed a login shell for a
  bypass the shim had caused. Subcommand detection now skips global options and
  consumes their values.

- **`-c core.hooksPath=…` no longer bypasses the gate.** The shim issued a
  permit and then ran real `git` with the caller's hook path, so no hook ever
  verified the permit. Command-line config that relocates or replaces the gate
  (`core.hooksPath`, `core.fsmonitor`, `core.worktree`, `core.editor`,
  `alias.*`, `include.*`, `includeIf.*`, `safe.*`, `url.*`, and
  `--config-env`) is now rejected, `git config` writes to those keys are
  refused, and the real-Git environment strips
  `GIT_CONFIG_PARAMETERS`/`GIT_CONFIG`/`GIT_CONFIG_GLOBAL`/`GIT_CONFIG_SYSTEM`
  while pinning `core.hooksPath` to the managed hooks.

- **The push guard reads the refspec destination.** It compared only the
  current branch name, so `git push -f origin HEAD:main` force-pushed the
  canonical branch. It now resolves each refspec destination (including the
  `+main` force form) and refuses `--all`/`--mirror`/`--branches`.

- **Mandatory path claims are enforced by the commit gate.** `sp claim` with
  `--strength mandatory` and the MCP `sp_claim` tool documented that the gate
  enforces mandatory claims, but no commit path consulted `path_claims`, so the
  promise was empty. Both `commit.prepare` and `commit.validate` now block with
  `SP_INTENT_CONFLICT` (`evidence.kind = "path_claim"`) when a commit touches a
  path another agent has claimed as mandatory. Advisory claims remain
  informational.

- **`git -C <dir> commit` is gated against that repository** instead of being
  refused outright; the resolved repository must stay inside the session
  workspace.

### Added

- **`scripts/gate-audit.sh`** runs 27 adversarial commit-gate and push-guard
  checks (global options, config redirection, duplicate sequence ids, refspec
  pushes, path claims) against a throwaway workspace.

## [0.3.0] — 2026-12-07

Field-driven release. Telemetry from eleven production chats showed 134 lease
expiries against 13 commits: agents were losing work to the tool built to
protect it. Leases now follow activity, and the daemon no longer stalls under
concurrent load.

### Added

- **`sp env --agent <name>`** prints the session environment as a
  `source`-able snippet (`--json` for machine use). A child process cannot
  change its parent shell, so `sp run` and `sp shell` could never export
  `SP_PORT_BASE` and friends to the interactive shell that started them;
  `eval "$(sp env --agent <name>)"` closes that gap.

- **`RUNNING_REPORT.md` reports per-agent lease health.** A table of leases
  expired, revives, commits, and blocks makes the "fighting its own session"
  pattern visible at a glance; a row of zeroes is omitted.

### Fixed

- **Leases renew on activity.** The lease was only extended by the heartbeat
  thread inside a running `sp run` child. An agent that read code for twenty
  minutes between two `sp run` calls lost its session mid-task. Any
  authenticated call from an active session now renews its lease, so liveness
  tracks real activity rather than process lifetime.
- **A hand-edited `config.json` is no longer overridden by the WAL.** Replay
  adopted the last `sp config` of a previous run over the file on disk, so
  changing `lease_timeout_ms` or `mode` by editing the file had no effect.
- **A panicking request no longer degrades the daemon.** A panic unwound out of
  a worker's accept loop, permanently losing a worker, and poisoned the shared
  mutex for every later call; clients saw the bound-but-unserved socket as
  `SP_TRANSPORT_TIMEOUT`. Requests are now contained per call and a poisoned
  mutex is recovered rather than wedging.
- **`snapshot()` no longer shells out to git on every RPC.** The
  `has_unpreserved_work` probe spawns two `git` processes per session, and the
  snapshot is rebuilt on nearly every call. The probe is now memoised for two
  seconds, cutting `status` from ~171 ms to ~0.2 ms with eight live sessions.
- **Transient transport failures are retried.** Reads retry with backoff and
  restart a cold daemon instead of failing hard; mutating calls deliberately do
  not, to avoid double-applying a claim or commit.
- **`fcfs` scaffolds no longer instruct a barrier arrival.** Agents were told to
  call `sp barrier arrive` in a mode with no barriers, costing a no-op round
  trip.

## [0.2.0] — 2026-11-18

Reliability release driven by two production agents that ran ScratchPost
against a real multi-service workspace. The headline fix is that a lease
expiring mid-task no longer destroys uncommitted work.

### Added

- **The installer verifies the release checksum.** It downloads the published
  `.sha256` alongside the binary and refuses to install on a mismatch, so a
  corrupt or tampered download cannot reach `$PATH`. `SP_REQUIRE_CHECKSUM=1`
  additionally refuses releases that publish no checksum. Falls back to
  `sha256sum`, `shasum`, or `openssl`.

### Fixed

- **Re-attaching no longer destroys uncommitted work.** A lease can expire while
  an agent is still mid-task. `sp run` used to re-provision the session, wiping
  the workspace and minting a new branch and session id. An expired session whose
  workspace is still on disk is now revived in place, so the branch, port band
  and session id stay stable across re-attaches. A `session-revived` notice is
  recorded when the workspace still holds unpreserved work.
- **`sp evict` now reclaims disk and unregisters worktrees.** It previously only
  marked the session abandoned, leaving the workspace and its `git worktree`
  registrations behind; those stale registrations later blocked
  `git worktree add` and `gh pr checkout` for other agents. Eviction now removes
  the worktrees, deletes the session directory, and reports `reclaimed_bytes`.
- **Single-repository workspaces unregister their worktree on teardown.** The
  `relative_path == "."` case was skipped, leaving a prunable registration.
- **Gitignored local configuration is copied into new worktrees.** A worktree
  only materialises tracked files, so `application-dev.yaml`, `.env` and local
  keystores were absent and services failed with errors that looked like code
  bugs (`UnknownHostException: ${DB_HOST}`). Ignored files matching a narrow
  config heuristic are now copied in, and the list is written to
  `local-config.txt` in the session directory.
- **Compose files that pin `container_name:` are reported at attach time.**
  `COMPOSE_PROJECT_NAME` cannot isolate containers pinned by name, so two
  sessions silently share the same database. The daemon now emits a
  `compose-isolation-degraded` warning naming the offending files and containers.
- **`sp status` reports lease state.** Sessions now carry `lease_remaining_ms`
  and `has_unpreserved_work`, and the human view shows the remaining lease and
  flags unpreserved work, so "idle" is distinguishable from "has work in flight".
- **Actionable errors for unattached sessions and bypassed shims.**
  `SP_SESSION_NOT_ATTACHED` now names the `sp run` invocation that fixes it, and
  `SP_GIT_INVOCATION_REJECTED` on push explains that a login shell (`bash -lc`)
  reset `PATH` past the managed git shim.

## [0.1.0] — 2026-11-16

First public release. ScratchPost is a single-binary Rust workspace coordinator
for parallel coding agents.

### Added

**Isolation**

- Per-agent physical session workspaces under
  `.scratchpost/sessions/<agent>/workspace/`, each with isolated `git worktree`
  instances sharing one object database (`gc.auto=0`).
- Copy-on-write root context files (`clonefile` on APFS, `FICLONE` on Linux,
  hardlink fallback).
- Deterministic resource bands per session: `SP_PORT_BASE`, `SERVER_PORT`,
  `COMPOSE_PROJECT_NAME`, `TMPDIR`, and per-session `MAVEN_OPTS`,
  `GRADLE_USER_HOME`, `npm_config_cache`, `CARGO_TARGET_DIR`.

**The commit gate**

- TOCTOU-safe gate: the shim snapshots the index, the daemon validates the
  immutable tree, and the issued `CommitPermit` is bound to that exact tree.
- Managed `core.hooksPath` re-checks inside Git, so a direct call to the real
  `git` binary is still rejected.
- Deterministic Liquibase `<changeSet id>` and Flyway `V<n>__` sequence
  extraction and allocation.
- `SP_BLOCKED v1` stderr contract with an `EVIDENCE` block, copy-pasteable
  `RESOLUTION` steps, and a single-line `SP_CONFLICT_JSON={...}` footer
  (`sp.conflict.v1`).

**Coordination**

- Three modes: `fcfs`, `barrier-stacked`, `barrier-integration`.
- Barrier scope `workspace` or `component`, so orthogonal agents never wait on
  each other.
- Advisory and mandatory path claims with TTL.
- Lease expiry and operator eviction for abandoned sessions.
- Mutation broadcast to peers on every commit.

**Interfaces**

- `sp` CLI: `init`, `daemon`, `shell`, `run`, `status`, `claims`, `claim`,
  `notices`, `instructions`, `config`, `barrier`, `sequence`, `resequence`,
  `sync`, `evict`, `ui`, `--mcp`.
- `sp --mcp`: MCP JSON-RPC over stdio with `sp_status`, `sp_claim`,
  `sp_barrier_arrive`, `sp_commit`, `sp_notices`, `sp_sequence_next`,
  `sp_resequence`, `sp_sync`, `sp_config_set`, `sp_evict`. Blocked tools return
  `isError: true` with the identical conflict contract in `structuredContent`.
- `sp ui`: embedded Mission Control dashboard over HTTP + SSE on
  `127.0.0.1:19200`. No external assets, no CDN.

**Agent-first scaffolding**

- `sp init` generates `scratchpost-agent-prompt.md` (paste once into any agent
  chat), `AGENT_INSTRUCTIONS.md`, `.cursorrules`,
  `.github/copilot-instructions.md`, and `.claude/skills/scratchpost/`.
- `RUNNING_REPORT.md`: a live audit ledger the daemon rewrites on every
  coordination action, so a developer can see what happened while they were away.

**Distribution**

- `install.sh`: one-line installer with OS/arch detection, binary magic-byte
  verification, and `/usr/local/bin` → `~/.local/bin` fallback.

### Performance

- Stripped release binary: 889,536 bytes (869 KB) on macOS arm64, ~1.13 MB on
  Linux x86_64 (glibc links more than libSystem).
- Daemon RSS: ~3.6 MB idle, ~4.5 MB with ten concurrent agents.
- Seqlock mmap status reads: ~2.9 ms.
- Zero external LLM API calls.

### Known limitations

- The commit gate adds ~105 ms p50 to a commit (atomic subprocess plumbing and
  WAL fsync). This is above the original 50 ms target and is documented honestly
  in [DEMO_REPORT.md](DEMO_REPORT.md).
- `git commit --no-verify` bypasses hooks, as with any user-level Git hook. Run
  agents inside `sp shell`.
- No kernel-level sandboxing. ScratchPost coordinates cooperating agents; it does
  not contain hostile ones.
- **Windows is not supported.** The source does not compile for
  `x86_64-pc-windows-msvc`; the IPC layer, daemon lock, token permissions, and
  `git` shim all use Unix-only APIs. macOS and Linux only. See
  [README.md § Platform support](README.md#platform-support).

[Unreleased]: https://github.com/saksham-sin/scratchpost/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/saksham-sin/scratchpost/releases/tag/v0.3.0
[0.2.0]: https://github.com/saksham-sin/scratchpost/releases/tag/v0.2.0
[0.1.0]: https://github.com/saksham-sin/scratchpost/releases/tag/v0.1.0
