//! guardian: Power of Ten rules for Zig and Rust, checked by one analyser that runs on any source
//! tree. Nothing is copied into the project being checked.
//!
//! S13 exception: a command-line tool; it writes its output to stdout and errors to stderr.
//!
//! R3 exception: guardian is a short-lived tool. It allocates what each file and command
//! needs, and the operating system takes it all back when it exits.

use guardian::check::format;
use guardian::registry::{self, Language};
use guardian::{agents, callgraph, check, fuzz, hook, init, lint, mutate, reduce, scope, triage};
use std::process::ExitCode;

const USAGE: &str = "\
usage: guardian <command> [options]

  init zig|rust [<dir>] [--no-check] [--no-git]
           A project with guardian's rules: AGENTS.md, the build files, starter code
           and the git pre-commit hook. Existing files and hooks are kept, never overwritten.
  hooks [--install]
           Shows the Claude Code hooks guardian needs in your user settings; --install adds
           them, keeping everything else, after backing the file up.
  scope [--files]
           What would be checked: the languages, builds and folders, what is left out and
           why, and what looks wrong. Fails when something does. --files lists every file.
  lint [--advice] [--changed[=<ref>]] [<path>...]
           The rules, per file. --advice adds the suggestions. --changed keeps only
           lines changed since <ref> (default HEAD) and untracked files, with no baseline.
  baseline [<path>...]
           Record today's rule violations in guardian-baseline.txt.
  check [--base=<ref>] [--all] [--quick]
           Everything before calling work done: the tests in debug and safe builds, and
           every rule on lines changed since the last passing check, Clippy's at guardian's
           levels too. What doesn't compile fails it anywhere, and so do Clippy's warnings at
           a project's own `[lints]`. Rust packages whose files are as they were when their
           tests passed are left out; --all runs them too. --base chooses the commit to
           compare with. --quick runs only the tests and lints, and is no pass. Writes
           .guardian/check-report.txt.
  format [--changed=<ref>]
           Whether the files changed since <ref> (default HEAD) are laid out as cargo fmt or
           zig fmt would, as check asks. Changes nothing. The pre-commit hook runs it.
  report [--refresh] [--json]
           Everything guardian knows, ranked as a plan of work: the rules over the whole
           project, fresh, and the last check's steps, findings grouped by cause, and what
           changed since the last report. Writes .guardian/report.md and a snapshot in
           .guardian/history/. --refresh runs check first; --json prints it all as JSON.
  callgraph
           Recursion across files, stack arrays and the deepest call chain, from the
           compiler's LLVM IR.
  mutate [--changed[=<ref>]] [--workers <n>] [--seed <n>] [--shard <n>/<count>]
         [<file or folder>...]
  mutate --merge <results>...
           Mutation testing: one-token changes the tests should notice, in the files named or
           the whole project, which can take long. --changed keeps only functions changed
           since <ref>, in files changed since it. --seed gives the tests the seed a report
           named, to replay it. --shard 2/8 takes the second of eight shares, one for each
           machine; --merge then adds the results they left in .guardian/mutants.txt to this
           project's.
  fuzz [--runs <n>]
           Runs the fuzz tests for <n> inputs each (default 100000).
  reduce <file> <ID|unparsed|crash>
           The smallest part of a file that still gives that finding, that guardian still
           can't parse, or that still crashes it: for a bug report.
  hook     Claude Code's PostToolUse and Stop hook; reads the event on stdin.
  explain [<ID or section>]
           A rule in full, with its reason and examples: `guardian explain R7`. AGENTS.md has
           them in short. Without an ID, all of them.
  agents zig|rust [--verify <path>]
           Print the language's AGENTS.md. With --verify, check that <path> matches it.

guardian <command> --help prints a command's part of this, and guardian --version the version.";

fn main() -> ExitCode {
    // Cargo calls guardian for the compiler in the call graph's builds.
    if let Some(code) = guardian::languages::rust::wrapper::run() {
        return code;
    }
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match run(&arguments) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("guardian: {message}");
            ExitCode::from(2)
        }
    }
}

/// What `USAGE` says of one command. None when it isn't there.
fn usage_of(command: &str) -> Option<String> {
    let mut is_inside = false;
    let mut found = String::new();
    for line in USAGE.lines() {
        // A command stands two spaces in, and what is said of it further.
        let entry = line
            .strip_prefix("  ")
            .filter(|rest| !rest.starts_with(' '));
        if entry.is_some() || line.is_empty() {
            is_inside = entry.is_some_and(|entry| entry.split(' ').next() == Some(command));
        }
        if is_inside {
            found.push_str(line);
            found.push('\n');
        }
    }
    assert!(found.len() <= USAGE.len(), "it is a part of it");
    (!found.is_empty()).then_some(found)
}

fn run(arguments: &[String]) -> Result<ExitCode, String> {
    if let [command, flag] = arguments
        && matches!(flag.as_str(), "--help" | "-h")
        && let Some(usage) = usage_of(command)
    {
        print!("{usage}");
        return Ok(ExitCode::SUCCESS);
    }
    let registry = registry::load().map_err(|error| error.to_string())?;
    match arguments.split_first() {
        Some((command, rest)) if command == "lint" => lint::command(&registry, rest),
        Some((command, rest)) if command == "scope" => scope::command(rest),
        Some((command, rest)) if command == "baseline" => lint::baseline_command(&registry, rest),
        Some((command, rest)) if command == "check" => check::command(&registry, rest),
        Some((command, rest)) if command == "format" => format::command(rest),
        Some((command, rest)) if command == "report" => triage::command(&registry, rest),
        Some((command, rest)) if command == "callgraph" => callgraph::command(&registry, rest),
        Some((command, rest)) if command == "mutate" => mutate::command(&registry, rest),
        Some((command, rest)) if command == "fuzz" => fuzz::command(rest),
        Some((command, rest)) if command == "reduce" => reduce::command(&registry, rest),
        Some((command, _)) if command == "hook" => hook::command(&registry),
        Some((command, rest)) if command == "hooks" => hook::hooks_command(rest),
        Some((command, rest)) if command == "init" => init::command(&registry, rest),
        Some((command, rest)) if command == "agents" => agents_command(&registry, rest),
        Some((command, rest)) if command == "explain" => agents::explain_command(&registry, rest),
        Some((command, _)) if matches!(command.as_str(), "--version" | "-V") => {
            println!("guardian {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        Some((command, _)) if !matches!(command.as_str(), "help" | "--help" | "-h") => {
            Err(format!("unknown command `{command}`\n{USAGE}"))
        }
        Some(_) | None => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn agents_command(registry: &registry::Registry, arguments: &[String]) -> Result<ExitCode, String> {
    let (language, verify) = match arguments {
        [language] => (language, None),
        [language, flag, path] if flag == "--verify" => (language, Some(path)),
        _ => return Err(USAGE.to_owned()),
    };
    let language = Language::from_name(language)
        .ok_or_else(|| format!("no rules for `{language}`\n{USAGE}"))?;
    let text = agents::render(registry, language).map_err(|error| error.to_string())?;
    let Some(path) = verify else {
        print!("{text}");
        return Ok(ExitCode::SUCCESS);
    };
    let existing = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    if existing == text {
        return Ok(ExitCode::SUCCESS);
    }
    let name = language.name();
    eprintln!("guardian: {path} is out of date; run `guardian agents {name} > {path}`");
    Ok(ExitCode::FAILURE)
}
