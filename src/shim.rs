use crate::client;
use crate::git_engine;
use crate::prompt;
use crate::protocol::{CommitDecision, ConflictReport};
use crate::workspace;
use serde_json::json;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Build a real-git invocation. When `master` is known, the managed hooks are
/// pinned as `core.hooksPath` so an agent cannot redirect the second half of
/// the gate; `None` is used for invocations that cannot commit (e.g. `git
/// status`) and therefore cannot bypass it.
fn real_git_command(master: Option<&Path>) -> Command {
    let mut cmd = Command::new(git_engine::real_git());
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_PAGER", "cat")
        .env("LC_ALL", "C");
    if let Some(master) = master {
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.hooksPath")
            .env("GIT_CONFIG_VALUE_0", workspace::hooks_dir(master));
    }
    // A caller-supplied `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG`, or
    // `GIT_CONFIG_GLOBAL` outranks the count/key/value pin above, and an
    // `include.path` in any of them can point hooks elsewhere. Drop them so the
    // managed hook cannot be redirected through the environment.
    cmd.env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    cmd
}

fn exec_real_git(args: &[String]) -> i32 {
    let master = std::env::var("SP_MASTER_ROOT").ok().map(PathBuf::from);
    let mut cmd = real_git_command(master.as_deref());
    cmd.args(args);
    match cmd.status() {
        Ok(status) => status.code().unwrap_or(2),
        Err(err) => {
            eprintln!("scratchpost: cannot execute git: {err}");
            2
        }
    }
}

fn session_context() -> Option<(PathBuf, PathBuf, String)> {
    let agent = std::env::var("SP_AGENT").ok()?;
    let master = std::env::var("SP_MASTER_ROOT").ok().map(PathBuf::from)?;
    let session_root = std::env::var("SP_SESSION_ROOT").ok().map(PathBuf::from)?;
    Some((
        workspace::canonical(&master),
        workspace::canonical(&session_root),
        agent,
    ))
}

fn print_plain_block(code: &str, message: &str) -> i32 {
    eprintln!("SP_BLOCKED v1 code={code} conflict_id=0000000000000000");
    eprintln!("{message}");
    eprintln!("Exit status: 1");
    1
}

fn repo_relative(repo_root: &Path, session_root: &Path) -> Option<String> {
    let relative = repo_root.strip_prefix(session_root).ok()?;
    if relative.as_os_str().is_empty() {
        Some(".".to_string())
    } else {
        Some(relative.to_string_lossy().replace('\\', "/"))
    }
}

/// Resolve the repository a `git commit` targets, honouring `-C <dir>` and
/// `--git-dir=<dir>` global options. Everything else resolves from the cwd.
fn commit_repo_root(args: &[String], cwd: &Path) -> Result<PathBuf, String> {
    let mut dir = cwd.to_path_buf();
    let mut git_dir: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "-C" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| "`git -C` requires a directory argument".to_string())?;
            dir = if Path::new(value).is_absolute() {
                PathBuf::from(value)
            } else {
                dir.join(value)
            };
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--git-dir=") {
            git_dir = Some(PathBuf::from(value));
            index += 1;
        } else if let Some(value) = arg.strip_prefix("-C") {
            if value.is_empty() {
                return Err("`git -C` requires a directory argument".to_string());
            }
            dir = if Path::new(value).is_absolute() {
                PathBuf::from(value)
            } else {
                dir.join(value)
            };
            index += 1;
        } else {
            break;
        }
    }
    if let Some(git_dir) = git_dir {
        // `--git-dir` names the .git directory itself; the worktree root is its
        // parent, which is what every downstream `git -C`/rev-parse expects.
        let root = git_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| dir.clone());
        return Ok(workspace::canonical(&root));
    }
    Ok(git_engine::discover_root(&dir)
        .map(|root| workspace::canonical(&root))
        .unwrap_or_else(|| workspace::canonical(&dir)))
}

/// Reject writes to the repository config that would disable the gate.
///
/// The hook is the last line of defence when a command reaches the real git
/// binary without going through this shim. Redirecting `core.hooksPath` in
/// `.git/config` makes git look for hooks that are not there, so the guard has
/// to cover the write, not just the invocation.
fn forbidden_config_write(args: &[String]) -> Option<String> {
    if crate::git_engine::subcommand(args) != Some("config") {
        return None;
    }
    let mut read = false;
    let mut keys = Vec::new();
    for arg in args.iter().skip(1) {
        if arg.starts_with('-') {
            if matches!(
                arg.as_str(),
                "--get"
                    | "--get-all"
                    | "--get-regexp"
                    | "--list"
                    | "-l"
                    | "--get-urlmatch"
                    | "--get-color"
                    | "--get-colorbool"
            ) {
                read = true;
            }
            continue;
        }
        keys.push(arg);
    }
    if read || keys.is_empty() {
        return None;
    }
    // `git config <key> [<value>]`; a lone key is a read.
    if keys.len() < 2 {
        return None;
    }
    let key = keys[0].to_ascii_lowercase();
    if forbidden_config_key(&key) {
        return Some(format!(
            "changing `{key}` in this session would disable the ScratchPost commit gate; ask the operator to change it outside the session."
        ));
    }
    None
}

/// Reject command-line config that could disable or redirect the gate.
///
/// The gate has two halves: this shim asking the daemon, and the managed hook
/// re-verifying the permit inside real git. Anything that relocates the hook
/// path, replaces a command with an alias, or pulls in another config file lets
/// the second half be skipped, so the invocation is refused rather than
/// silently downgraded. Identity config (`user.name`, `user.email`,
/// `commit.gpgsign`, …) stays allowed: a normal commit needs it.
fn forbidden_config(args: &[String]) -> Option<String> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let pair = if arg == "-c" {
            let Some(value) = args.get(index + 1) else {
                return Some("`git -c` requires a key=value argument".to_string());
            };
            index += 2;
            Some(value.clone())
        } else if let Some(value) = arg.strip_prefix("-c") {
            index += 1;
            Some(value.to_string())
        } else if arg == "--config-env" {
            let Some(value) = args.get(index + 1) else {
                return Some("`git --config-env` requires a name=envvar argument".to_string());
            };
            index += 2;
            Some(value.clone())
        } else if let Some(value) = arg.strip_prefix("--config-env=") {
            index += 1;
            Some(value.to_string())
        } else {
            index += 1;
            None
        };
        let Some(pair) = pair else { continue };
        let key = pair.split('=').next().unwrap_or(&pair).to_ascii_lowercase();
        if forbidden_config_key(&key) {
            return Some(format!(
                "`git {key}` would bypass the managed ScratchPost commit gate; run the command without it."
            ));
        }
    }
    None
}

fn forbidden_config_key(key: &str) -> bool {
    [
        "core.hookspath",
        "core.fsmonitor",
        "core.worktree",
        "core.editor",
        "alias.",
        "include.",
        "includeif.",
        "safe.",
        "url.",
        "sequence.editor",
    ]
    .iter()
    .any(|prefix| key.starts_with(prefix))
}

fn is_canonical_branch(name: &str) -> bool {
    matches!(
        name,
        "main" | "master" | "refs/heads/main" | "refs/heads/master"
    )
}

/// The canonical branch a push would write to, if any.
///
/// `git push origin main` and `git push origin HEAD:main` both land on `main`;
/// checking only the current branch missed the refspec form entirely, so an
/// agent on a session branch could force-overwrite the canonical branch. The
/// `+main` force form and the whole-remote forms (`--all`, `--mirror`) are
/// covered too: a force-push marker must not hide the destination.
fn protected_push_target(args: &[String], current_branch: &str) -> Option<String> {
    let mut mirror = false;
    let mut tokens: Vec<&str> = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--all" | "--mirror" | "--branches" => mirror = true,
            value if value.starts_with('-') => {}
            value => tokens.push(value),
        }
    }
    if mirror {
        return Some("<all branches>".to_string());
    }
    // tokens[0] == "push"; tokens[1] may be the remote, the rest are refspecs.
    let refspecs = tokens.get(2..).unwrap_or(&[]);
    if refspecs.is_empty() {
        return is_canonical_branch(current_branch).then(|| current_branch.to_string());
    }
    for refspec in refspecs {
        let refspec = refspec.trim_start_matches('+');
        let destination = refspec.split(':').next_back().unwrap_or(refspec);
        // A bare `HEAD` (or an empty destination, i.e. `main:`) means "write to
        // the branch of the same name", which is the current branch.
        if destination == "HEAD" || destination.is_empty() {
            if is_canonical_branch(current_branch) {
                return Some(current_branch.to_string());
            }
            continue;
        }
        if is_canonical_branch(destination) {
            return Some(destination.to_string());
        }
    }
    None
}

fn capture_git(repo: &Path, args: &[&str], env: &[(String, String)]) -> Result<String, String> {
    let mut cmd = Command::new(git_engine::real_git());
    cmd.current_dir(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    for (key, value) in env {
        cmd.env(key, value);
    }
    let output = cmd.output().map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn write_tree_from_index(repo: &Path, index_file: &Path) -> Result<String, String> {
    capture_git(
        repo,
        &["write-tree"],
        &[(
            "GIT_INDEX_FILE".to_string(),
            index_file.to_string_lossy().to_string(),
        )],
    )
}

fn copy_index(repo: &Path, destination: &Path) -> Result<(), String> {
    let index = git_engine::git_path(repo, "index").map_err(|err| err.to_string())?;
    if !index.exists() {
        return Err(format!(
            "repository index does not exist: {}",
            index.display()
        ));
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    fs::copy(&index, destination).map_err(|err| err.to_string())?;
    Ok(())
}

/// Identity of the commit being gated: who is committing, where, and onto what.
struct CommitContext<'a> {
    master: &'a Path,
    agent: &'a str,
    repo_root: &'a Path,
    repo_relative: &'a str,
    branch: &'a str,
    head_oid: &'a str,
}

fn prepare_commit(ctx: &CommitContext<'_>, index_tree: &str) -> Result<CommitDecision, String> {
    let staged_paths = if ctx.head_oid.is_empty() {
        git_engine::staged_names(ctx.repo_root).unwrap_or_default()
    } else {
        git_engine::diff_names(ctx.repo_root, ctx.head_oid, index_tree).unwrap_or_default()
    };
    let data = client::call(
        ctx.master,
        "commit.prepare",
        Some(ctx.agent),
        json!({
            "agent": ctx.agent,
            "repo": ctx.repo_relative,
            "branch": ctx.branch,
            "index_tree": index_tree,
            "head_oid": ctx.head_oid,
            "staged_paths": staged_paths
        }),
    )
    .map_err(|err| err.to_string())?;
    serde_json::from_value::<CommitDecision>(data).map_err(|err| err.to_string())
}

fn record_commit(
    master: &Path,
    agent: &str,
    permit_id: &str,
    repo: &Path,
    repo_relative: &str,
    index_tree: &str,
) -> Result<(), String> {
    let commit = git_engine::head_oid_fast(repo)
        .ok_or_else(|| "cannot resolve HEAD after commit".to_string())?;
    let tree = index_tree.to_string();
    client::call(
        master,
        "commit.record",
        Some(agent),
        json!({
            "agent": agent,
            "permit_id": permit_id,
            "commit_oid": commit,
            "tree_oid": tree,
            "repo": repo_relative
        }),
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

fn blocked_report(decision: &CommitDecision) -> Option<&ConflictReport> {
    decision.conflict.as_ref()
}

fn commit_allowed(
    ctx: &CommitContext<'_>,
    index_file: &Path,
    args: &[String],
) -> Result<i32, String> {
    let index_tree = write_tree_from_index(ctx.repo_root, index_file)?;
    let decision = prepare_commit(ctx, &index_tree)?;
    if !decision.allowed {
        if let Some(report) = blocked_report(&decision) {
            eprint!("{}", prompt::render_stderr(report));
        } else {
            eprintln!("SP_BLOCKED v1 code=SP_INTENT_CONFLICT conflict_id=0000000000000000");
            eprintln!("commit blocked by coordination policy");
        }
        return Ok(1);
    }
    let permit = decision
        .permit
        .ok_or_else(|| "daemon allowed commit without issuing a permit".to_string())?;

    let mut cmd = real_git_command(Some(ctx.master));
    cmd.current_dir(ctx.repo_root)
        .args(args)
        .env("GIT_INDEX_FILE", index_file.to_string_lossy().to_string())
        .env("SP_COMMIT_PERMIT", &permit.permit_id)
        .env("SP_MANAGED_GATE", "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let status = cmd.status().map_err(|err| err.to_string())?;
    if status.success() {
        if let Err(err) = record_commit(
            ctx.master,
            ctx.agent,
            &permit.permit_id,
            ctx.repo_root,
            ctx.repo_relative,
            &permit.index_tree,
        ) {
            eprintln!("scratchpost: commit succeeded but ledger recording failed: {err}");
            return Ok(2);
        }
        Ok(0)
    } else {
        let _ = client::call(
            ctx.master,
            "commit.abort",
            Some(ctx.agent),
            json!({"agent": ctx.agent, "permit_id": permit.permit_id}),
        );
        Ok(status.code().unwrap_or(1))
    }
}

pub fn run_git_shim(args: &[String]) -> i32 {
    let Some((master, session_root, agent)) = session_context() else {
        return exec_real_git(args);
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| session_root.clone());
    let cwd = workspace::canonical(&cwd);
    if !cwd.starts_with(&session_root) {
        return print_plain_block(
            "SP_PATH_OUTSIDE_SESSION",
            &format!(
                "git was invoked outside the session workspace.\nrequested: {}\nsession_root: {}\ncd into the session workspace before running git.",
                cwd.display(),
                session_root.display()
            ),
        );
    }
    if let Err(err) = client::ensure_daemon(&master) {
        return print_plain_block(
            "SP_DAEMON_UNAVAILABLE",
            &format!("cannot reach scratchpostd: {err}\nCommit is blocked to preserve coordination state."),
        );
    }
    client::emit_notices(&master, Some(&agent));
    if let Some(reason) = forbidden_config_write(args) {
        return print_plain_block("SP_GIT_INVOCATION_REJECTED", &reason);
    }
    if git_engine::is_commit(args) {
        if args.iter().any(|arg| arg == "--no-verify") {
            return print_plain_block(
                "SP_GIT_INVOCATION_REJECTED",
                "`git commit --no-verify` is not permitted in a ScratchPost session.",
            );
        }
        if args.iter().any(|arg| arg == "-a" || arg == "--all") {
            return print_plain_block(
                "SP_GIT_INVOCATION_REJECTED",
                "commit arguments that bypass the immutable index snapshot are not permitted; stage files explicitly.",
            );
        }
        // `-c core.hooksPath=...` (or any `-c` at all on commit) lets the caller
        // point git away from the managed hooks, which is how the commit gate
        // gets silently skipped: the shim issues a permit, then real git runs
        // with the caller's hook path and no hook verifies the permit.
        if let Some(reason) = forbidden_config(args) {
            return print_plain_block("SP_GIT_INVOCATION_REJECTED", &reason);
        }
        // `-C <dir>` and `--git-dir=<dir>` relocate the repository. Gate the
        // commit against the repository they point at rather than refusing
        // outright, so `git -C sub/repo commit` stays usable.
        let repo_root = match commit_repo_root(args, &cwd) {
            Ok(root) => root,
            Err(err) => {
                return print_plain_block("SP_GIT_INVOCATION_REJECTED", &err);
            }
        };
        if !repo_root.starts_with(&session_root) {
            return print_plain_block(
                "SP_PATH_OUTSIDE_SESSION",
                "the Git repository is outside the session workspace",
            );
        }
        let head_oid = git_engine::head_oid_fast(&repo_root).unwrap_or_default();
        let branch = git_engine::current_branch(&repo_root).unwrap_or_else(|_| "HEAD".to_string());
        let repo_relative = match repo_relative(&repo_root, &session_root) {
            Some(value) => value,
            None => {
                return print_plain_block(
                    "SP_PATH_OUTSIDE_SESSION",
                    "the Git repository is outside the session workspace",
                );
            }
        };
        let index_file = workspace::sessions_dir(&master)
            .join(&agent)
            .join(format!("index-{}.snapshot", std::process::id()));
        if let Err(err) = copy_index(&repo_root, &index_file) {
            return print_plain_block(
                "SP_REPOSITORY_UNAVAILABLE",
                &format!("cannot snapshot the staged index: {err}"),
            );
        }
        let ctx = CommitContext {
            master: &master,
            agent: &agent,
            repo_root: &repo_root,
            repo_relative: &repo_relative,
            branch: &branch,
            head_oid: &head_oid,
        };
        let result = commit_allowed(&ctx, &index_file, args);
        let _ = fs::remove_file(&index_file);
        match result {
            Ok(code) => code,
            Err(err) => {
                print_plain_block("SP_INTERNAL", &format!("commit gate failed closed: {err}"))
            }
        }
    } else if git_engine::is_push(args) {
        let branch =
            capture_git(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"], &[]).unwrap_or_default();
        if let Some(target) = protected_push_target(args, &branch) {
            return print_plain_block(
                "SP_GIT_INVOCATION_REJECTED",
                &format!(
                    "direct pushes to the canonical branch `{target}` are not permitted; publish through a ScratchPost session branch."
                ),
            );
        }
        std::env::set_var("SP_MANAGED_GATE", "1");
        exec_real_git(args)
    } else {
        exec_real_git(args)
    }
}

pub fn run_hook(name: &str, _args: &[String]) -> i32 {
    let Some((master, session_root, agent)) = session_context() else {
        return 0;
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| session_root.clone());
    if let Err(err) = client::ensure_daemon(&master) {
        eprintln!("SP_BLOCKED v1 code=SP_DAEMON_UNAVAILABLE conflict_id=0000000000000000");
        eprintln!("scratchpostd is unavailable: {err}");
        eprintln!("Exit status: 1");
        return 1;
    }
    if name == "pre-push" {
        if std::env::var("SP_MANAGED_GATE").ok().as_deref() != Some("1") {
            eprintln!("SP_BLOCKED v1 code=SP_GIT_INVOCATION_REJECTED conflict_id=0000000000000000");
            eprintln!("pushes must originate from the managed ScratchPost git shim");
            eprintln!(
                "the shim was bypassed, usually because a login shell (`bash -lc`) reset PATH; \
                 run the command through `sp run --agent <name> -- <command>` or use a \
                 non-login shell (`bash -c`) so the managed git shim stays first on PATH"
            );
            eprintln!("Exit status: 1");
            return 1;
        }
        let branch =
            capture_git(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"], &[]).unwrap_or_default();
        if branch == "main" || branch == "master" {
            eprintln!("SP_BLOCKED v1 code=SP_GIT_INVOCATION_REJECTED conflict_id=0000000000000000");
            eprintln!("direct push to {branch} is not permitted");
            eprintln!("Exit status: 1");
            return 1;
        }
        return 0;
    }
    if name != "pre-commit" {
        return 0;
    }
    if std::env::var("SP_MANAGED_GATE").ok().as_deref() != Some("1") {
        eprintln!("SP_BLOCKED v1 code=SP_GIT_INVOCATION_REJECTED conflict_id=0000000000000000");
        eprintln!("commits must originate from the managed ScratchPost git shim; direct git invocations are rejected inside a session");
        // By far the most common cause is a login shell: re-sourcing the profile
        // reorders PATH so a system git wins over the shim, which then never sets
        // SP_MANAGED_GATE. Naming it saves the operator a long diagnosis.
        eprintln!(
            "the managed git shim was bypassed: another `git` resolved before it on PATH, \
             usually because a login shell (`bash -lc`) re-sourced your profile"
        );
        eprintln!("fix: run through `sp run --agent <name> -- <command>`, or use a non-login shell (`bash -c`)");
        eprintln!(
            "     so that {} precedes any system git",
            workspace::bin_dir(&master).to_string_lossy()
        );
        eprintln!("Exit status: 1");
        return 1;
    }
    if let Ok(permit) = std::env::var("SP_COMMIT_PERMIT") {
        if !permit.is_empty() {
            match client::call(
                &master,
                "permit.verify",
                Some(&agent),
                json!({"permit_id": permit}),
            ) {
                Ok(_) => return 0,
                Err(err) => {
                    eprintln!(
                        "SP_BLOCKED v1 code=SP_COMMIT_PERMIT_INVALID conflict_id=0000000000000000"
                    );
                    eprintln!("{err}");
                    eprintln!("Exit status: 1");
                    return 1;
                }
            }
        }
    }
    let repo_root = capture_git(&cwd, &["rev-parse", "--show-toplevel"], &[])
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(|| cwd.clone());
    let repo_relative = repo_relative(&repo_root, &session_root).unwrap_or_else(|| ".".to_string());
    let branch = capture_git(&repo_root, &["rev-parse", "--abbrev-ref", "HEAD"], &[])
        .unwrap_or_else(|_| "HEAD".to_string());
    let index_file = workspace::sessions_dir(&master)
        .join(&agent)
        .join(format!("hook-index-{}.snapshot", std::process::id()));
    if let Err(err) = copy_index(&repo_root, &index_file) {
        eprintln!("SP_BLOCKED v1 code=SP_REPOSITORY_UNAVAILABLE conflict_id=0000000000000000");
        eprintln!("cannot inspect staged index: {err}");
        eprintln!("Exit status: 1");
        return 1;
    }
    let tree = match write_tree_from_index(&repo_root, &index_file) {
        Ok(tree) => tree,
        Err(err) => {
            let _ = fs::remove_file(&index_file);
            eprintln!("SP_BLOCKED v1 code=SP_REPOSITORY_UNAVAILABLE conflict_id=0000000000000000");
            eprintln!("cannot compute staged tree: {err}");
            eprintln!("Exit status: 1");
            return 1;
        }
    };
    let data = client::call(
        &master,
        "commit.validate",
        Some(&agent),
        json!({
            "agent": agent,
            "repo": repo_relative,
            "branch": branch,
            "index_tree": tree,
        }),
    );
    let _ = fs::remove_file(&index_file);
    match data {
        Ok(value) => {
            if value.get("allowed").and_then(|v| v.as_bool()) == Some(true) {
                0
            } else {
                let decision: CommitDecision =
                    serde_json::from_value(value).unwrap_or(CommitDecision {
                        allowed: false,
                        permit: None,
                        conflict: None,
                    });
                if let Some(report) = decision.conflict {
                    eprint!("{}", prompt::render_stderr(&report));
                } else {
                    eprintln!("SP_BLOCKED v1 code=SP_INTENT_CONFLICT conflict_id=0000000000000000");
                    eprintln!("commit blocked by coordination policy");
                }
                1
            }
        }
        Err(err) => {
            eprintln!(
                "SP_BLOCKED v1 code={} conflict_id=0000000000000000",
                err.code
            );
            eprintln!("{}", err.message);
            eprintln!("Exit status: 1");
            1
        }
    }
}

pub fn shell_path(master: &Path) -> OsString {
    let mut parts = vec![workspace::bin_dir(master).to_string_lossy().to_string()];
    if let Ok(path) = std::env::var("PATH") {
        parts.push(path);
    }
    OsString::from(parts.join(":"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn protected_push_target_catches_refspec_and_direct() {
        assert_eq!(
            protected_push_target(&args(&["push", "origin", "main"]), "sp/a/1"),
            Some("main".to_string())
        );
        assert_eq!(
            protected_push_target(&args(&["push", "-f", "origin", "HEAD:main"]), "sp/a/1"),
            Some("main".to_string())
        );
        assert_eq!(
            protected_push_target(&args(&["push", "origin", "sp/a/1:master"]), "sp/a/1"),
            Some("master".to_string())
        );
        assert_eq!(
            protected_push_target(&args(&["push", "origin", "HEAD"]), "main"),
            Some("main".to_string())
        );
        assert_eq!(
            protected_push_target(&args(&["push", "origin", "+main"]), "sp/a/1"),
            Some("main".to_string())
        );
        assert_eq!(
            protected_push_target(
                &args(&[
                    "push",
                    "--force-with-lease",
                    "origin",
                    "+HEAD:refs/heads/main"
                ]),
                "sp/a/1"
            ),
            Some("refs/heads/main".to_string())
        );
        assert_eq!(
            protected_push_target(&args(&["push", "--all", "origin"]), "sp/a/1"),
            Some("<all branches>".to_string())
        );
        assert_eq!(
            protected_push_target(&args(&["push", "--mirror", "origin"]), "sp/a/1"),
            Some("<all branches>".to_string())
        );
        assert_eq!(
            protected_push_target(&args(&["push", "origin", "HEAD"]), "sp/a/1"),
            None
        );
        assert_eq!(
            protected_push_target(&args(&["push", "origin", "HEAD:feat/x"]), "main"),
            None
        );
        assert_eq!(
            protected_push_target(&args(&["push", "origin", "sp/a/1:sp/a/1"]), "sp/a/1"),
            None
        );
    }

    #[test]
    fn forbidden_config_rejects_gate_redirection() {
        assert!(forbidden_config(&args(&["commit", "-m", "x"])).is_none());
        assert!(forbidden_config(&args(&["-c", "user.name=a", "commit", "-m", "x"])).is_none());
        assert!(forbidden_config(&args(&["-c", "commit.gpgsign=false", "commit"])).is_none());
        assert!(forbidden_config(&args(&["-c", "core.hooksPath=/tmp", "commit"])).is_some());
        assert!(forbidden_config(&args(&["-ccore.hooksPath=/tmp", "commit"])).is_some());
        assert!(forbidden_config(&args(&["-c", "safe.bareRepository=all", "commit"])).is_some());
        assert!(forbidden_config(&args(&["-c", "alias.ci=commit", "ci", "-m", "x"])).is_some());
        assert!(forbidden_config(&args(&["-c", "include.path=/tmp/cfg", "commit"])).is_some());
        assert!(forbidden_config(&args(&["--config-env=core.hooksPath=EVIL", "commit"])).is_some());
        assert!(
            forbidden_config(&args(&["--config-env", "core.hooksPath=EVIL", "commit"])).is_some()
        );
    }

    #[test]
    fn forbidden_config_write_blocks_hook_redirection() {
        assert!(
            forbidden_config_write(&args(&["config", "core.hooksPath", "/tmp/nowhere"])).is_some()
        );
        assert!(forbidden_config_write(&args(&["config", "alias.ci", "commit"])).is_some());
        assert!(forbidden_config_write(&args(&["config", "user.name", "a"])).is_none());
        assert!(forbidden_config_write(&args(&["config", "core.hooksPath"])).is_none());
        assert!(forbidden_config_write(&args(&["config", "--get", "core.hooksPath"])).is_none());
        assert!(forbidden_config_write(&args(&["commit", "-m", "x"])).is_none());
    }
}
