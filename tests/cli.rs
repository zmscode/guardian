//! End-to-end: the guardian binary run on scratch git repositories, as a developer, a git
//! hook and Claude Code's hooks would run it. Nothing here builds a project, so all of it takes
//! about a second: `builds.rs` has the tests that do.

mod common;

use common::{Repo, check_report, stderr, stdout};
use std::path::Path;
use std::process::Output;

/// A repository that opted in to the hooks with a generated AGENTS.md.
fn opted_in(name: &str) -> Repo {
    let repo = Repo::new(name);
    repo.write(
        "AGENTS.md",
        "# AGENTS.md: Zig engineering rules (guardian)\n",
    );
    repo
}

fn hook(repo: &Repo, event: &serde_json::Value) -> Output {
    repo.guardian_with_input(&["hook"], &event.to_string())
}

fn edit_event(path: &Path) -> serde_json::Value {
    serde_json::json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "Edit",
        "tool_input": { "file_path": path },
        "cwd": "/",
    })
}

/// What guardian keeps in `.guardian/` stays out of git, also where the project doesn't ignore it.
#[test]
fn guardians_folder_is_no_change() {
    for command in ["check", "report"] {
        let repo = Repo::new("own-folder");
        repo.write("guardian.toml", "languages = [\"zig\"]\n");
        repo.write("src/a.zig", "const a = 1;\n");
        repo.commit();
        let ran = repo.guardian(&[command]);
        assert!(repo.file(".guardian").is_dir(), "{}", stderr(&ran));
        let mut git = std::process::Command::new("git");
        git.args(["status", "--porcelain"]).current_dir(&repo.path);
        let status = git.output().expect("git runs");
        assert!(status.status.success(), "{}", stderr(&status));
        assert_eq!(stdout(&status), "", "after `{command}`");
    }
}

/// guardian says which version it is, and what one command does: `mutate`'s two forms, and
/// nothing of the command after it.
#[test]
fn the_version_and_a_commands_help_are_printed() {
    let repo = Repo::new("help");
    let version = repo.guardian(&["--version"]);
    assert!(version.status.success(), "{}", stderr(&version));
    let expected = format!("guardian {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(stdout(&version), expected);
    let help = repo.guardian(&["mutate", "--help"]);
    assert!(help.status.success(), "{}", stderr(&help));
    let text = stdout(&help);
    assert!(text.starts_with("  mutate [--changed"), "{text}");
    assert!(text.contains("\n  mutate --merge <results>...\n"), "{text}");
    assert!(!text.contains("fuzz [--runs"), "{text}");
    assert!(!repo.file(".guardian").exists(), "nothing ran");
    assert_eq!(repo.guardian(&["nothing", "--help"]).status.code(), Some(2));
}

/// `lint` fails on a rule finding, shows where and how to fix it, and passes once the
/// baseline records it.
#[test]
fn lint_reports_findings_and_honours_the_baseline() {
    let repo = Repo::new("lint");
    repo.write("src/a.zig", "const a = 1;\n// TODO: finish\n");
    let failed = repo.guardian(&["lint"]);
    assert_eq!(failed.status.code(), Some(1));
    assert!(
        stdout(&failed).contains("src/a.zig:2:4: R20 TODO comment"),
        "{}",
        stdout(&failed)
    );
    assert!(stdout(&failed).contains("R20 No new dependencies, no new TODOs: Finish the work"));

    assert!(repo.guardian(&["baseline"]).status.success());
    let passed = repo.guardian(&["lint"]);
    assert!(passed.status.success(), "{}", stdout(&passed));

    // The baseline doesn't cover a new violation in the same file.
    repo.write("src/a.zig", "// TODO: one\n// TODO: two\n");
    assert_eq!(repo.guardian(&["lint"]).status.code(), Some(1));
}

/// `lint --changed` holds changed lines to every rule and leaves old lines alone.
/// `report` informs and never fails: it lints the whole project, groups what it finds, and
/// writes the plan, with or without a check to read.
#[test]
fn report_ranks_findings_and_never_fails() {
    let repo = Repo::new("report");
    repo.write(
        "src/a.zig",
        "// TODO: finish\nvar counter: u32 = 0;\n// TODO: and this\n",
    );
    repo.write("src/b.zig", "// TODO: here too\n");
    let output = repo.guardian(&["report"]);
    assert!(output.status.success(), "{}", stdout(&output));
    let summary = stdout(&output);
    assert!(summary.contains("check: none yet"), "{summary}");
    assert!(
        summary.contains("lint: 4 finding(s), no baseline"),
        "{summary}"
    );
    let plan = std::fs::read_to_string(repo.file(".guardian/report.md")).expect("written");
    let first_r6 = plan
        .find("### 1. R6 ")
        .expect("structure comes before style");
    let todos = plan
        .find("R20 No new dependencies, no new TODOs: TODO comment")
        .expect("grouped");
    assert!(first_r6 < todos, "{plan}");
    assert!(
        plan.contains("style · mechanical · 3 in 2 file(s), from `lint`."),
        "{plan}"
    );
    // With a baseline, the report says how much of it is fixed; a stale exception is named.
    assert!(repo.guardian(&["baseline"]).status.success());
    repo.write(
        "src/b.zig",
        "const a: u32 = 0;\n// R6 exception: nothing here\nconst fixed: u32 = 1;\n",
    );
    let reported = repo.guardian(&["report"]);
    let summary_after = stdout(&reported);
    let fixed = "the baseline records 4, 1 of them fixed: lower it with `guardian baseline`";
    assert!(summary_after.contains(fixed), "{summary_after}");
    assert!(
        summary_after.contains("exceptions: 1, 1 with a weak reason, 1 stale"),
        "{summary_after}"
    );
    let plan_after = std::fs::read_to_string(repo.file(".guardian/report.md")).expect("written");
    assert!(
        plan_after.contains("- `src/b.zig:2` R6 (weak and stale): nothing here"),
        "{plan_after}"
    );

    // The second report compares with the first; --json carries the same.
    assert!(
        summary_after.contains("since the last report ("),
        "{summary_after}"
    );
    assert!(plan_after.contains("### Better"), "{plan_after}");
    let json = repo.guardian(&["report", "--json"]);
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&json)).expect("json");
    assert_eq!(parsed["lint"]["found"], 3, "{parsed}");
    assert!(parsed["since"]["changes"].is_array(), "{parsed}");
}

#[test]
fn lint_changed_checks_only_changed_lines() {
    let repo = Repo::new("changed");
    repo.write("src/a.zig", "// TODO: old\n");
    repo.commit();
    assert!(repo.guardian(&["lint", "--changed"]).status.success());
    repo.write("src/a.zig", "// TODO: old\n// FIXME: new\n");
    let output = repo.guardian(&["lint", "--changed"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).contains("src/a.zig:2:4: R20 FIXME"));
    assert!(!stdout(&output).contains(":1:"));
}

/// The edit hook blocks on a rule finding in an opted-in project, and stays silent in a
/// project that didn't opt in, or on a clean file.
#[test]
fn edit_hook_blocks_only_in_opted_in_projects() {
    let repo = opted_in("edit-hook");
    repo.write("src/a.zig", "// XXX: hack\n");
    let blocked = hook(&repo, &edit_event(&repo.file("src/a.zig")));
    assert_eq!(blocked.status.code(), Some(2));
    assert!(stderr(&blocked).contains("src/a.zig:1:4: R20 XXX comment"));

    repo.write("src/a.zig", "const a = 1;\n");
    let clean = hook(&repo, &edit_event(&repo.file("src/a.zig")));
    assert!(clean.status.success());
    assert_eq!(stdout(&clean), "");

    let other = Repo::new("not-opted-in");
    other.write("src/a.zig", "// XXX: hack\n");
    let ignored = hook(&other, &edit_event(&other.file("src/a.zig")));
    assert!(ignored.status.success());
    assert_eq!(stderr(&ignored), "");
}

/// A Rust project is linted when it says it is Rust: its `.rs` files, at the line and column of
/// each finding, but not what Cargo built in `target`, and not `.rs` files in a Zig project,
/// even one with a `Cargo.toml`.
#[test]
fn rust_projects_are_linted_when_they_say_so() {
    let repo = Repo::new("rust-lint");
    repo.write("Cargo.toml", "[package]\nname = \"a\"\n");
    repo.write("src/lib.rs", "pub fn run() {\n    loop {}\n}\n");
    // A module may have the name of Cargo's folder; only the folder beside Cargo.toml is output.
    repo.write("src/target/mod.rs", "// TODO: finish\n");
    repo.write("target/debug/build/out.rs", "// TODO: generated\n");
    repo.write("build.zig", "");
    let zig_only = repo.guardian(&["lint"]);
    assert!(zig_only.status.success(), "{}", stdout(&zig_only));

    repo.write("guardian.toml", "languages = [\"rust\"]\n");
    let failed = repo.guardian(&["lint"]);
    assert_eq!(failed.status.code(), Some(1));
    let text = stdout(&failed);
    assert!(text.contains("src/lib.rs:2:5: R2 "), "{text}");
    assert!(text.contains("src/target/mod.rs:1:4: R20 "), "{text}");
    assert!(!text.contains("out.rs"), "{text}");

    assert!(repo.guardian(&["baseline"]).status.success());
    let passed = repo.guardian(&["lint"]);
    assert!(passed.status.success(), "{}", stdout(&passed));
}

/// A Rust file that no target reaches is found, in the package it belongs to, unless it says why.
#[test]
fn lint_finds_unreached_rust_files() {
    let repo = Repo::new("rust-unreached");
    repo.write("guardian.toml", "languages = [\"rust\"]\n");
    repo.write("Cargo.toml", "[workspace]\nmembers = [\"a\"]\n");
    repo.write("a/Cargo.toml", "[package]\nname = \"a\"\n");
    repo.write("a/src/lib.rs", "mod used;\n");
    repo.write("a/src/used.rs", "");
    repo.write("a/src/lost.rs", "#[test]\nfn f() {\n    assert!(g());\n}\n");
    repo.write(
        "a/src/kept.rs",
        "//! R10 exception: an example for the docs.\n",
    );
    // In no package, so nothing can be said of it.
    repo.write("scripts/a.rs", "");
    let linted = repo.guardian(&["lint"]);
    let text = stdout(&linted);
    let expected = "a/src/lost.rs:1:1: R10 nothing the build compiles imports this file, so its \
                    tests never run";
    assert!(text.contains(expected), "{text}");
    assert_eq!(text.matches(": R10 ").count(), 1, "{text}");
}

/// A Rust file that can't be parsed, as while it is half-written, gets a note and the checks
/// that need no syntax tree. The note fails neither `lint` nor the edit hook; a rule does.
#[test]
fn unparsed_rust_files_get_a_note_not_a_block() {
    let repo = Repo::new("rust-unparsed");
    repo.write(
        "AGENTS.md",
        "# AGENTS.md: Rust engineering rules (guardian)\n",
    );
    repo.write("src/lib.rs", "pub fn run() {\n    let a = (1;\n");
    let linted = repo.guardian(&["lint"]);
    let text = format!("{}{}", stdout(&linted), stderr(&linted));
    assert!(linted.status.success(), "{text}");
    assert!(text.contains("src/lib.rs: can't be parsed"), "{text}");

    let noted = hook(&repo, &edit_event(&repo.file("src/lib.rs")));
    let context = format!("{}{}", stdout(&noted), stderr(&noted));
    assert!(noted.status.success(), "{context}");
    assert!(context.contains("can't be parsed"), "{context}");

    repo.write("src/lib.rs", "// XXX: hack\npub fn run() {\n");
    let blocked = hook(&repo, &edit_event(&repo.file("src/lib.rs")));
    assert_eq!(blocked.status.code(), Some(2), "{}", stderr(&blocked));
    assert!(stderr(&blocked).contains("src/lib.rs:1:4: R20 XXX comment"));
}

/// The Bash hook reports a broken rule once, not after every later command.
#[test]
fn bash_hook_reports_each_change_once() {
    let repo = opted_in("bash-hook");
    repo.commit();
    repo.write("src/a.zig", "// TODO: from a script\n");
    let event = serde_json::json!({
        "hook_event_name": "PostToolUse", "tool_name": "Bash", "cwd": repo.path,
    });
    assert_eq!(hook(&repo, &event).status.code(), Some(2));
    assert!(
        hook(&repo, &event).status.success(),
        "the same report isn't repeated"
    );
}

/// The Stop hook blocks while source changed since the last passing check, lets a second
/// stop through, and is satisfied by a passing `guardian check`.
#[test]
fn stop_hook_wants_a_passing_check() {
    let repo = opted_in("stop-hook");
    repo.write("guardian.toml", "no_build = true\n");
    repo.commit();
    let stop = serde_json::json!({ "hook_event_name": "Stop", "cwd": repo.path });
    assert_eq!(stdout(&hook(&repo, &stop)), "", "nothing changed yet");

    repo.write("src/a.zig", "const a = 1;\n");
    let blocked = stdout(&hook(&repo, &stop));
    assert!(blocked.contains("\"decision\":\"block\""), "{blocked}");
    assert!(blocked.contains("src/a.zig"));
    let again = serde_json::json!({
        "hook_event_name": "Stop",
        "cwd": repo.path,
        "stop_hook_active": true
    });
    assert_eq!(stdout(&hook(&repo, &again)), "");

    let check = repo.guardian(&["check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    let report = std::fs::read_to_string(repo.file(".guardian/check-report.txt"))
        .expect("check writes a report");
    assert!(report.contains("result: pass"));
    assert_eq!(
        stdout(&hook(&repo, &stop)),
        "",
        "a passing check satisfies the hook"
    );

    repo.write("src/a.zig", "const a = 2;\n");
    assert!(
        stdout(&hook(&repo, &stop)).contains("block"),
        "a later edit needs a new check"
    );
}

/// The last check's commit can be none, from before the first, or gone since. git can't compare
/// with it, which doesn't mean that nothing changed.
#[test]
fn stop_hook_compares_when_the_checked_commit_is_gone() {
    let repo = opted_in("stop-hook-gone");
    repo.commit();
    let stop = serde_json::json!({ "hook_event_name": "Stop", "cwd": repo.path });
    repo.write("src/a.zig", "const a = 1;\n");
    repo.commit();
    repo.write("src/a.zig", "const a = 2;\n");
    for commit in ["none", "0123456789012345678901234567890123456789"] {
        repo.write(
            ".guardian/check-report.txt",
            &format!("commit: {commit}\nfingerprint: f00d\nresult: pass\n"),
        );
        let blocked = hook(&repo, &stop);
        let text = stdout(&blocked);
        assert!(text.contains("src/a.zig"), "{text}{}", stderr(&blocked));
    }
}

/// The Stop hook passes over changes in the folders in `ignore`, and blocks with the error when
/// the setting can't be read.
#[test]
fn stop_hook_reads_ignored_folders() {
    let repo = Repo::new("stop-hook-ignore");
    repo.write("guardian.toml", "ignore = [\"examples\"]\n");
    repo.commit();
    let stop = serde_json::json!({ "hook_event_name": "Stop", "cwd": repo.path });
    repo.write("examples/a.zig", "const a = 1;\n");
    let passed = hook(&repo, &stop);
    assert!(passed.status.success(), "{}", stderr(&passed));
    assert_eq!(stdout(&passed), "");

    repo.write("src/a.zig", "const a = 1;\n");
    repo.write("guardian.toml", "ignore = \"examples\"\n");
    let blocked = hook(&repo, &stop);
    assert_eq!(blocked.status.code(), Some(2), "{}", stdout(&blocked));
    let error = "guardian: guardian.toml: `ignore` must be a list of folders";
    assert!(stderr(&blocked).contains(error), "{}", stderr(&blocked));
}

/// `scope` says what is checked and left out, `--files` names each file, and a language that
/// the build isn't in fails it, and `check` too, which would otherwise test nothing and pass.
#[test]
fn scope_shows_what_is_checked_and_what_looks_wrong() {
    let repo = Repo::new("scope");
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nedition = \"2024\"\n",
    );
    repo.write("src/lib.rs", "pub mod a;\n");
    repo.write("src/a.rs", "pub const A: u8 = 1;\n");
    repo.write("samples/bad.rs", "pub const B: u8 = 1;\n");
    repo.write("guardian.toml", "ignore = [\"samples\"]\n");
    repo.commit();
    let right = repo.guardian(&["scope"]);
    let text = stdout(&right);
    assert!(right.status.success(), "{text}{}", stderr(&right));
    for expected in [
        "languages: rust (from the build file at the root)",
        "checked: 2 file(s)\n  src/ 2\n",
        "left out: 1 file(s), `ignore` names samples/",
        "the commit that opted in to guardian",
    ] {
        assert!(text.contains(expected), "{expected}\n{text}");
    }
    assert!(!text.contains("looks wrong"), "{text}");
    assert!(stdout(&repo.guardian(&["scope", "--files"])).contains("  src/a.rs\n"));

    repo.write("guardian.toml", "languages = [\"zig\"]\n");
    let wrong = repo.guardian(&["scope"]);
    assert_eq!(wrong.status.code(), Some(1), "{}", stdout(&wrong));
    assert!(stdout(&wrong).contains("this is a rust build"));
    let first = repo.guardian(&["check"]);
    assert_eq!(first.status.code(), Some(1), "{}", stderr(&first));
    assert!(stderr(&first).contains("the first check here"));
    let report = check_report(&repo);
    assert!(
        report.contains("scope: fail: this is a rust build"),
        "{report}"
    );
    assert!(!stderr(&repo.guardian(&["check"])).contains("the first check here"));
}

/// A project with nothing to build fails `check`, which ran no test, unless it says so.
#[test]
fn check_fails_with_nothing_to_build() {
    let repo = Repo::new("no-build");
    repo.write("src/a.zig", "const a = 1;\n");
    repo.commit();
    assert_eq!(repo.guardian(&["check"]).status.code(), Some(1));
    let failed = check_report(&repo);
    assert!(
        failed.contains("scope: fail: there is no build here"),
        "{failed}"
    );
    repo.write("guardian.toml", "no_build = true\n");
    let passed = repo.guardian(&["check"]);
    assert!(passed.status.success(), "{}", check_report(&repo));
}

/// Committing what failed the first check doesn't take it out of the next one.
#[test]
fn a_failed_first_check_keeps_its_base() {
    let repo = Repo::new("failed-base");
    repo.write("guardian.toml", "no_build = true\n");
    repo.write("src/a.zig", "const a = 1;\n");
    repo.commit();
    repo.write("src/a.zig", "// TODO: unfinished\n");
    assert_eq!(repo.guardian(&["check"]).status.code(), Some(1));
    repo.commit();
    let again = repo.guardian(&["check"]);
    assert_eq!(again.status.code(), Some(1), "{}", check_report(&repo));
}

/// `check` fails on a rule broken in changed code, and says so in its report.
#[test]
fn check_fails_on_changed_lines_that_break_rules() {
    let repo = Repo::new("check");
    repo.commit();
    repo.write("src/a.zig", "// TODO: unfinished\n");
    let check = repo.guardian(&["check"]);
    assert_eq!(check.status.code(), Some(1));
    let report = std::fs::read_to_string(repo.file(".guardian/check-report.txt"))
        .expect("check writes a report");
    assert!(report.contains("result: fail"));
    assert!(report.contains("lint-changed: fail (1 rule violation(s))"));
}

/// `init rust` in a project with guardian's rules for Zig keeps its AGENTS.md, and writes a
/// `guardian.toml` that names both languages, so the Rust is checked too.
#[test]
fn init_rust_beside_zig_names_both() {
    let repo = opted_in("init-rust-beside-zig");
    let init = repo.guardian(&["init", "rust", ".", "--no-check", "--no-git"]);
    assert!(init.status.success(), "{}", stderr(&init));
    assert!(
        stderr(&init).contains("kept your AGENTS.md"),
        "{}",
        stderr(&init)
    );
    let config = std::fs::read_to_string(repo.file("guardian.toml")).expect("written");
    assert!(
        config.contains("languages = [\"zig\", \"rust\"]"),
        "{config}"
    );
}

/// `init` leaves a project's own git hooks on, wherever they are, and says what to add to them.
#[test]
fn init_keeps_the_projects_own_hooks() {
    let repo = Repo::new("init-hooks");
    repo.write("tools/hooks/pre-commit", "#!/bin/sh\nexit 0\n");
    repo.git(&["config", "core.hooksPath", "tools/hooks"]);
    let init = repo.guardian(&["init", "rust", ".", "--no-check"]);
    let said = stderr(&init);
    assert!(init.status.success(), "{said}");
    assert!(
        said.contains("add these lines to `tools/hooks/pre-commit`"),
        "{said}"
    );
    assert!(said.contains("guardian lint --changed=HEAD"), "{said}");
    assert!(!said.contains("pre-commit hook on"), "{said}");
    assert!(!repo.file(".githooks").exists());
    let config = std::fs::read_to_string(repo.file(".git/config")).expect("git's settings");
    assert!(config.contains("hooksPath = tools/hooks"), "{config}");

    let usual = Repo::new("init-usual-hooks");
    usual.write(".git/hooks/pre-push", "#!/bin/sh\nexit 0\n");
    let said_usual = stderr(&usual.guardian(&["init", "rust", ".", "--no-check"]));
    assert!(said_usual.contains(".git/hooks/pre-commit"), "{said_usual}");
    let unset = std::fs::read_to_string(usual.file(".git/config")).expect("git's settings");
    assert!(!unset.contains("hooksPath"), "{unset}");

    let fresh = Repo::new("init-no-hooks");
    let said_fresh = stderr(&fresh.guardian(&["init", "rust", ".", "--no-check"]));
    assert!(said_fresh.contains("pre-commit hook on"), "{said_fresh}");
    assert!(fresh.file(".githooks/pre-commit").exists());
}

/// `init rust` keeps a project's own `clippy.toml`, and says what it doesn't ban.
#[test]
fn init_rust_says_what_your_clippy_configuration_lacks() {
    let repo = Repo::new("init-rust-clippy");
    let own = "max-fn-params-bools = 2\n";
    repo.write("clippy.toml", own);
    let init = repo.guardian(&["init", "rust", ".", "--no-check", "--no-git"]);
    let said = stderr(&init);
    assert!(init.status.success(), "{said}");
    assert!(said.contains("kept your clippy.toml"), "{said}");
    assert!(
        said.contains("core::result::Result::unwrap_or_default"),
        "{said}"
    );
    let kept = std::fs::read_to_string(repo.file("clippy.toml")).expect("it stays");
    assert_eq!(kept, own);
}

/// A folder in `ignore` is left out of `lint`, but a file in it that is named is still linted.
#[test]
fn lint_leaves_ignored_folders_out() {
    let repo = Repo::new("lint-ignore");
    repo.write("guardian.toml", "ignore = [\"tests/fixtures/\"]\n");
    repo.write("src/a.zig", "const a = 1;\n");
    repo.write("tests/fixtures/b.zig", "// TODO: on purpose\n");
    let whole = repo.guardian(&["lint"]);
    assert!(whole.status.success(), "{}", stdout(&whole));
    let named = repo.guardian(&["lint", "tests/fixtures/b.zig"]);
    assert_eq!(named.status.code(), Some(1), "{}", stdout(&named));
    assert!(
        stdout(&named).contains("tests/fixtures/b.zig:1:4: R20"),
        "{}",
        stdout(&named)
    );
}

/// `reduce` prints the smallest part of a file that still has a finding, and refuses one that
/// doesn't have it.
#[test]
fn reduce_prints_the_smallest_part() {
    let repo = Repo::new("reduce");
    repo.write(
        "a.zig",
        "const a = 1;\n\nfn f(b: u8) void {\n    if (b > a) {\n        while (true) {}\n    \
         }\n}\n",
    );
    let reduced = repo.guardian(&["reduce", "a.zig", "R2"]);
    assert!(reduced.status.success(), "{}", stderr(&reduced));
    let smallest = stdout(&reduced);
    assert!(smallest.contains("while(true"), "{smallest}");
    assert_eq!(smallest.trim_end().lines().count(), 1, "{smallest}");
    let refused = repo.guardian(&["reduce", "a.zig", "R1"]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("nothing to keep"),
        "{}",
        stderr(&refused)
    );
}

/// `init rust` in a project that has code keeps its layout: guardian's own `rustfmt.toml` would
/// make `check` fail on every file.
#[test]
fn init_rust_keeps_the_layout_of_existing_code() {
    let repo = Repo::new("init-rust-existing");
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"old\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    repo.write("src/lib.rs", "pub fn one() -> u8 {\n    1\n}\n");
    let init = repo.guardian(&["init", "rust", ".", "--no-check", "--no-git"]);
    assert!(init.status.success(), "{}", stderr(&init));
    assert!(repo.file("AGENTS.md").exists());
    assert!(!repo.file("rustfmt.toml").exists(), "the layout is its own");
}
