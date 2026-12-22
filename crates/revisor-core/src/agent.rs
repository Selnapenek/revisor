//! One-shot Claude Code and Codex CLI calls with structured JSON output.
//! The agent gets everything in the prompt and has no tools, so it cannot read or change files.

use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Claude,
    Codex,
}

impl Backend {
    pub fn executable(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [Self::Claude, Self::Codex].into_iter().find(|b| b.executable() == name)
    }
}

const PATH_MARKER: &str = "__REVISOR_PATH__";

fn parse_marked_path(stdout: &[u8]) -> Vec<PathBuf> {
    let text = String::from_utf8_lossy(stdout);
    let Some((_, rest)) = text.split_once(PATH_MARKER) else { return Vec::new() };
    let Some((raw, _)) = rest.split_once(PATH_MARKER) else { return Vec::new() };
    std::env::split_paths(raw).filter(|p| !p.as_os_str().is_empty()).collect()
}

#[cfg(unix)]
fn probe_shell_path() -> Vec<PathBuf> {
    use std::io::Read as _;

    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| Path::new(s).is_file())
        .unwrap_or_else(|| if cfg!(target_os = "macos") { "/bin/zsh".into() } else { "/bin/sh".into() });
    let name = Path::new(&shell).file_name().and_then(|s| s.to_str()).unwrap_or("");
    let script = if name == "fish" {
        format!("printf '{PATH_MARKER}%s{PATH_MARKER}' (string join : $PATH)")
    } else {
        format!("printf '{PATH_MARKER}%s{PATH_MARKER}' \"$PATH\"")
    };
    let Ok(mut child) = std::process::Command::new(&shell)
        .args(["-l", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Vec::new();
    };
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Vec::new();
            }
        }
    }
    reader.join().map(|out| parse_marked_path(&out)).unwrap_or_default()
}

#[cfg(unix)]
fn shell_path_dirs() -> &'static [PathBuf] {
    static DIRS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    DIRS.get_or_init(probe_shell_path)
}

#[cfg(not(unix))]
fn shell_path_dirs() -> &'static [PathBuf] {
    &[]
}

fn parse_semver(name: &str) -> Option<(u64, u64, u64)> {
    let mut parts = name.strip_prefix('v').unwrap_or(name).split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

fn resolve_nvm_default(nvm_dir: &Path) -> Option<String> {
    let mut alias = std::fs::read_to_string(nvm_dir.join("alias/default")).ok()?.trim().to_string();
    for _ in 0..8 {
        if alias.is_empty() {
            return None;
        }
        let target = nvm_dir.join("alias").join(&alias);
        if let Ok(next) = std::fs::read_to_string(target) {
            alias = next.trim().to_string();
        } else {
            break;
        }
    }
    Some(alias.strip_prefix('v').unwrap_or(&alias).to_string())
}

fn version_matches_alias(version_name: &str, alias: &str) -> bool {
    let version = version_name.strip_prefix('v').unwrap_or(version_name);
    version == alias || version.strip_prefix(alias).is_some_and(|rest| rest.starts_with('.'))
}

fn nvm_bin_dirs(nvm_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(nvm_dir.join("versions/node")) else { return Vec::new() };
    let default = resolve_nvm_default(nvm_dir);
    let mut versions: Vec<(bool, (u64, u64, u64), PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let bin = entry.path().join("bin");
            if !bin.is_dir() {
                return None;
            }
            let preferred = default.as_deref().is_some_and(|alias| version_matches_alias(&name, alias));
            let semver = parse_semver(&name).unwrap_or((0, 0, 0));
            Some((preferred, semver, bin))
        })
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    versions.into_iter().map(|(_, _, bin)| bin).collect()
}

fn fallback_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
    if let Some(home) = &home {
        dirs.push(home.join(".local/bin"));
    }
    #[cfg(unix)]
    {
        dirs.extend([PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")]);
        if let Some(home) = &home {
            let nvm_dir = std::env::var_os("NVM_DIR").map(PathBuf::from).unwrap_or_else(|| home.join(".nvm"));
            dirs.extend(nvm_bin_dirs(&nvm_dir));
            dirs.extend([
                home.join(".volta/bin"),
                home.join(".local/share/fnm/aliases/default/bin"),
                home.join("Library/Application Support/fnm/aliases/default/bin"),
                home.join(".local/share/mise/shims"),
                home.join(".asdf/shims"),
                home.join(".nodenv/shims"),
                home.join(".bun/bin"),
                home.join(".npm-global/bin"),
                home.join("Library/pnpm"),
                home.join(".local/share/pnpm"),
            ]);
        }
    }
    dirs
}

fn dedup_dirs(dirs: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in dirs {
        if !dir.as_os_str().is_empty() && !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

fn symlink_dirs(executable: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut current = executable.to_path_buf();
    for _ in 0..16 {
        if let Some(parent) = current.parent().filter(|p| !p.as_os_str().is_empty()) {
            dirs.push(parent.to_path_buf());
        }
        let Ok(target) = std::fs::read_link(&current) else { break };
        current = if target.is_absolute() {
            target
        } else {
            current.parent().map(|p| p.join(&target)).unwrap_or(target)
        };
    }
    dirs
}

fn search_dirs() -> Vec<PathBuf> {
    let env_dirs = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>());
    dedup_dirs(env_dirs.chain(shell_path_dirs().iter().cloned()).chain(fallback_dirs()))
}

fn command_path_for(executable: &Path, base_dirs: &[PathBuf]) -> Option<OsString> {
    let sep = if cfg!(windows) { ';' } else { ':' };
    let dirs: Vec<PathBuf> = dedup_dirs(
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
            .chain(symlink_dirs(executable))
            .chain(base_dirs.iter().cloned()),
    )
    .into_iter()
    .filter(|dir| !dir.to_string_lossy().contains(sep))
    .collect();
    std::env::join_paths(dirs).ok()
}

fn std_command(executable: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(executable);
    if let Some(path) = command_path_for(executable, &search_dirs()) {
        cmd.env("PATH", path);
    }
    cmd
}

fn tokio_command(executable: &Path) -> Command {
    let mut cmd = Command::new(executable);
    if let Some(path) = command_path_for(executable, &search_dirs()) {
        cmd.env("PATH", path);
    }
    cmd
}

/// GUI apps do not get the login shell's PATH, so also look where the installers put the CLIs.
fn executable_path(backend: Backend) -> Option<PathBuf> {
    let name = backend.executable();
    // Windows: the Claude Code installer makes `claude.exe`; npm makes `codex.cmd`.
    let names = if cfg!(windows) {
        vec![format!("{name}.exe"), format!("{name}.cmd")]
    } else {
        vec![name.to_string()]
    };
    search_dirs()
        .into_iter()
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|path| path.is_file())
}

pub fn installed() -> Vec<Backend> {
    [Backend::Claude, Backend::Codex].into_iter().filter(|b| executable_path(*b).is_some()).collect()
}

/// The CLI selected from PATH or a standard installer directory.
pub fn cli_info(backend: Backend) -> Option<(PathBuf, String)> {
    let path = executable_path(backend)?;
    let version = std_command(&path)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| "Installed".into());
    Some((path, version))
}

/// `None` means the installed CLI did not give a usable answer.
pub fn auth_status(backend: Backend) -> Option<bool> {
    let path = executable_path(backend)?;
    let args: &[&str] = match backend {
        Backend::Claude => &["auth", "status", "--json"],
        Backend::Codex => &["login", "status"],
    };
    let output = std_command(&path).args(args).output().ok()?;
    parse_auth_status(backend, output.status.code(), &output.stdout, &output.stderr)
}

fn parse_auth_status(backend: Backend, code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> Option<bool> {
    match backend {
        Backend::Claude => serde_json::from_slice::<Value>(stdout).ok()?["loggedIn"].as_bool(),
        // Codex exits 0 when logged in and 1 with "Not logged in" when signed out.
        // Non-auth execution failures (e.g. exit 127 when `node` is missing) are unavailable, not signed out.
        Backend::Codex => match code {
            Some(0) => Some(true),
            Some(126 | 127) | None => None,
            Some(exit) => {
                let out = String::from_utf8_lossy(stdout).to_ascii_lowercase();
                let err = String::from_utf8_lossy(stderr).to_ascii_lowercase();
                let unauthenticated = ["not logged in", "not signed in", "not authenticated"]
                    .iter()
                    .any(|needle| out.contains(needle) || err.contains(needle));
                if unauthenticated || (exit == 1 && out.trim().is_empty() && err.trim().is_empty()) {
                    Some(false)
                } else {
                    None
                }
            }
        },
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Script opened by macOS Terminal for an interactive CLI sign-in.
pub fn login_script(path: &Path, backend: Backend) -> String {
    let args = match backend {
        Backend::Claude => "auth login",
        Backend::Codex => "login --device-auth",
    };
    let path_export = command_path_for(path, &search_dirs())
        .map(|p| format!("export PATH={}:\"$PATH\"\n", shell_quote(&p.to_string_lossy())))
        .unwrap_or_default();
    format!(
        "#!/bin/zsh\nrm -f -- \"$0\"\n{path_export}{} {args}\nstatus=$?\nprintf '\\nReturn to Revisor and select Check status.\\n'\nif [ \"$status\" -ne 0 ]; then printf 'Login exited with status %s.\\n' \"$status\"; fi\nprintf 'Press Return to close this window. '\nread -r reply\n",
        shell_quote(&path.to_string_lossy())
    )
}

#[derive(Debug, Clone, PartialEq)]
pub struct Effort {
    pub id: String,
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub id: String,
    pub label: String,
    pub efforts: Vec<Effort>,
    pub default_effort: String,
}

// ponytail: fixed list, Claude Code has no command that lists models; fetch a catalog if it goes stale too often.
const CLAUDE_MODELS: [(&str, &str); 9] = [
    ("claude-opus-5-5", "Opus 5.5"),
    ("claude-sonnet-5-5", "Sonnet 5.5"),
    ("claude-haiku-5-5", "Haiku 5.5"),
    ("claude-fable-5-2", "Fable 5.2"),
    ("claude-fable-5-1", "Fable 5.1"),
    ("claude-opus-5", "Opus 5"),
    ("claude-sonnet-5", "Sonnet 5"),
    ("claude-fable-5", "Fable 5"),
    ("claude-opus-4-8", "Opus 4.8"),
];
const CLAUDE_EFFORTS: [(&str, &str); 5] =
    [("low", "Light"), ("medium", "Moderate"), ("high", "Deep"), ("xhigh", "Extra deep"), ("max", "No limits")];

fn effort_label(id: &str) -> String {
    match id {
        "xhigh" => "Extra high".into(),
        _ => id[..1].to_uppercase() + &id[1..],
    }
}

/// `model` and `effort` when `models` offers them; else the first model and its default effort,
/// so the pickers always show what will run.
pub fn pick(models: &[Model], model: &str, effort: &str) -> (String, String) {
    let Some(model) = models.iter().find(|m| m.id == model).or(models.first()) else { return (String::new(), effort.into()) };
    let effort = if model.efforts.iter().any(|e| e.id == effort) { effort.into() } else { model.default_effort.clone() };
    (model.id.clone(), effort)
}

/// Models the CLI offers, default first. Blocking for Codex: reads its model catalog.
pub fn models(backend: Backend) -> Vec<Model> {
    match backend {
        Backend::Claude => CLAUDE_MODELS
            .map(|(id, label)| Model {
                id: id.into(),
                label: label.into(),
                efforts: CLAUDE_EFFORTS
                    .map(|(id, description)| Effort { id: id.into(), label: effort_label(id), description: description.into() })
                    .to_vec(),
                // Claude Code's own default.
                default_effort: "high".into(),
            })
            .to_vec(),
        Backend::Codex => executable_path(backend)
            .and_then(|exe| std_command(&exe).args(["debug", "models"]).output().ok())
            .map(|out| codex_models(&out.stdout))
            .unwrap_or_default(),
    }
}

fn codex_models(json: &[u8]) -> Vec<Model> {
    let catalog: Value = serde_json::from_slice(json).unwrap_or_default();
    catalog["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["visibility"] == "list")
        .filter_map(|m| {
            let efforts: Vec<Effort> = m["supported_reasoning_levels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| {
                    let id = e["effort"].as_str()?;
                    let description = e["description"].as_str().unwrap_or_default().into();
                    Some(Effort { id: id.into(), label: effort_label(id), description })
                })
                // "ultra" delegates to sub-agents; a review with no tools cannot use it.
                .filter(|e| e.id != "ultra")
                .collect();
            let default_effort = m["default_reasoning_level"].as_str().map(String::from);
            Some(Model {
                id: m["slug"].as_str()?.into(),
                label: m["display_name"].as_str().or(m["slug"].as_str())?.into(),
                default_effort: default_effort.or_else(|| efforts.first().map(|e| e.id.clone()))?,
                efforts,
            })
        })
        .collect()
}

/// No tools, and no user settings, hooks, MCP servers, skills or CLAUDE.md: they cost tokens and time.
fn claude_args(system: &str, schema: &str, model: Option<&str>, effort: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p", "--output-format", "json", "--no-session-persistence", "--tools", "",
        "--setting-sources", "", "--strict-mcp-config", "--disable-slash-commands",
        "--system-prompt", system, "--json-schema", schema,
    ]
    .map(str::to_string)
    .to_vec();
    args.extend(model.into_iter().flat_map(|m| ["--model".into(), m.into()]));
    args.extend(effort.into_iter().flat_map(|e| ["--effort".into(), e.into()]));
    args
}

fn codex_args(schema: &Path, output: &Path, dir: &Path, model: Option<&str>, effort: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = [
        "exec", "--skip-git-repo-check", "--ephemeral", "--ignore-user-config", "--ignore-rules",
        "--sandbox", "read-only", "--output-schema",
    ]
    .map(str::to_string)
    .to_vec();
    args.push(schema.display().to_string());
    args.extend(model.into_iter().flat_map(|m| ["-m".into(), m.into()]));
    args.extend(effort.into_iter().flat_map(|e| ["-c".into(), format!("model_reasoning_effort={e:?}")]));
    args.extend(["-o".into(), output.display().to_string(), "-C".into(), dir.display().to_string(), "-".into()]);
    args
}

#[derive(Debug)]
pub struct AgentOutput {
    pub value: Value,
    pub cost_usd: Option<f64>,
    pub duration: Duration,
}

fn parse_claude(stdout: &[u8]) -> Result<(Value, Option<f64>), String> {
    let result: Value = serde_json::from_slice(stdout).map_err(|e| format!("Claude output: {e}"))?;
    if result.get("is_error").and_then(Value::as_bool) == Some(true) {
        return Err(result.get("result").and_then(Value::as_str).unwrap_or("Claude returned an error").to_string());
    }
    let value = result.get("structured_output").filter(|v| v.is_object()).cloned().ok_or("Claude returned no structured output")?;
    Ok((value, result.get("total_cost_usd").and_then(Value::as_f64)))
}

/// Run one prompt. `None` model or effort uses the CLI default. Dropping the future kills the CLI.
pub async fn run(
    backend: Backend, model: Option<&str>, effort: Option<&str>, system: &str, prompt: &str, schema: &Value, timeout: Duration,
) -> Result<AgentOutput, String> {
    let executable = executable_path(backend).ok_or_else(|| format!("{} CLI not found", backend.label()))?;
    // An empty working directory: Codex can run shell commands, so give it nothing to read.
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let schema_text = serde_json::to_string(schema).map_err(|e| e.to_string())?;
    let (schema_path, output_path) = (tmp.path().join("schema.json"), tmp.path().join("output.json"));
    let (args, input) = match backend {
        Backend::Claude => (claude_args(system, &schema_text, model, effort), prompt.to_string()),
        Backend::Codex => {
            std::fs::write(&schema_path, &schema_text).map_err(|e| e.to_string())?;
            (codex_args(&schema_path, &output_path, tmp.path(), model, effort), format!("{system}\n\n{prompt}"))
        }
    };
    let start = Instant::now();
    let mut child = tokio_command(&executable)
        .args(args)
        .current_dir(tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().ok_or("No stdin")?;
    stdin.write_all(input.as_bytes()).await.map_err(|e| e.to_string())?;
    drop(stdin);
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("{} did not finish in {} minutes", backend.label(), timeout.as_secs() / 60))?
        .map_err(|e| e.to_string())?;
    let (value, cost_usd) = match backend {
        // Claude reports most errors, such as "Not logged in", as a JSON result on stdout.
        Backend::Claude => parse_claude(&output.stdout).map_err(|e| failure(backend, &output, e))?,
        Backend::Codex => {
            let text = std::fs::read(&output_path).map_err(|e| failure(backend, &output, e.to_string()))?;
            (serde_json::from_slice(&text).map_err(|e| format!("Codex output: {e}"))?, None)
        }
    };
    Ok(AgentOutput { value, cost_usd, duration: start.elapsed() })
}

fn failure(backend: Backend, output: &std::process::Output, error: String) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    match stderr.trim().lines().last() {
        Some(line) if !output.status.success() => format!("{} failed: {line}", backend.label()),
        _ => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_has_no_tools_and_no_user_settings() {
        let args = claude_args("system", "{}", Some("opus"), Some("high"));
        assert!(args.windows(2).any(|w| w == ["--tools", ""]));
        assert!(args.windows(2).any(|w| w == ["--setting-sources", ""]));
        assert!(args.windows(2).any(|w| w == ["--model", "opus"]));
        assert!(args.windows(2).any(|w| w == ["--effort", "high"]));
        assert!(!claude_args("s", "{}", None, None).contains(&"--model".to_string()));
        let codex = codex_args(Path::new("s"), Path::new("o"), Path::new("d"), Some("gpt-x"), Some("low"));
        assert!(codex.windows(2).any(|w| w == ["--sandbox", "read-only"]));
        assert!(codex.windows(2).any(|w| w == ["-m", "gpt-x"]));
        assert!(codex.windows(2).any(|w| w == ["-c", "model_reasoning_effort=\"low\""]));
        assert_eq!(codex.last().unwrap(), "-");
    }

    #[test]
    fn codex_catalog_lists_visible_models() {
        let json = br#"{"models":[{"slug":"a","display_name":"A","visibility":"list","default_reasoning_level":"high",
            "supported_reasoning_levels":[{"effort":"low","description":"Fast"},{"effort":"xhigh"},{"effort":"ultra"}]},
            {"slug":"hidden","visibility":"hide"}]}"#;
        let models = codex_models(json);
        assert_eq!(models.len(), 1);
        assert_eq!((models[0].id.as_str(), models[0].default_effort.as_str()), ("a", "high"));
        let efforts: Vec<_> = models[0].efforts.iter().map(|e| (e.label.as_str(), e.description.as_str())).collect();
        assert_eq!(efforts, [("Low", "Fast"), ("Extra high", "")]);
        assert!(codex_models(b"not json").is_empty());
    }

    #[test]
    fn pick_keeps_offered_choice_or_falls_back_to_defaults() {
        let models = models(Backend::Claude);
        assert_eq!(pick(&models, "claude-sonnet-5-5", "low"), ("claude-sonnet-5-5".into(), "low".into()));
        assert_eq!(pick(&models, "gone", "low"), ("claude-opus-5-5".into(), "low".into()));
        assert_eq!(pick(&models, "claude-sonnet-5-5", "ultra"), ("claude-sonnet-5-5".into(), "high".into()));
        assert_eq!(pick(&[], "", "low"), (String::new(), "low".into()));
    }

    #[test]
    fn claude_result_and_error() {
        let (value, cost) = parse_claude(br#"{"type":"result","structured_output":{"ok":true},"total_cost_usd":0.02}"#).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(cost, Some(0.02));
        let error = parse_claude(br#"{"type":"result","is_error":true,"result":"Not logged in"}"#).unwrap_err();
        assert_eq!(error, "Not logged in");
        assert!(parse_claude(br#"{"type":"result","result":"text only"}"#).is_err());
    }

    #[test]
    fn claude_auth_status_uses_logged_in_field() {
        assert_eq!(parse_auth_status(Backend::Claude, Some(0), br#"{"loggedIn":true}"#, b""), Some(true));
        assert_eq!(parse_auth_status(Backend::Claude, Some(0), br#"{"loggedIn":false}"#, b""), Some(false));
        assert_eq!(parse_auth_status(Backend::Claude, Some(0), b"invalid", b""), None);
        assert_eq!(parse_auth_status(Backend::Codex, Some(0), b"", b"Logged in using ChatGPT\n"), Some(true));
        assert_eq!(parse_auth_status(Backend::Codex, Some(1), b"", b"Not logged in\n"), Some(false));
        assert_eq!(parse_auth_status(Backend::Codex, Some(1), b"", b""), Some(false));
        assert_eq!(parse_auth_status(Backend::Codex, Some(127), b"", b"env: node: No such file or directory\n"), None);
        assert_eq!(parse_auth_status(Backend::Codex, Some(2), b"", b"error: unrecognized subcommand\n"), None);
        assert_eq!(parse_auth_status(Backend::Codex, None, b"", b""), None);
    }

    #[test]
    fn login_script_quotes_cli_path_and_uses_device_auth_for_codex() {
        let path = Path::new("/tmp/it's codex/bin/codex");
        let script = login_script(path, Backend::Codex);
        assert!(script.contains("'/tmp/it'\\''s codex/bin/codex' login --device-auth"));
        assert!(script.contains("export PATH="));
        assert!(script.contains("/tmp/it'\\''s codex/bin"));
        assert!(script.contains("rm -f -- \"$0\""));
        assert!(login_script(Path::new("/tmp/claude"), Backend::Claude).contains("'/tmp/claude' auth login"));
    }

    #[test]
    fn parse_marked_path_ignores_shell_noise() {
        let out = b"welcome\n__REVISOR_PATH__/opt/homebrew/bin:/usr/bin__REVISOR_PATH__\nbye\n";
        assert_eq!(parse_marked_path(out), vec![PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/bin")]);
        assert!(parse_marked_path(b"no marker here").is_empty());
    }

    #[test]
    fn nvm_bin_dirs_prefers_default_alias_then_newest() {
        let tmp = tempfile::tempdir().unwrap();
        let nvm = tmp.path();
        std::fs::create_dir_all(nvm.join("alias")).unwrap();
        std::fs::write(nvm.join("alias/default"), "24\n").unwrap();
        for ver in ["v23.11.1", "v24.9.0", "v24.23.0", "v26.5.0"] {
            std::fs::create_dir_all(nvm.join("versions/node").join(ver).join("bin")).unwrap();
        }
        let dirs = nvm_bin_dirs(nvm);
        let labels: Vec<_> = dirs
            .iter()
            .map(|p| p.parent().unwrap().file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(labels, ["v24.23.0", "v24.9.0", "v26.5.0", "v23.11.1"]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_env_script_finds_co_located_interpreter_under_minimal_path() {
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        let tmp = tempfile::tempdir().unwrap();
        let runtime_bin = tmp.path().join("nvm/v24/bin");
        let pkg_bin = tmp.path().join("nvm/v24/lib/pkg/bin");
        let local_bin = tmp.path().join("local/bin");
        std::fs::create_dir_all(&runtime_bin).unwrap();
        std::fs::create_dir_all(&pkg_bin).unwrap();
        std::fs::create_dir_all(&local_bin).unwrap();

        let fake_node = runtime_bin.join("revisor-fake-node");
        std::fs::write(&fake_node, "#!/bin/sh\necho ok-from-runtime\n").unwrap();
        std::fs::set_permissions(&fake_node, std::fs::Permissions::from_mode(0o755)).unwrap();

        let script = pkg_bin.join("codex.js");
        std::fs::write(&script, "#!/usr/bin/env revisor-fake-node\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let nvm_link = runtime_bin.join("codex");
        symlink("../lib/pkg/bin/codex.js", &nvm_link).unwrap();
        let local_link = local_bin.join("codex");
        symlink(&nvm_link, &local_link).unwrap();

        // Minimal GUI PATH alone fails with exit 127.
        let minimal_fail = std::process::Command::new(&local_link)
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert_eq!(minimal_fail.status.code(), Some(127));

        // Adding symlink-hop dirs resolves the co-located interpreter.
        let resolved = command_path_for(&local_link, &[PathBuf::from("/usr/bin"), PathBuf::from("/bin")]).unwrap();
        let ok = std::process::Command::new(&local_link)
            .env("PATH", resolved)
            .output()
            .unwrap();
        assert!(ok.status.success());
        assert_eq!(String::from_utf8_lossy(&ok.stdout).trim(), "ok-from-runtime");
    }
}
