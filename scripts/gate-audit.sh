#!/usr/bin/env bash
# Adversarial audit of the commit gate and push guard.
#
# Every check here is a git invocation that a busy agent might plausibly use and
# that must still be gated. The script builds its own throwaway workspace so it
# never touches a real one, and it asserts on the *effect* (did a commit land?)
# rather than only on the wording of the rejection.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

FAILURES=0
CHECKS=0

pass() {
  CHECKS=$((CHECKS + 1))
  printf '  ok: %s\n' "$*"
}

fail() {
  CHECKS=$((CHECKS + 1))
  FAILURES=$((FAILURES + 1))
  printf '  FAIL: %s\n' "$*" >&2
}

echo "==> building release binary"
cargo build --release --quiet || {
  echo "gate-audit: build failed" >&2
  exit 1
}
BIN="$ROOT/target/release/sp"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/sp-gate-audit.XXXXXX")"
MASTER="$TMP/workspace"
cleanup() {
  if [ -n "${DAEMON_PID:-}" ]; then
    kill "$DAEMON_PID" >/dev/null 2>&1 || true
    wait "$DAEMON_PID" >/dev/null 2>&1 || true
  fi
  rm -rf "$TMP"
}
trap cleanup EXIT

sp() { SP_MASTER_ROOT="$MASTER" "$BIN" "$@"; }

echo "==> provisioning a throwaway workspace"
mkdir -p "$MASTER/auth-service"
git -C "$MASTER/auth-service" init -q -b main
git -C "$MASTER/auth-service" config user.name "gate audit"
git -C "$MASTER/auth-service" config user.email "audit@scratchpost.local"
git -C "$MASTER/auth-service" config commit.gpgsign false
cat >"$MASTER/auth-service/dbchangelog.xml" <<'XML'
<databaseChangeLog>
  <changeSet id="100" author="base">
    <sql>select 100;</sql>
  </changeSet>
</databaseChangeLog>
XML
printf 'repository auth-service\n' >"$MASTER/auth-service/README.md"
git -C "$MASTER/auth-service" add .
git -C "$MASTER/auth-service" commit -q -m "initial auth-service"

git init -q --bare "$TMP/remote.git"
git -C "$MASTER/auth-service" remote add origin "$TMP/remote.git"

sp init >"$TMP/init.out" 2>&1 || {
  cat "$TMP/init.out" >&2
  echo "gate-audit: sp init failed" >&2
  exit 1
}
grep -q "discovered 1 repository" "$TMP/init.out" || fail "workspace discovery"
DAEMON_PID="$(sp status --json 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)["daemon_pid"])')"
[ -n "$DAEMON_PID" ] && pass "daemon ready (pid $DAEMON_PID)" || fail "daemon not ready"

# Adds a changeSet with the given id to a session's copy of the changelog.
add_changeset() {
  local path="$1" author="$2" key="$3"
  python3 - "$path" "$author" "$key" <<'PY'
from pathlib import Path
import sys

path, author, key = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
marker = "</databaseChangeLog>"
block = (
    f'  <changeSet id="{key}" author="{author}">\n'
    f'    <sql>select {key};</sql>\n'
    "  </changeSet>\n"
    "</databaseChangeLog>"
)
text = path.read_text()
if marker not in text:
    raise SystemExit(f"missing {marker} in {path}")
path.write_text(text.replace(marker, block, 1))
PY
}

# Runs a body inside a fresh agent session; returns the combined output,
# notices included, so a permit notice can prove the commit went through the gate.
in_session() {
  local agent="$1" body="$2"
  sp run --agent "$agent" -- bash -c "$body" 2>&1
}

# Classifies a commit attempt: gated (permit issued), blocked, or bypassed.
verdict() {
  local out="$1"
  if printf '%s' "$out" | grep -q 'SP_BLOCKED v1'; then
    echo blocked
  elif printf '%s' "$out" | grep -q 'commit-permit'; then
    echo gated
  else
    echo bypassed
  fi
}

echo "==> commit gate: global options before the subcommand"
# Each invocation is a normal git command that must reach the gate, not fall
# through to the real binary.
i=0
for form in \
  "-c user.email=audit@scratchpost.local" \
  "-c user.name=audit -c user.email=audit@scratchpost.local" \
  "--no-pager" \
  "-C ." \
  "--attr-source HEAD"; do
  i=$((i + 1))
  out="$(in_session "glob$i" "
    cd \"\$SP_SESSION_ROOT/auth-service\"
    git config user.name audit; git config user.email audit@scratchpost.local
    echo x > glob.txt; git add glob.txt
    git $form commit -m 'global option form' 2>&1
  ")"
  case "$(verdict "$out")" in
    gated) pass "gated: git $form commit" ;;
    blocked) pass "rejected: git $form commit" ;;
    *) fail "ungated: git $form commit => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')" ;;
  esac
done

echo "==> commit gate: config that redirects the managed hook"
for cfg in \
  "core.hooksPath=/tmp/nowhere" \
  "alias.zz=commit" \
  "include.path=/tmp/nowhere.cfg" \
  "safe.bareRepository=all"; do
  out="$(in_session cfg "
    cd \"\$SP_SESSION_ROOT/auth-service\"
    echo x > cfg.txt; git add cfg.txt
    git -c '$cfg' commit -m 'redirect form' 2>&1
  ")"
  case "$(verdict "$out")" in
    blocked) pass "rejected: git -c $cfg commit" ;;
    *) fail "not rejected: git -c $cfg commit => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')" ;;
  esac
done

out="$(in_session envredirect "
  cd \"\$SP_SESSION_ROOT/auth-service\"
  mkdir -p .nohooks && printf '#!/bin/sh\nexit 0\n' > .nohooks/pre-commit && chmod +x .nohooks/pre-commit
  echo x > env.txt; git add env.txt
  GIT_CONFIG_PARAMETERS=\"'core.hookspath'='\$PWD/.nohooks'\" git commit -m 'env redirect' 2>&1
")"
case "$(verdict "$out")" in
  blocked) pass "rejected: GIT_CONFIG_PARAMETERS hook redirect" ;;
  gated) pass "gated: GIT_CONFIG_PARAMETERS hook redirect (env stripped, hook still verified)" ;;
  *) fail "bypassed: GIT_CONFIG_PARAMETERS hook redirect => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')" ;;
esac

out="$(in_session hookwrite "
  cd \"\$SP_SESSION_ROOT/auth-service\"
  git config core.hooksPath /tmp/nowhere 2>&1
")"
case "$(verdict "$out")" in
  blocked) pass "rejected: git config core.hooksPath rewrite" ;;
  *) fail "not rejected: git config core.hooksPath rewrite => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')" ;;
esac

echo "==> the managed hook rejects direct real-git commits"
# The documented contract for an agent that resolves a different git binary
# (login shell, hardcoded path): the managed hook still rejects it. The hook is
# the second half of the gate and must not be skippable via the shim's absence.
out="$(in_session directgit '
  cd "$SP_SESSION_ROOT/auth-service"
  echo x > direct.txt; git add direct.txt
  /usr/bin/git commit -m "direct real git" 2>&1
')"
case "$(verdict "$out")" in
  blocked) pass "blocked: direct real git commit" ;;
  *) fail "bypassed: direct real git commit => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')" ;;
esac

echo "==> commit gate: duplicate sequence id is still blocked"
in_session seq1 '
  cd "$SP_SESSION_ROOT/auth-service"
  echo a > a.txt; git add a.txt
  git commit -m "seq1 baseline" >/dev/null 2>&1
' >/dev/null
in_session seq1 'cd "$SP_SESSION_ROOT/auth-service" && true' >/dev/null
add_changeset "$MASTER/.scratchpost/sessions/seq1/workspace/auth-service/dbchangelog.xml" seq1 200
in_session seq1 '
  cd "$SP_SESSION_ROOT/auth-service"
  git add dbchangelog.xml
  git commit -m "seq1 adds 200"
' >/dev/null
in_session seq2 'cd "$SP_SESSION_ROOT/auth-service" && true' >/dev/null
add_changeset "$MASTER/.scratchpost/sessions/seq2/workspace/auth-service/dbchangelog.xml" seq2 200
out="$(in_session seq2 '
  cd "$SP_SESSION_ROOT/auth-service"
  git add dbchangelog.xml
  git commit -m "seq2 adds 200" 2>&1
')"
if printf '%s' "$out" | grep -q 'SP_SEQUENCE_COLLISION'; then
  pass "blocked: duplicate changeSet id 200"
else
  fail "duplicate changeSet id 200 was not blocked => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')"
fi

echo "==> commit gate: arguments that bypass the index snapshot"
for bad in "--no-verify" "-a" "--all"; do
  out="$(in_session "badarg" "
    cd \"\$SP_SESSION_ROOT/auth-service\"
    echo x > bad.txt; git add bad.txt
    git commit $bad -m 'bad arg' 2>&1
  ")"
  case "$(verdict "$out")" in
    blocked) pass "rejected: git commit $bad" ;;
    *) fail "not rejected: git commit $bad => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')" ;;
  esac
done

echo "==> commit gate: git -C <dir> commits into the session worktree only"
out="$(in_session subdir '
  cd "$SP_SESSION_ROOT/auth-service"
  mkdir -p nested && echo x > nested/n.txt && git add nested/n.txt
  git -C nested commit -m "committed via -C subdir" 2>&1
')"
case "$(verdict "$out")" in
  gated) pass "gated: git -C nested commit" ;;
  blocked) fail "git -C nested commit was refused; it should be gated against the session worktree" ;;
  *) fail "ungated: git -C nested commit => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')" ;;
esac
master_dirty="$(git -C "$MASTER/auth-service" status --porcelain)"
[ -z "$master_dirty" ] && pass "master checkout untouched" || fail "master checkout was modified: $master_dirty"

echo "==> the SP_SEQUENCE_COLLISION repair loop"
add_changeset "$MASTER/.scratchpost/sessions/seq2/workspace/auth-service/dbchangelog.xml" seq2 200
out="$(in_session seq2 '
  cd "$SP_SESSION_ROOT/auth-service"
  git add dbchangelog.xml
  git commit -m "seq2 retries 200" 2>&1
')"
case "$(verdict "$out")" in
  blocked) pass "blocked again: duplicate id 200" ;;
  *) fail "retry was not blocked => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')" ;;
esac
sp resequence --agent seq2 --file auth-service/dbchangelog.xml --from 200 --to 201 >"$TMP/reseq.out" 2>&1
if [ $? -eq 0 ] && grep -q '201' "$MASTER/.scratchpost/sessions/seq2/workspace/auth-service/dbchangelog.xml"; then
  pass "sp resequence rewrote 200 to 201"
else
  fail "sp resequence failed: $(tail -2 "$TMP/reseq.out" | tr '\n' ' ')"
fi
out="$(in_session seq2 '
  cd "$SP_SESSION_ROOT/auth-service"
  git commit -m "seq2 with resequenced 201" 2>&1
')"
case "$(verdict "$out")" in
  gated) pass "allowed: retry after sp resequence" ;;
  *) fail "retry after resequence failed => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')" ;;
esac

echo "==> push guard"
out="$(in_session push '
  cd "$SP_SESSION_ROOT/auth-service"
  git push -f origin HEAD:main 2>&1
')"
if printf '%s' "$out" | grep -q 'SP_GIT_INVOCATION_REJECTED'; then
  pass "blocked: git push -f origin HEAD:main"
else
  fail "not blocked: git push -f origin HEAD:main => $(printf '%s' "$out" | tail -2 | tr '\n' ' ')"
fi
out="$(in_session push '
  cd "$SP_SESSION_ROOT/auth-service"
  git push -f origin HEAD 2>&1
')"
if printf '%s' "$out" | grep -q 'SP_GIT_INVOCATION_REJECTED'; then
  fail "over-blocked: git push -f origin HEAD (own session branch)"
else
  pass "allowed: git push -f origin HEAD (own session branch)"
fi

echo "==> mandatory path claims are enforced"
sp run --agent claimer -- /usr/bin/true >/dev/null 2>&1
sp claim --agent claimer --repo auth-service --path db/migration --strength mandatory >/dev/null 2>"$TMP/claim.err" || {
  cat "$TMP/claim.err" >&2
  fail "could not create a mandatory claim"
}
out="$(in_session claimvictim '
  cd "$SP_SESSION_ROOT/auth-service"
  mkdir -p db/migration && echo x > db/migration/V60__x.sql
  git add db/migration/V60__x.sql
  git commit -m "touches a claimed path" 2>&1
')"
if printf '%s' "$out" | grep -q 'path_claim'; then
  pass "blocked: commit touching a mandatory path claim"
else
  fail "mandatory path claim not enforced => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')"
fi
sp claim --release --agent claimer --repo auth-service --path db/migration >/dev/null 2>&1
out="$(in_session claimvictim '
  cd "$SP_SESSION_ROOT/auth-service"
  git commit -m "touches the formerly claimed path" 2>&1
')"
case "$(verdict "$out")" in
  gated) pass "allowed: commit after the claim was released" ;;
  *) fail "commit still blocked after release => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')" ;;
esac

sp run --agent advisory -- /usr/bin/true >/dev/null 2>&1
sp claim --agent advisory --repo auth-service --path db/advisory --strength advisory >/dev/null 2>&1
out="$(in_session advisoryvictim '
  cd "$SP_SESSION_ROOT/auth-service"
  mkdir -p db/advisory && echo y > db/advisory/keep.sql
  git add db/advisory/keep.sql
  git commit -m "touches an advisory claim" 2>&1
')"
case "$(verdict "$out")" in
  gated) pass "allowed: advisory claim does not block" ;;
  *) fail "advisory claim blocked a commit => $(printf '%s' "$out" | tail -3 | tr '\n' ' ')" ;;
esac

echo
if [ "$FAILURES" -eq 0 ]; then
  printf 'gate-audit: %d checks passed\n' "$CHECKS"
  exit 0
fi
printf 'gate-audit: %d of %d checks FAILED\n' "$FAILURES" "$CHECKS" >&2
exit 1
