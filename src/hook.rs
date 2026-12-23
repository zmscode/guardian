//! `guardian hook`: Claude Code's hooks, for every project at once. Install it once, in
//! `~/.claude/settings.json`, for `PostToolUse` (matcher `Edit|MultiEdit|Write|Bash`) and
//! `Stop`. It acts only in projects that opted in (see `Project::opted_in`), found from the
//! edited file, so a session started in a parent folder is covered too.
//!
//! - After an edit: the rules on the edited file, with the baseline. Rule findings go to the
//!   agent as an error (exit status 2); suggestions go back as a note (`additionalContext`).
//! - After a shell command, which can edit files any way it likes: the rules on lines changed
//!   since HEAD, only when that report changed since the last one.
//! - On stop: block once while source changed since the last passing `guardian check`. A
//!   second stop in a row is let through, so an agent can stop to ask a question.
//!
//! R3 exception: guardian is a short-lived tool. It allocates what each file and command
//! needs, and the operating system takes it all back when it exits.

use crate::check;
use crate::languages;
use crate::lint;
use crate::project::Project;
use crate::registry::Language;
use crate::registry::Registry;
use crate::report::{self, Show, append};
use serde::Deserialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// A hook's input is a small JSON object; more than this isn't one.
const INPUT_BYTES_MAX: u64 = 4 * 1024 * 1024;
/// Findings shown per kind before "... and N more": enough to act on, not a flood.
const FINDINGS_SHOWN_MAX: usize = 30;
const BASH_STATE: &str = ".guardian/bash-hook-report.txt";
/// Claude Code treats this exit status as "show stderr to the agent, and stop to fix it".
const BLOCKING_EXIT: u8 = 2;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Input {
    hook_event_name: String,
    tool_name: String,
    #[serde(rename = "tool_input")]
    tool: ToolInput,
    cwd: Option<PathBuf>,
    stop_hook_active: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ToolInput {
    file_path: Option<PathBuf>,
}

/// The events guardian's hook handles, and the matcher for its `PostToolUse` entry.
const EVENTS: [(&str, Option<&str>); 2] = [
    ("PostToolUse", Some("Edit|MultiEdit|Write|Bash")),
    ("Stop", None),
];
/// Seconds Claude Code gives the hook before giving up on it.
const HOOK_TIMEOUT_SECONDS: u32 = 60;

/// Where Claude Code keeps the user's settings: `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
fn settings_path() -> Option<PathBuf> {
    let directory = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".claude")))?;
    Some(directory.join("settings.json"))
}

fn is_guardian_entry(entry: &serde_json::Value) -> bool {
    entry["hooks"].as_array().is_some_and(|hooks| {
        hooks.iter().any(|hook| {
            hook["command"]
                .as_str()
                .is_some_and(|command| command.ends_with("guardian hook"))
        })
    })
}

/// True when the user's settings run `guardian hook` for every event guardian handles.
pub fn installed() -> bool {
    let Some(text) = settings_path().and_then(|path| std::fs::read_to_string(path).ok()) else {
        return false;
    };
    let Ok(settings) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    EVENTS.iter().all(|(event, _)| {
        settings["hooks"][event]
            .as_array()
            .is_some_and(|entries| entries.iter().any(is_guardian_entry))
    })
}

/// `settings` with guardian's hook added to each event that lacks it, every other setting
/// and hook kept as it was. `command` is how to run guardian.
fn with_hooks(mut settings: serde_json::Value, command: &str) -> Result<serde_json::Value, String> {
    let root = settings
        .as_object_mut()
        .ok_or("settings.json isn't a JSON object")?;
    let hooks = root.entry("hooks").or_insert_with(|| serde_json::json!({}));
    let hooks = hooks
        .as_object_mut()
        .ok_or("settings.json's `hooks` isn't an object")?;
    for (event, matcher) in EVENTS {
        let entries = hooks.entry(event).or_insert_with(|| serde_json::json!([]));
        let entries = entries
            .as_array_mut()
            .ok_or_else(|| format!("settings.json's `hooks.{event}` isn't a list"))?;
        if entries.iter().any(is_guardian_entry) {
            continue;
        }
        let mut entry = serde_json::json!({
            "hooks": [{
                "type": "command",
                "command": format!("{command} hook"),
                "timeout": HOOK_TIMEOUT_SECONDS
            }]
        });
        if let Some(matcher) = matcher {
            entry["matcher"] = serde_json::json!(matcher);
        }
        entries.push(entry);
    }
    Ok(settings)
}

/// `guardian hooks`: shows the hooks guardian needs in the user's Claude Code settings;
/// `--install` adds them, keeping everything else, after backing the file up.
pub fn hooks_command(arguments: &[String]) -> Result<ExitCode, String> {
    let install = match arguments {
        [] => false,
        [flag] if flag == "--install" => true,
        _ => return Err("usage: guardian hooks [--install]".to_owned()),
    };
    let path = settings_path().ok_or("no HOME or CLAUDE_CONFIG_DIR to find settings.json in")?;
    let executable =
        std::env::current_exe().map_err(|error| format!("guardian's own path: {error}"))?;
    let command = executable.to_string_lossy().into_owned();
    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let settings = match &existing {
        Some(text) => {
            serde_json::from_str(text).map_err(|error| format!("{}: {error}", path.display()))?
        }
        None => serde_json::json!({}),
    };
    let updated = with_hooks(settings.clone(), &command)?;
    if updated == settings {
        println!(
            "guardian: the hooks are already installed in {}",
            path.display()
        );
        return Ok(ExitCode::SUCCESS);
    }
    let text = serde_json::to_string_pretty(&updated).map_err(|error| error.to_string())? + "\n";
    if !install {
        println!(
            "guardian hooks --install would write this to {}:\n\n{text}",
            path.display()
        );
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(previous) = &existing {
        let backup = path.with_extension("json.before-guardian");
        std::fs::write(&backup, previous)
            .map_err(|error| format!("{}: {error}", backup.display()))?;
        println!("guardian: backed up your settings to {}", backup.display());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    std::fs::write(&path, text).map_err(|error| format!("{}: {error}", path.display()))?;
    println!("guardian: installed the hooks in {}", path.display());
    Ok(ExitCode::SUCCESS)
}

pub fn command(registry: &Registry) -> Result<ExitCode, String> {
    let mut text = String::new();
    std::io::stdin()
        .take(INPUT_BYTES_MAX)
        .read_to_string(&mut text)
        .map_err(|error| format!("hook input: {error}"))?;
    // Anything that isn't a hook event has nothing to check.
    let Ok(input) = serde_json::from_str::<Input>(&text) else {
        return Ok(ExitCode::SUCCESS);
    };
    let cwd = input
        .cwd
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    match (input.hook_event_name.as_str(), input.tool_name.as_str()) {
        ("Stop", _) if !input.stop_hook_active => Ok(stop(&cwd)),
        ("PostToolUse", "Bash") => Ok(after_bash(registry, &cwd)),
        ("PostToolUse", _) => match &input.tool.file_path {
            Some(path) => Ok(after_edit(registry, &cwd.join(path))),
            None => Ok(ExitCode::SUCCESS),
        },
        _ => Ok(ExitCode::SUCCESS),
    }
}

fn after_edit(registry: &Registry, path: &Path) -> ExitCode {
    let Some(project) = path.parent().and_then(Project::opted_in) else {
        return ExitCode::SUCCESS;
    };
    let Some(relative) = project.relative(path) else {
        return ExitCode::SUCCESS;
    };
    let Some(language) = languages::detect(&relative) else {
        return ExitCode::SUCCESS;
    };
    match (project.languages(), project.is_ignored(&relative)) {
        (Ok(wanted), Ok(false)) if wanted.contains(&language) => {}
        (Ok(_), Ok(_)) => return ExitCode::SUCCESS,
        (Err(error), _) | (_, Err(error)) => return block(&format!("guardian: {error}\n")),
    }
    let mut edited = lint::lint_file(registry, &project.root, &relative);
    // What uses a new declaration may come with the next edit. Later hooks and `lint` say so.
    edited.findings.retain(|finding| finding.id != "S30");
    let linted = vec![edited];
    let files = match lint::with_baseline(&project, linted) {
        Ok((files, _)) => files,
        Err(error) => return block(&format!("guardian: {error}\n")),
    };
    let rules = report::render(registry, &files, Show::Rules, Some(FINDINGS_SHOWN_MAX));
    let suggestions = report::render(
        registry,
        &files,
        Show::Suggestions,
        Some(FINDINGS_SHOWN_MAX),
    );
    if rules.rules > 0 || !files.iter().all(|file| file.notes.is_empty()) {
        return block(&format!(
            "{}guardian: fix these rule violations (AGENTS.md), or add an exception.\n{}",
            rules.text, suggestions.text
        ));
    }
    // The note that a file can't be parsed is in the rules' text. It says what the next edit
    // may already mend, so it doesn't block.
    let mut context = rules.text;
    if suggestions.suggestions > 0 {
        append(
            &mut context,
            format_args!(
                "guardian suggestions (advice, not rules):\n{}",
                suggestions.text
            ),
        );
    }
    if !context.is_empty() {
        let output = serde_json::json!({
            "hookSpecificOutput": { "hookEventName": "PostToolUse", "additionalContext": context }
        });
        println!("{output}");
    }
    ExitCode::SUCCESS
}

fn after_bash(registry: &Registry, cwd: &Path) -> ExitCode {
    let Some(project) = Project::opted_in(cwd).filter(|project| project.git) else {
        return ExitCode::SUCCESS;
    };
    // Outside a repository git can answer for, there is nothing to compare against.
    let Ok(files) = lint::changed(registry, &project, "HEAD", &[".".to_owned()]) else {
        return ExitCode::SUCCESS;
    };
    let rendered = report::render(registry, &files, Show::Rules, Some(FINDINGS_SHOWN_MAX));
    let state = project.root.join(BASH_STATE);
    if std::fs::read_to_string(&state).is_ok_and(|previous| previous == rendered.text) {
        return ExitCode::SUCCESS;
    }
    crate::git::ignore_own_folder(&project.root);
    // Without the state the hook still works; it just repeats itself.
    let saved = std::fs::create_dir_all(project.root.join(".guardian"))
        .and_then(|()| std::fs::write(&state, &rendered.text));
    if let Err(error) = saved {
        eprintln!("guardian: {}: {error}", state.display());
    }
    if rendered.rules == 0 {
        return ExitCode::SUCCESS;
    }
    block(&format!(
        "{}guardian: a command changed code that breaks these rules (AGENTS.md); fix them first.\n",
        rendered.text
    ))
}

fn stop(cwd: &Path) -> ExitCode {
    let Some(project) = Project::opted_in(cwd).filter(|project| project.git) else {
        return ExitCode::SUCCESS;
    };
    let (wanted, ignored) = match (project.languages(), crate::config::ignored(&project.root)) {
        (Ok(wanted), Ok(ignored)) => (wanted, ignored),
        (Err(error), _) | (_, Err(error)) => return block(&format!("guardian: {error}\n")),
    };
    crate::mutate::remove_leftovers(&project.build_root(cwd, &wanted));
    let reason = match unchecked(&project, &wanted, &ignored) {
        Ok(None) => return ExitCode::SUCCESS,
        Ok(Some(reason)) => reason,
        Err(error) => return block(&format!("guardian: {error}\n")),
    };
    let output = serde_json::json!({ "decision": "block", "reason": reason });
    println!("{output}");
    ExitCode::SUCCESS
}

/// Why the work isn't done yet, or None when the last check passed on the source as it is.
fn unchecked(
    project: &Project,
    wanted: &[Language],
    ignored: &[String],
) -> Result<Option<String>, String> {
    assert!(project.git, "only git says what changed");
    let root = &project.root;
    let report = check::read_report(root);
    let last = match &report {
        Some(report) if report.is_quick_pass => Last::Quick,
        Some(report) if !report.passed => Last::Failed,
        Some(_) | None => Last::Older,
    };
    if let Some(report) = &report
        && report.passed
        && report.fingerprint == check::fingerprint(root, wanted)?
    {
        return Ok(None);
    }
    // A check from before the first commit names none, and a commit can be gone since.
    let since = report
        .map(|report| report.commit)
        .filter(|commit| crate::git::resolve_base(root, commit).is_ok())
        .unwrap_or_else(|| check::default_base(root).commit);
    assert!(
        !since.is_empty(),
        "there is always something to compare with"
    );
    let mut changed = check::changed_sources(root, &since, wanted)?;
    changed.retain(|path| !crate::config::is_in(ignored, path));
    let is_unchecked = last != Last::Older || !changed.is_empty();
    Ok(is_unchecked.then(|| stop_reason(&changed, last)))
}

/// How the last check ended, where the work isn't done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Last {
    Failed,
    /// It was a `--quick` one, and found nothing.
    Quick,
    /// It passed before the last change, or there was none.
    Older,
}

fn stop_reason(changed: &[String], last: Last) -> String {
    let report = check::REPORT;
    let first = match last {
        Last::Quick => "The last check was a `--quick` one, which leaves out the call graph, \
                        mutation testing and fuzzing."
            .to_owned(),
        Last::Failed => format!("The last `guardian check` failed (see {report})."),
        Last::Older => format!(
            "Source changed since the last passing `guardian check`: {}.",
            changed.join(", ")
        ),
    };
    format!(
        "{first} Before you call the work done, run `guardian check`, deal with what it reports, \
         and quote {report} in your summary. If you are stopping to ask the user something \
         instead, say so and stop again."
    )
}

fn block(message: &str) -> ExitCode {
    eprint!("{message}");
    ExitCode::from(BLOCKING_EXIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hook inputs parse with unknown fields ignored and missing ones defaulted.
    #[test]
    fn inputs_parse_leniently() {
        let text = r#"{"hook_event_name":"PostToolUse","tool_name":"Edit",
            "tool_input":{"file_path":"/p/src/a.zig","old_string":"x"},"session_id":"s"}"#;
        let input: Input = serde_json::from_str(text).expect("a PostToolUse event parses");
        assert_eq!(input.tool_name, "Edit");
        assert_eq!(
            input.tool.file_path.as_deref(),
            Some(Path::new("/p/src/a.zig"))
        );
        assert!(!input.stop_hook_active);
        let stop: Input =
            serde_json::from_str(r#"{"hook_event_name":"Stop","stop_hook_active":true}"#)
                .expect("a Stop event parses");
        assert!(stop.stop_hook_active);
    }

    /// Installing adds guardian's entries, keeps every other setting and hook, and is a
    /// no-op the second time.
    #[test]
    fn hooks_merge_into_existing_settings() {
        let settings = serde_json::json!({
            "model": "opus",
            "hooks": { "PostToolUse": [{
                "matcher": "Bash",
                "hooks": [{ "type": "command", "command": "other" }]
            }] }
        });
        let updated = with_hooks(settings, "/bin/guardian").expect("an object merges");
        assert_eq!(updated["model"], "opus");
        let post = updated["hooks"]["PostToolUse"].as_array().expect("a list");
        assert_eq!(post.len(), 2);
        assert_eq!(post[0]["hooks"][0]["command"], "other");
        assert_eq!(post[1]["hooks"][0]["command"], "/bin/guardian hook");
        assert_eq!(post[1]["matcher"], "Edit|MultiEdit|Write|Bash");
        assert_eq!(
            updated["hooks"]["Stop"][0]["hooks"][0]["command"],
            "/bin/guardian hook"
        );
        assert_eq!(
            with_hooks(updated.clone(), "/bin/guardian").expect("still merges"),
            updated
        );
        assert!(with_hooks(serde_json::json!([]), "g").is_err());
    }

    #[test]
    fn stop_reasons_name_the_cause() {
        assert!(stop_reason(&["src/a.zig".to_owned()], Last::Older).contains("src/a.zig"));
        assert!(stop_reason(&[], Last::Failed).starts_with("The last `guardian check` failed"));
        assert!(stop_reason(&[], Last::Quick).contains("`--quick`"));
    }
}
