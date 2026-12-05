//! Agent context — the thing an agent session runs *in* (ports
//! `services/context.ts`). Completes the direct-vs-worktree resolution and the
//! VST_* env builder that `paths.rs` (the path-derivation half, adopted from
//! 04a) does not cover. A direct context resolves to its project — no
//! fabricated worktree, no null to misread.

use std::collections::HashMap;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use vst_types::{ProjectRecord, SessionRecord, WorktreeRecord};

#[cfg(unix)]
use crate::home::{home_dir, is_overridden};
#[cfg(not(unix))]
use crate::home::home_dir;
use crate::paths::Paths;

/// Serializable reference to a context. Carries projectId in both shapes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentContextRef {
    Worktree {
        project_id: String,
        worktree_id: String,
    },
    Project {
        project_id: String,
    },
}

/// A ref resolved against the project store. Never persisted — always computed.
pub struct ResolvedContext {
    pub ref_: AgentContextRef,
    pub project: ProjectRecord,
    /// None ⇔ ref is Project. Gate on this; never fabricate one.
    pub worktree: Option<WorktreeRecord>,
    /// Where the agent actually runs: the worktree checkout, or the project dir.
    pub cwd: String,
}

/// Resolve directly from records already in hand — the only resolver the spawn
/// and resume paths need.
pub fn resolved_context_of(
    project: ProjectRecord,
    worktree: Option<WorktreeRecord>,
) -> ResolvedContext {
    let paths = Paths::default();
    let (ref_, cwd) = match &worktree {
        Some(w) => (
            AgentContextRef::Worktree {
                project_id: project.id.clone(),
                worktree_id: w.id.clone(),
            },
            paths
                .project_dir(&project.id)
                .join("worktrees")
                .join(&w.id)
                .display()
                .to_string(),
        ),
        None => (
            AgentContextRef::Project {
                project_id: project.id.clone(),
            },
            project.absolute_path.clone(),
        ),
    };
    ResolvedContext {
        ref_,
        project,
        worktree,
        cwd,
    }
}

/// Per-session data dir for this context (routes to worktree or direct family).
pub fn session_data_dir_for(ctx: &ResolvedContext, session_id: &str) -> String {
    let paths = Paths::default();
    match &ctx.worktree {
        Some(w) => paths
            .session_data_dir(&ctx.project.id, &w.id, session_id)
            .display()
            .to_string(),
        None => paths
            .direct_session_data_dir(&ctx.project.id, session_id)
            .display()
            .to_string(),
    }
}

/// `<sessionDataDir>/system-prompt.md` for this context.
pub fn system_prompt_path_for(ctx: &ResolvedContext, session_id: &str) -> String {
    let paths = Paths::default();
    match &ctx.worktree {
        Some(w) => paths
            .system_prompt_path(&ctx.project.id, &w.id, session_id)
            .display()
            .to_string(),
        None => paths
            .direct_system_prompt_path(&ctx.project.id, session_id)
            .display()
            .to_string(),
    }
}

/// `<sessionDataDir>/opencode-config.json` for this context.
pub fn opencode_config_path_for(ctx: &ResolvedContext, session_id: &str) -> String {
    let paths = Paths::default();
    match &ctx.worktree {
        Some(w) => paths
            .opencode_config_path(&ctx.project.id, &w.id, session_id)
            .display()
            .to_string(),
        None => paths
            .direct_opencode_config_path(&ctx.project.id, session_id)
            .display()
            .to_string(),
    }
}

/// Fallback PATH when the daemon's `PATH` env var is absent.
#[cfg(not(windows))]
const FALLBACK_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
#[cfg(windows)]
const FALLBACK_PATH: &str = r"C:\Windows\System32;C:\Windows";

/// Marker delimiters wrapping the `$PATH` value printed by the captured
/// interactive shell (Decision 2). Guard against rc-file noise on stdout.
const PATH_MARKER: &str = "__VST_PATH__";

/// Cached effective PATH (daemon PATH + unseen interactive-shell dirs). Warmed
/// on daemon startup (1.5) so the 5s shell capture never blocks a spawn.
static EFFECTIVE_PATH: OnceLock<String> = OnceLock::new();

/// The effective `PATH` an agent process should run under: the daemon's own
/// `PATH` first (order wins), with directories from the user's interactive
/// shell appended when they are not already present. Computed once and cached;
/// see `capture_shell_path` for the capture rules.
pub fn effective_path() -> String {
    EFFECTIVE_PATH.get_or_init(capture_effective_path).clone()
}

/// Merge `extra` into `base`, keeping `base`'s order (daemon PATH wins) and
/// appending unseen `extra` dirs. Empty and relative entries (`.`, `bin`, …)
/// are dropped; entries are deduped keeping the first occurrence.
pub fn merge_paths(base: &str, extra: &str) -> String {
    #[cfg(windows)]
    {
        let mut seen: Vec<std::path::PathBuf> = Vec::new();
        let mut push_os = |s: &str| {
            for p in std::env::split_paths(s) {
                if p.as_os_str().is_empty() || !p.is_absolute() {
                    continue;
                }
                if !seen
                    .iter()
                    .any(|x| x.to_string_lossy().eq_ignore_ascii_case(&p.to_string_lossy()))
                {
                    seen.push(p);
                }
            }
        };
        push_os(base);
        push_os(extra);
        std::env::join_paths(seen)
            .map(|os| os.to_string_lossy().into_owned())
            .unwrap_or_else(|_| base.to_string())
    }
    #[cfg(not(windows))]
    {
        let mut seen: Vec<String> = Vec::new();
        let mut push = |entry: &str| {
            let entry = entry.trim();
            if entry.is_empty() || !entry.starts_with('/') {
                return;
            }
            if !seen.iter().any(|s| s == entry) {
                seen.push(entry.to_string());
            }
        };
        for e in base.split(':') {
            push(e);
        }
        for e in extra.split(':') {
            push(e);
        }
        seen.join(":")
    }
}

/// Extract the `$PATH` value from a `$SHELL -ilc` capture, ignoring any noise
/// printed before/after the `__VST_PATH__...__VST_PATH__` markers. Returns
/// `None` when no marker pair is present or the captured path is empty.
pub fn parse_marked_path(output: &str) -> Option<String> {
    let start = output.find(PATH_MARKER)?;
    let rest = &output[start + PATH_MARKER.len()..];
    let end = rest.find(PATH_MARKER)?;
    let path = &rest[..end];
    if path.trim().is_empty() {
        return None;
    }
    Some(path.to_string())
}

/// Run `script` under the user's interactive login shell (`$SHELL -ilc`, own
/// process group, `timeout` thread timeout, stdin/stderr nulled) and return its
/// stdout. `None` on any failure (SHELL unset, overridden home, timeout).
/// On timeout the whole process group is killed (a hung rc file or a
/// backgrounded grandchild holding stdout).
#[cfg(unix)]
fn run_interactive_shell(script: &str, timeout: Duration) -> Option<String> {
    if is_overridden() {
        return None;
    }
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty())?;

    let mut child = Command::new(&shell)
        .args(["-ilc", script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .ok()?;

    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = String::new();
        let mut reader = std::io::BufReader::new(stdout);
        let _ = reader.read_to_string(&mut buf);
        let _ = tx.send(buf);
    });

    match rx.recv_timeout(timeout) {
        Ok(out) => {
            let _ = child.wait();
            Some(out)
        }
        Err(_) => {
            // `kill -- -<pgid>` through Command, not libc (crate forbids unsafe).
            let _ = Command::new("kill")
                .args(["--", &format!("-{}", child.id())])
                .output();
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

#[cfg(not(unix))]
fn run_interactive_shell(_script: &str, _timeout: Duration) -> Option<String> {
    None
}

/// Capture the user's interactive-shell PATH once. On any failure falls back to
/// the daemon PATH.
#[cfg(unix)]
fn capture_shell_path() -> Option<String> {
    let out = run_interactive_shell(
        r#"printf '__VST_PATH__%s__VST_PATH__' "$PATH""#,
        Duration::from_secs(5),
    )?;
    parse_marked_path(&out)
}

#[cfg(not(unix))]
fn capture_shell_path() -> Option<String> {
    None
}

const CMD_MARKER: &str = "__VST_CMD__";

/// Ask the user's interactive shell what `name` resolves to (`command -v`): an
/// executable path, or `alias name='…'` for an alias — which a daemon can never
/// see. Returns the raw text between markers (rc-file noise stripped); the
/// caller must validate it and must never feed it to a shell. `name` is
/// restricted to `[A-Za-z0-9._-]` so it cannot inject shell syntax.
pub fn shell_command_v(name: &str, timeout: Duration) -> Option<String> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return None;
    }
    let script = format!(r#"printf '{CMD_MARKER}%s{CMD_MARKER}' "$(command -v {name})""#);
    let out = run_interactive_shell(&script, timeout)?;
    let rest = &out[out.find(CMD_MARKER)? + CMD_MARKER.len()..];
    let text = &rest[..rest.find(CMD_MARKER)?];
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Package-manager bin dirs a GUI-launched daemon (launchd PATH
/// `/usr/bin:/bin:/usr/sbin:/sbin`) never inherits, appended last when they
/// exist. They only matter when the shell capture failed or timed out: the
/// result is cached for the daemon's lifetime, and without them a slow rc file
/// at boot would leave Homebrew's tmux/gh unreachable until a restart.
#[cfg(not(windows))]
const WELL_KNOWN_BIN_DIRS: &[&str] = &[
    "/opt/homebrew/bin",
    "/opt/homebrew/sbin",
    "/usr/local/bin",
    "/usr/local/sbin",
];

/// Pure core of the effective PATH: `daemon` order wins, then unseen dirs from
/// the interactive `shell` capture (if any), then unseen `fallback_dirs`.
#[must_use]
pub fn compose_effective_path(daemon: &str, shell: Option<&str>, fallback_dirs: &[&str]) -> String {
    let merged = merge_paths(daemon, shell.unwrap_or(""));
    #[cfg(windows)]
    let sep = ";";
    #[cfg(not(windows))]
    let sep = ":";
    merge_paths(&merged, &fallback_dirs.join(sep))
}

fn capture_effective_path() -> String {
    let daemon_path = std::env::var("PATH").unwrap_or_else(|_| FALLBACK_PATH.to_string());
    let shell_path = capture_shell_path();
    #[cfg(windows)]
    {
        let mut dirs: Vec<std::path::PathBuf> = Vec::new();
        if let Some(appdata) = std::env::var_os("APPDATA") {
            dirs.push(std::path::PathBuf::from(appdata).join("npm"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let base = std::path::PathBuf::from(local);
            dirs.push(base.join("Microsoft").join("WinGet").join("Links"));
            dirs.push(
                base.join("Microsoft")
                    .join("WinGet")
                    .join("Packages")
                    .join("Google.AntigravityCLI_Microsoft.Winget.Source_8wekyb3d8bbwe"),
            );
        }
        dirs.push(home_dir().join(".cargo").join("bin"));
        dirs.push(std::path::PathBuf::from(r"D:\wamp\www\suoc\.toolchains\cargo\bin"));
        dirs.push(std::path::PathBuf::from(r"D:\wamp\www\suoc\vibe-station\dist-win"));
        let existing: Vec<String> = dirs
            .into_iter()
            .filter(|d| d.is_dir())
            .map(|d| d.to_string_lossy().into_owned())
            .collect();
        let refs: Vec<&str> = existing.iter().map(String::as_str).collect();
        compose_effective_path(&daemon_path, shell_path.as_deref(), &refs)
    }
    #[cfg(not(windows))]
    {
        let fallback: Vec<&str> = WELL_KNOWN_BIN_DIRS
            .iter()
            .copied()
            .filter(|d| std::path::Path::new(d).is_dir())
            .collect();
        compose_effective_path(&daemon_path, shell_path.as_deref(), &fallback)
    }
}

/// Options for `build_vst_env`.
pub struct BuildVstEnvOptions {
    pub project: ProjectRecord,
    /// None for a direct session — VST_WORKTREE is omitted entirely.
    pub worktree: Option<WorktreeRecord>,
    pub session: SessionRecord,
    pub daemon_port: u16,
}

/// The single source of "which VST_* vars does an agent process get"
/// (subagent-ux-v2 Decision 1). Callers merge this UNDER their plugin's own
/// env so the plugin keeps the last word on its own vars.
pub fn build_vst_env(opts: &BuildVstEnvOptions) -> HashMap<String, String> {
    let vst_bin_dir = home_dir()
        .join(".vibe-station")
        .join("bin")
        .display()
        .to_string();
    let vst_data_dir = home_dir()
        .join(".vibe-station")
        .join("projects")
        .join(&opts.project.id)
        .display()
        .to_string();
    // effective_path() excludes the vst bin dir (which daemon PATH may not
    // contain); prepend it here so it always wins for vst's own shims.
    #[cfg(windows)]
    let path_env = format!("{vst_bin_dir};{}", effective_path());
    #[cfg(not(windows))]
    let path_env = format!("{vst_bin_dir}:{}", effective_path());

    let mut env = HashMap::new();
    env.insert("VST_SESSION".to_string(), opts.session.id.clone());
    env.insert("VST_SPAWN_TOKEN".to_string(), opts.session.id.clone());
    if let Some(w) = &opts.worktree {
        env.insert("VST_WORKTREE".to_string(), w.id.clone());
    }
    env.insert("VST_PROJECT".to_string(), opts.project.id.clone());
    env.insert("VST_DATA_DIR".to_string(), vst_data_dir);
    // Never emit port 0: a caller with no live server handle passes 0, and an
    // agent with VST_DAEMON_URL=http://127.0.0.1:0 cannot reach the daemon.
    // resolveDaemonPort() falls back to the registered/persisted port — that
    // registry lives daemon-side; here we only emit a URL for a live port.
    if opts.daemon_port > 0 {
        env.insert(
            "VST_DAEMON_URL".to_string(),
            format!("http://127.0.0.1:{}", opts.daemon_port),
        );
    }
    env.insert("PATH".to_string(), path_env);
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn merge_paths_appends_unseen_and_dedupes() {
        assert_eq!(merge_paths("/a:/b", "/b:/c"), "/a:/b:/c");
    }

    #[cfg(windows)]
    #[test]
    fn merge_paths_appends_unseen_and_dedupes_windows() {
        assert_eq!(
            merge_paths(r"C:\a;D:\b", r"D:\b;D:\c"),
            r"C:\a;D:\b;D:\c"
        );
    }

    #[cfg(unix)]
    #[test]
    fn merge_paths_empty_extra_returns_base() {
        assert_eq!(merge_paths("/a:/b", ""), "/a:/b");
    }

    #[cfg(unix)]
    #[test]
    fn merge_paths_drops_empty_and_relative_entries() {
        assert_eq!(merge_paths("/a::/b", "/c:.:bin"), "/a:/b:/c");
    }

    #[cfg(unix)]
    #[test]
    fn compose_effective_path_launchd_daemon_gains_shell_then_fallback_dirs() {
        // GUI-launched daemon: launchd PATH, shell capture has Homebrew.
        assert_eq!(
            compose_effective_path(
                "/usr/bin:/bin",
                Some("/opt/homebrew/bin:/usr/bin:/home/u/.local/bin"),
                &["/opt/homebrew/bin", "/usr/local/bin"],
            ),
            "/usr/bin:/bin:/opt/homebrew/bin:/home/u/.local/bin:/usr/local/bin"
        );
    }

    #[cfg(unix)]
    #[test]
    fn compose_effective_path_failed_capture_still_gets_fallback_dirs() {
        assert_eq!(
            compose_effective_path("/usr/bin:/bin", None, &["/opt/homebrew/bin"]),
            "/usr/bin:/bin:/opt/homebrew/bin"
        );
    }

    #[cfg(unix)]
    #[test]
    fn compose_effective_path_no_fallback_keeps_daemon_then_shell() {
        assert_eq!(
            compose_effective_path("/a:/b", Some("/b:/c:/a"), &[]),
            "/a:/b:/c"
        );
    }

    #[test]
    fn parse_marked_path_extracts_between_markers() {
        let out = "some rc noise\n__VST_PATH__/x:/y__VST_PATH__tail\n";
        assert_eq!(parse_marked_path(out), Some("/x:/y".to_string()));
    }

    #[test]
    fn parse_marked_path_no_markers_yields_none() {
        assert_eq!(parse_marked_path("no markers here"), None);
        assert_eq!(parse_marked_path(""), None);
    }

    #[test]
    fn parse_marked_path_empty_between_markers_yields_none() {
        assert_eq!(parse_marked_path("__VST_PATH____VST_PATH__"), None);
    }
}
