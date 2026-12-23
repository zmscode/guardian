//! End-to-end: guardian building, testing and mutating scratch projects with Cargo and Zig.
//! `cli.rs` has the tests that build nothing. A test whose tools aren't installed is skipped.

mod common;

use common::{Repo, check_report, guardian_command, stderr, stdout};
use std::path::Path;
use std::process::{Command, Stdio};

/// A `tests/one.rs` for a project that is about something else: `check` fails with no test.
const ONE_TEST: &str = "#[test]\nfn one_is_read() {\n    assert_eq!(\"1\".parse(), Ok(1));\n}\n";

/// Two packages, `far` on its own and `near` with a dependency on `base`, with a lock file.
fn workspace_repo(name: &str) -> Repo {
    let repo = Repo::new(name);
    repo.write("guardian.toml", "[check.rust]\nnextest = false\n");
    repo.write(".gitignore", "target/\n.guardian/\n");
    repo.write("rustfmt.toml", "hard_tabs = false\n");
    let members = "[workspace]\nmembers = [\"base\", \"far\", \"near\"]\nresolver = \"3\"\n";
    repo.write("Cargo.toml", members);
    for (package, needs) in [
        ("base", ""),
        ("far", ""),
        ("near", "\n[dependencies]\nbase = { path = \"../base\" }\n"),
    ] {
        let manifest = format!(
            "[package]\nname = \"{package}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{needs}"
        );
        repo.write(&format!("{package}/Cargo.toml"), &manifest);
        write_sum(&repo, package, "a + b");
    }
    let mut lock = Command::new("cargo");
    lock.args(["generate-lockfile", "--offline"]);
    let locked = lock.current_dir(&repo.path).output().expect("cargo runs");
    assert!(locked.status.success(), "{}", stderr(&locked));
    repo.commit();
    repo
}

fn write_sum(repo: &Repo, package: &str, sum: &str) {
    let library = format!(
        "pub fn sum(a: u32, b: u32) -> u32 {{\n    {sum}\n}}\n\n\
         #[cfg(test)]\nmod tests {{\n    #[test]\n    fn sum_of_{package}() {{\n        \
         assert_eq!(super::sum(2, 3), 5);\n    }}\n}}\n"
    );
    repo.write(&format!("{package}/src/lib.rs"), &library);
}

/// `check` tests the packages whose files, or those of what they need, changed since they
/// passed. A change that is undone needs no test, and `--all` runs them all.
#[test]
fn check_tests_only_packages_that_changed() {
    if !has("cargo") {
        return;
    }
    let repo = workspace_repo("affected");
    let checked = |arguments: &[&str]| {
        let ran = repo.guardian(arguments);
        let report = check_report(&repo);
        assert!(ran.status.success(), "{report}\n{}", stderr(&ran));
        let log = std::fs::read_to_string(repo.file(".guardian/steps/rust-test-dev.log"));
        (report, log.expect("the step is logged"))
    };
    let kept = "rust-test-dev: pass (kept: nothing it runs changed since it passed)";
    let (first, first_log) = checked(&["check"]);
    assert!(!first.contains("packages; the others"), "{first}");
    assert!(
        ["base", "far", "near"]
            .iter()
            .all(|one| first_log.contains(&format!("sum_of_{one}")))
    );
    assert!(checked(&["check"]).0.contains(kept));

    write_sum(&repo, "base", "b + a");
    let (edited, edited_log) = checked(&["check"]);
    assert!(edited.contains("for 2 of 3 packages"), "{edited}");
    assert!(edited_log.contains("sum_of_near"), "{edited_log}");
    assert!(!edited_log.contains("sum_of_far"), "{edited_log}");
    write_sum(&repo, "base", "a + b");
    write_sum(&repo, "far", "a - b");
    let failed = repo.guardian(&["check"]);
    assert_eq!(failed.status.code(), Some(1), "{}", check_report(&repo));
    write_sum(&repo, "far", "a + b");
    // The pass kept for `base` is of its later text.
    assert!(checked(&["check"]).0.contains("for 2 of 3 packages"));
    let (all, all_log) = checked(&["check", "--all"]);
    assert!(!all.contains(kept), "{all}");
    assert!(all_log.contains("sum_of_far"), "{all_log}");
}

/// The same with nextest, which every project has where it is installed.
#[test]
fn check_uses_nextest_where_it_is_installed() {
    let mut version = Command::new("cargo");
    let version = version.args(["nextest", "--version"]).output();
    if !version.is_ok_and(|output| output.status.success()) {
        eprintln!("cargo-nextest isn't installed; skipping");
        return;
    }
    let repo = workspace_repo("affected-nextest");
    repo.write("guardian.toml", "");
    let log = || {
        let ran = repo.guardian(&["check"]);
        assert!(ran.status.success(), "{}", check_report(&repo));
        std::fs::read_to_string(repo.file(".guardian/steps/rust-test-dev.log"))
            .expect("the step is logged")
    };
    let first = log();
    assert!(first.contains("3 tests run: 3 passed"), "{first}");
    write_sum(&repo, "far", "b + a");
    let second = log();
    assert!(second.contains("1 test run: 1 passed"), "{second}");
    assert!(check_report(&repo).contains("for 1 of 3 packages"));
}

/// Two machines each run their share, and once merged, the whole run has nothing left to do.
#[test]
fn mutate_is_shared_out_and_merged() {
    if !has("cargo") {
        return;
    }
    let repo = workspace_repo("shards");
    let results = repo.file(".guardian/mutants.txt");
    let run = |arguments: &[&str]| {
        let ran = repo.guardian(arguments);
        assert!(ran.status.success(), "{}", stderr(&ran));
        stdout(&ran)
    };
    let one = run(&["mutate", ".", "--shard", "1/2"]);
    std::fs::rename(&results, repo.file(".guardian/one.txt")).expect("the results are there");
    let two = run(&["mutate", ".", "--shard", "2/2"]);
    for package in ["base", "far", "near"] {
        let line = format!("{package}/src/lib.rs: 1 of 1 caught");
        assert!(one.contains(&line) != two.contains(&line), "{one}\n{two}");
    }
    let merged = run(&["mutate", "--merge", ".guardian/one.txt"]);
    assert!(merged.contains("result(s) merged"), "{merged}");
    let whole = run(&["mutate", "."]);
    assert_eq!(whole.matches("1 of 1 caught").count(), 3, "{whole}");
    let log = std::fs::read_to_string(repo.file(".guardian/steps/mutate.log"));
    let log = log.expect("each result is logged");
    assert!(log.lines().all(|line| line.ends_with("(kept)")), "{log}");

    // An edit costs the results of its package and those that need it.
    write_sum(&repo, "near", "b + a");
    run(&["mutate", "."]);
    let after = std::fs::read_to_string(repo.file(".guardian/steps/mutate.log"));
    let after = after.expect("each result is logged");
    let kept = after.lines().filter(|line| line.ends_with("(kept)"));
    assert_eq!(kept.count(), 2, "{after}");
}

/// `check` builds the call graph of a real Zig project and fails on recursion that crosses
/// files, which no per-file check can see. Needs `zig` on the PATH.
#[test]
fn check_finds_recursion_across_files() {
    if Command::new("zig").arg("version").output().is_err() {
        eprintln!("zig isn't installed; skipping");
        return;
    }
    let repo = Repo::new("callgraph");
    repo.write(
        "build.zig",
        "const std = @import(\"std\");\n\
         pub fn build(b: *std.Build) void {\n\
         \x20   const tests = b.addTest(.{ .root_module = b.createModule(.{\n\
         \x20       .root_source_file = b.path(\"src/root.zig\"),\n\
         \x20       .target = b.standardTargetOptions(.{}),\n\
         \x20       .optimize = b.standardOptimizeOption(.{}),\n\
         \x20   }) });\n\
         \x20   b.step(\"test\", \"Run the tests\").dependOn(&b.addRunArtifact(tests).step);\n\
         }\n",
    );
    repo.write(
        "src/root.zig",
        "const std = @import(\"std\");\nconst other = @import(\"other.zig\");\n\n\
         pub fn even(n: u32) bool {\n    if (n == 0) return true;\n    return other.odd(n - \
         1);\n}\n\n\
         test \"even\" {\n    try std.testing.expect(even(4));\n}\n",
    );
    repo.write(
        "src/other.zig",
        "const root = @import(\"root.zig\");\n\n\
         pub fn odd(n: u32) bool {\n    if (n == 0) return false;\n    return root.even(n - \
         1);\n}\n",
    );
    let check = repo.guardian(&["check"]);
    let report = std::fs::read_to_string(repo.file(".guardian/check-report.txt"))
        .expect("check writes a report");
    assert_eq!(check.status.code(), Some(1), "{report}");
    assert!(report.contains("test-debug: pass"), "{report}");
    assert!(report.contains("zig-fmt: pass"), "{report}");
    assert!(
        report.contains("callgraph: fail (2 rule violation(s))"),
        "{report}"
    );
    assert!(
        report.contains(
            "src/other.zig:3:1: R1 other.odd is recursive (a cycle of 2 function(s): \
         other.odd, root.even)"
        ),
        "{report}"
    );
    assert!(report.contains("stack depth is unbounded"), "{report}");
}

/// A mutant that no test notices is reported, by its place and what it changed, until it is
/// accepted with a reason.
#[test]
fn mutate_reports_untested_boundaries() {
    if Command::new("zig").arg("version").output().is_err() {
        eprintln!("zig isn't installed; skipping");
        return;
    }
    let repo = Repo::new("mutate");
    repo.write(
        "src/root.zig",
        "const std = @import(\"std\");\n\n\
         pub fn clamp(x: u32) u32 {\n    if (x > 10) return 10;\n    return x;\n}\n\n\
         test \"clamp\" {\n    try std.testing.expect(clamp(20) == 10);\n    \
         try std.testing.expect(clamp(11) == 10);\n    try std.testing.expect(clamp(3) == 3);\n}\n",
    );
    let output = repo.guardian(&[
        "mutate",
        "--workers",
        "2",
        "--seed",
        "0x1234",
        "src/root.zig",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report = stdout(&output);
    let progress = stderr(&output);
    // The seed given is the one the tests ran with, and the summary says so.
    assert!(report.contains("score 83%"), "{report}");
    assert!(report.contains("seeds 0x1234"), "{report}");
    // `>`, the condition as `true`, the statement, 10 -> 11, and the body as `return 0;` and
    // `return 1;`.
    assert!(progress.contains("6 mutant(s) in one build"), "{progress}");
    // Only the survivor is built again by itself, to be sure of it.
    assert!(progress.contains("1 mutant(s) one by one"), "{progress}");
    assert!(
        report.contains("mutate src/root.zig: 5 of 6 caught"),
        "{report}"
    );
    assert!(
        report.contains("src/root.zig:4:11: S15 (R5, R10) `>` -> `>=` survived"),
        "{report}"
    );
    assert!(
        !repo.file(".guardian/mutate").exists(),
        "the copies are cleaned up"
    );
    accepted_mutants_are_left_out(&repo);
}

/// The second half of the test above.
fn accepted_mutants_are_left_out(repo: &Repo) {
    // Accepted with a reason, it isn't reported; an entry for a caught mutant is.
    repo.write(
        "accepted-mutants.txt",
        "# Ten is clamped to itself either way.\n\
         src/root.zig clamp: if (x > 10) return 10; => if (x >= 10) return 10;\n\
         src/root.zig clamp: if (x > 10) return 10; => (gone)\n",
    );
    let accepted = repo.guardian(&["mutate", "--workers", "2", "src/root.zig"]);
    let summary = stdout(&accepted);
    assert!(
        summary.contains("5 of 6 caught, score 100%; 1 accepted"),
        "{summary}"
    );
    assert!(!summary.contains("S15"), "{summary}");
    assert!(
        summary.contains(
            "now caught, so take it out of accepted-mutants.txt: src/root.zig clamp: \
         if (x > 10) return 10; => (gone)"
        ),
        "{summary}"
    );
}

/// A test that reads the source tree, as a self-lint does, sees guardian's mutants in the
/// combined build and fails there with no mutant chosen. Only it is set aside, and named: the
/// rest stay in one build, and what it alone could catch is run by itself.
#[test]
fn mutate_sets_aside_a_test_that_reads_the_source() {
    if Command::new("zig").arg("version").output().is_err() {
        eprintln!("zig isn't installed; skipping");
        return;
    }
    let repo = Repo::new("mutate-self-lint");
    repo.write(
        "src/root.zig",
        "const std = @import(\"std\");\n\n\
         pub fn clamp(x: u32) u32 {\n    if (x > 10) return 10;\n    return x;\n}\n\n\
         test \"clamp\" {\n    try std.testing.expect(clamp(20) == 10);\n    \
         try std.testing.expect(clamp(11) == 10);\n    \
         try std.testing.expect(clamp(3) == 3);\n}\n\n\
         pub fn plain(text: []const u8) bool {\n    \
         const needle = \"guardian_\" ++ \"mutant\";\n    \
         return std.mem.indexOf(u8, text, needle) == null;\n}\n\n\
         test \"the source is plain\" {\n    \
         try std.testing.expect(plain(@embedFile(\"root.zig\")));\n}\n",
    );
    let output = repo.guardian(&["mutate", "--workers", "2", "src/root.zig"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report = stdout(&output);
    let progress = stderr(&output);
    assert!(progress.contains("9 mutant(s) in one build"), "{progress}");
    assert!(
        progress.contains("without the tests that fail by themselves there"),
        "{progress}"
    );
    assert!(
        progress.contains("    root.test.the source is plain"),
        "{progress}"
    );
    assert!(!progress.contains("mutants run one by one"), "{progress}");
    // What nothing noticed runs by itself, where every test passes. `plain` is called only by
    // the test set aside, so the combined build proves nothing about its mutants: the test
    // catches two of them there.
    assert!(progress.contains("4 mutant(s) one by one"), "{progress}");
    assert!(
        !progress.contains("survived the combined build"),
        "{progress}"
    );
    assert!(
        report.contains("mutate src/root.zig: 7 of 9 caught"),
        "{report}"
    );
    assert!(report.contains("`>` -> `>=` survived"), "{report}");
    assert!(
        report.contains("`plain` -> `return true;` survived"),
        "{report}"
    );
}

/// A function no test calls gets one finding, not one per mutant, and its mutants count against
/// the score without being run again by themselves.
#[test]
fn mutate_reports_a_function_no_test_calls_once() {
    if Command::new("zig").arg("version").output().is_err() {
        eprintln!("zig isn't installed; skipping");
        return;
    }
    let repo = Repo::new("mutate-uncalled");
    repo.write(
        "src/root.zig",
        "const std = @import(\"std\");\n\n\
         pub fn double(x: u32) u32 {\n    return x * 2;\n}\n\n\
         pub fn halve(x: u32) u32 {\n    return x / 2;\n}\n\n\
         test \"double\" {\n    try std.testing.expect(double(3) == 6);\n}\n",
    );
    let output = repo.guardian(&["mutate", "--workers", "2", "src/root.zig"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report = stdout(&output);
    assert!(report.contains("in functions no test calls"), "{report}");
    assert_eq!(
        report.matches("no test calls `halve`").count(),
        1,
        "{report}"
    );
    assert!(!report.contains("`/` -> `*` survived"), "{report}");
}

/// A project with two test binaries: `upper` is built from `base` and tests it better. Each
/// `count` has a mutant that never ends.
fn layered(name: &str) -> Repo {
    let repo = Repo::new(name);
    repo.write(
        "build.zig",
        "const std = @import(\"std\");\n\n\
         pub fn build(b: *std.Build) void {\n    \
         const step = b.step(\"test\", \"Run the tests\");\n    \
         const base = b.createModule(.{\n        \
         .root_source_file = b.path(\"src/base.zig\"),\n        \
         .target = b.graph.host,\n    });\n    \
         const upper = b.createModule(.{\n        \
         .root_source_file = b.path(\"src/upper.zig\"),\n        \
         .target = b.graph.host,\n    });\n    \
         upper.addImport(\"base\", base);\n    \
         const base_tests = b.addTest(.{ .name = \"base\", .root_module = base });\n    \
         const upper_tests = b.addTest(.{ .name = \"upper\", .root_module = upper });\n    \
         step.dependOn(&b.addRunArtifact(base_tests).step);\n    \
         step.dependOn(&b.addRunArtifact(upper_tests).step);\n}\n",
    );
    let mut base = "const std = @import(\"std\");\n\n\
                    pub fn clamp(x: u32) u32 {\n    if (x > 10) return 11;\n    return x;\n}\n"
        .to_owned();
    for number in 1..=3 {
        let count = format!(
            "\npub fn count{number}(n: u32) u32 {{\n    var i: u32 = 0;\n    \
             while (i < n) {{\n        i += 1;\n    }}\n    return i;\n}}\n\n\
             test \"count{number}\" {{\n    \
             try std.testing.expectEqual(3, count{number}(3));\n}}\n"
        );
        base.push_str(&count);
    }
    base.push_str("\ntest \"clamp\" {\n    try std.testing.expectEqual(3, clamp(3));\n}\n");
    repo.write("src/base.zig", &base);
    repo.write(
        "src/upper.zig",
        "const std = @import(\"std\");\nconst base = @import(\"base\");\n\n\
         test \"clamp\" {\n    try std.testing.expectEqual(10, base.clamp(10));\n    \
         try std.testing.expectEqual(11, base.clamp(20));\n}\n",
    );
    repo
}

/// A mutant counts as a survivor only once every binary that calls it has passed, the first that
/// fails decides, and one that never ends is caught.
#[test]
fn mutants_run_in_every_binary_that_calls_them() {
    if Command::new("zig").arg("version").output().is_err() {
        eprintln!("zig isn't installed; skipping");
        return;
    }
    let repo = layered("layers");
    let output = repo.guardian(&["mutate", "--workers", "2", "src/base.zig"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let log = std::fs::read_to_string(repo.file(".guardian/steps/mutate.log")).expect("a log");
    let has = |line: &str| assert!(log.contains(line), "{line}\n{log}");
    has("src/base.zig:4:11: `>` -> `>=`: caught by upper");
    has("`if (x > 10) return 11;` taken out: caught by upper");
    has("src/base.zig:11:14: `1` -> `0`: caught (timed out) by base");
    has("`+=` -> `-=`: caught by base");
    // Counting from 1 gives the same result, so nothing can notice.
    has("src/base.zig:9:18: `0` -> `1`: SURVIVED");
    // No test clamps 11.
    has("src/base.zig:4:13: `10` -> `11`: SURVIVED");
    // Both binaries catch it: the quicker decides.
    has("body of `clamp` -> `return 0;`: caught by ");
    assert_eq!(log.matches("SURVIVED").count(), 4, "{log}");
}

/// The processes whose environment or command names this folder.
#[cfg(unix)]
fn processes_of(folder: &Path) -> Vec<String> {
    let output = Command::new("ps")
        .args(["axwwe", "-o", "pid=,command="])
        .output()
        .expect("ps runs");
    let folder = folder.to_string_lossy().into_owned();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains(&folder))
        .map(str::to_owned)
        .collect()
}

/// Starts mutation testing and, once there are some results, sends it this signal.
#[cfg(unix)]
fn stopped_by(repo: &Repo, path: &str, signal: &str) -> std::process::ExitStatus {
    const WAITS_MAX: usize = 6_000;
    const WAIT: std::time::Duration = std::time::Duration::from_millis(20);
    let mut child = guardian_command()
        .args(["mutate", "--workers", "1", path])
        .current_dir(&repo.path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("guardian runs");
    let results = repo.file(".guardian/steps/mutate.log");
    let has_results = (0..WAITS_MAX).any(|_| {
        std::thread::sleep(WAIT);
        std::fs::read_to_string(&results).is_ok_and(|log| log.contains("caught"))
    });
    assert!(has_results, "no result came");
    let sent = Command::new("kill")
        .args([format!("-{signal}"), child.id().to_string()])
        .status()
        .expect("kill runs");
    assert!(sent.success(), "guardian ended before it was stopped");
    child.wait().expect("guardian ends")
}

/// A run that is asked to stop leaves no process and no copy. One that is killed outright does,
/// and the next run stops what is left, keeps its results, and finds the same.
#[cfg(unix)]
#[test]
fn a_stopped_run_leaves_nothing_and_is_picked_up() {
    if Command::new("zig").arg("version").output().is_err() {
        eprintln!("zig isn't installed; skipping");
        return;
    }
    let repo = layered("stopped");
    let status = stopped_by(&repo, "src/base.zig", "TERM");
    assert_eq!(status.code(), Some(128 + 15));
    assert_eq!(processes_of(&repo.path), [""; 0]);
    assert!(!repo.file(".guardian/mutate").exists(), "copies are left");
    let kept = std::fs::read_to_string(repo.file(".guardian/mutants.txt")).expect("results");
    assert!(kept.lines().count() > 1, "{kept}");

    stopped_by(&repo, "src/base.zig", "KILL");
    let output = repo.guardian(&["mutate", "--workers", "2", "src/base.zig"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(processes_of(&repo.path), [""; 0]);
    assert!(!repo.file(".guardian/mutate").exists(), "copies are left");
    let log = std::fs::read_to_string(repo.file(".guardian/steps/mutate.log")).expect("a log");
    assert!(log.contains("(kept)"), "{log}");
    // Where two binaries catch a mutant, which one decides depends on their times.
    let outcome = |line: &str| {
        let line = line.replace(" (kept)", "");
        line.split_once(" by ")
            .map_or(line.clone(), |(outcome, _)| outcome.to_owned())
    };
    let results: std::collections::BTreeSet<String> = log.lines().map(outcome).collect();
    assert_eq!(results.len(), log.lines().count(), "each is tried once");
    assert_eq!(results.len(), 24, "{results:#?}");
    let ended = |how: &str| results.iter().filter(|line| line.ends_with(how)).count();
    assert_eq!(ended(": SURVIVED"), 4, "{results:#?}");
    assert_eq!(ended(": caught (timed out)"), 3, "{results:#?}");
    assert_eq!(ended(": caught"), 17, "{results:#?}");
}

/// A project from `guardian init zig` is lint clean and its tests pass.
#[test]
fn init_zig_passes_its_own_tests() {
    if Command::new("zig").arg("version").output().is_err() {
        eprintln!("zig isn't installed; skipping");
        return;
    }
    let repo = Repo::new("init-zig");
    let init = repo.guardian(&["init", "zig", ".", "--no-git"]);
    assert!(init.status.success(), "{}", stderr(&init));
    for file in [
        "AGENTS.md",
        "CLAUDE.md",
        "build.zig",
        "src/main.zig",
        ".gitignore",
        ".githooks/pre-commit",
    ] {
        assert!(repo.file(file).is_file(), "{file}");
    }
    let lint = repo.guardian(&["lint"]);
    assert!(lint.status.success(), "{}{}", stdout(&lint), stderr(&lint));
}

/// Zig's fuzzer ends with success when an input fails. guardian doesn't, and keeps the input.
#[test]
fn fuzz_fails_on_a_failing_input_and_keeps_it() {
    if Command::new("zig").arg("version").output().is_err() {
        eprintln!("zig isn't installed; skipping");
        return;
    }
    let repo = Repo::new("fuzz");
    repo.write(
        "build.zig",
        "const std = @import(\"std\");\n\
         pub fn build(b: *std.Build) void {\n    \
         const tests = b.addTest(.{ .root_module = b.createModule(.{\n        \
         .root_source_file = b.path(\"src/root.zig\"),\n        .target = b.graph.host,\n    }) \
         });\n    \
         b.step(\"test\", \"Test\").dependOn(&b.addRunArtifact(tests).step);\n}\n",
    );
    repo.write(
        "src/root.zig",
        "const std = @import(\"std\");\n\
         fn one(_: void, smith: *std.testing.Smith) anyerror!void {\n    \
         if (smith.value(u8) == 77) return error.Bad;\n}\n\
         test \"one\" {\n    try std.testing.fuzz({}, one, .{});\n}\n",
    );
    let output = repo.guardian(&["fuzz", "--runs", "20000"]);
    let report = stdout(&output);
    assert!(!output.status.success(), "{report}");
    assert!(report.contains("fuzz 20000 runs: fail"), "{report}");
    assert!(
        report.contains("1 failing input(s) in .guardian/fuzz"),
        "{report}"
    );
}

/// Whether a tool runs here; a test that needs one that doesn't is skipped, and says so.
fn has(tool: &str) -> bool {
    let found = Command::new(tool).arg("--version").output().is_ok();
    if !found {
        eprintln!("{tool} isn't installed; skipping");
    }
    found
}

/// A Cargo package that says it is checked in Rust, with the build and guardian's folder
/// ignored.
fn cargo_repo(name: &str, library: &str) -> Repo {
    let repo = Repo::new(name);
    repo.write("guardian.toml", "languages = [\"rust\"]\n");
    repo.write(".gitignore", "target/\n.guardian/\n");
    // The machine's own rustfmt settings would apply otherwise.
    repo.write("rustfmt.toml", "hard_tabs = false\n");
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    repo.write("src/lib.rs", library);
    repo
}

fn git_status(repo: &Repo) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(&repo.path)
        .args(["status", "--porcelain"])
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// `check` on a Cargo package runs its tests, doctests too, in `dev` and `release-safe`,
/// `cargo fmt --check` and Clippy, holds changed lines to the shared rules, and mutates the
/// function that changed.
#[test]
fn check_runs_a_rust_project() {
    if !has("cargo") {
        return;
    }
    let repo = cargo_repo(
        "rust",
        "pub fn double(x: u32) -> u32 {\n    x * 2\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn doubles() {\n        \
         assert_eq!(super::double(2), 4);\n    }\n}\n",
    );
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [profile.release-safe]\ninherits = \"release\"\noverflow-checks = true\n",
    );
    repo.commit();
    repo.write(
        "src/lib.rs",
        "// TODO: halve too\n/// ```\n/// assert_eq!(demo::double(2), 4);\n/// ```\n\
         pub fn double(x: u32) -> u32 {\n    x + x\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn doubles() {\n        \
         assert_eq!(super::double(2), 4);\n    }\n}\n",
    );
    let check = repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert_eq!(check.status.code(), Some(1), "{report}");
    for step in [
        "rust-test-dev: pass",
        "rust-test-release-safe: pass",
        "rust-fmt: pass",
        "rust-clippy: pass (0 rule violation(s); guardian's levels)",
        "src/lib.rs:1:4: R20 TODO comment",
        "callgraph: pass (0 rule violation(s))",
        "mutate: pass: 1 of the change's 1 mutant(s) caught; 0 survivor(s), with 0 mutant(s)",
        "mutate src/lib.rs: 1 of 1 caught",
        "fuzz: none (no fuzz tests)",
    ] {
        assert!(report.contains(step), "{step}\n{report}");
    }
}

/// A check fails when the tests catch too little of a change. Where the project allows that, its
/// survivors come back in every later check until a test catches them. An exception with no
/// reason waives nothing, and a new file-wide one is pointed out.
#[test]
fn check_holds_on_to_survivors() {
    if !has("cargo") {
        return;
    }
    let library = |header: &str, more: &str| {
        format!(
            "{header}pub fn fits(a: u32, b: u32) -> bool {{\n    a + 2 < b && b > 3{more}\n}}\n\n\
             #[cfg(test)]\nmod tests {{\n    #[test]\n    fn fits() {{\n        \
             assert!(!super::fits(9, 1));\n    }}\n}}\n"
        )
    };
    let repo = cargo_repo("rust-survivors", &library("", ""));
    repo.commit();
    let changed = library("//! R20 exception: ok\n// TODO: more\n", " && a < 9");
    repo.write("src/lib.rs", &changed);
    let failed = repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert_eq!(failed.status.code(), Some(1), "{report}");
    for said in [
        "mutate: fail: ",
        "50% must be",
        "R20 TODO comment; its exception needs a reason of four words or more",
        "new file-wide exception: src/lib.rs:1",
    ] {
        assert!(report.contains(said), "{said}\n{report}");
    }

    repo.write(
        "guardian.toml",
        "languages = [\"rust\"]\n\n[mutate]\nscore_min = 0\n",
    );
    let header = "//! A doc.\n";
    repo.write("src/lib.rs", &library(header, " && a < 9"));
    let passed = repo.guardian(&["check"]);
    let second = check_report(&repo);
    assert!(passed.status.success(), "{second}");
    // The check that failed didn't put them on the list, where they wouldn't count.
    assert!(second.contains("1 of the change's 8 mutant(s)"), "{second}");
    // Once the change is behind the base, the list brings them back.
    for _ in 0..2 {
        repo.commit();
        assert!(repo.guardian(&["check"]).status.success());
    }
    let last = check_report(&repo);
    let expected = "0 of the change's 0 mutant(s) caught; 7 survivor(s), with 7 mutant(s) tried";
    assert!(last.contains(expected), "{last}");
}

/// Three functions to mutate. The tests try `at_limit` at 1 and 100 but not at its limit, 10.
/// `a.to_owned() - "!"` doesn't compile, and `countdown` never ends if it counts by 0 or past 0.
const MUTATED: &str = r#"#[cfg(test)]
mod helper;

pub fn at_limit(x: u32) -> bool {
    x < next_door::LIMIT
}

pub fn joined(a: &str) -> String {
    a.to_owned() + "!"
}

pub fn countdown(from: u64) -> u64 {
    let mut left = from;
    while left > 0 {
        left = left.wrapping_sub(1);
    }
    left
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn works() {
        assert!(helper::yes() && at_limit(1) && !at_limit(100));
        assert_eq!(joined("a"), "a!");
        assert_eq!(countdown(3), 0);
        assert!(std::env::var_os("CARGO_TARGET_DIR").is_none());
    }
}
"#;

/// A package in `app/` that depends on the one beside it, with `MUTATED` in its library.
fn mutated_repo(name: &str) -> Repo {
    let repo = Repo::new(name);
    repo.write("guardian.toml", "languages = [\"rust\"]\n");
    repo.write(".gitignore", "target/\n.guardian/\n");
    let package = "[package]\nedition = \"2024\"\nname = ";
    repo.write("near/Cargo.toml", &format!("{package}\"next_door\"\n"));
    repo.write("near/src/lib.rs", "pub const LIMIT: u32 = 10;\n");
    repo.write(
        "app/Cargo.toml",
        &format!(
            "{package}\"app\"\n\n[workspace]\n\n\
             [dependencies]\nnext_door = {{ path = \"../near\" }}\n"
        ),
    );
    repo.write("app/src/lib.rs", MUTATED);
    repo.write(
        "app/src/helper.rs",
        "pub fn yes() -> bool {\n    1 > 0\n}\n",
    );
    repo.commit();
    repo
}

/// Runs `guardian mutate` in `app/`, and returns its report and what it said meanwhile.
fn mutate_app(repo: &Repo, argument: &str) -> (String, String) {
    let mut command = guardian_command();
    command.args(["mutate", argument]);
    // The machine's own setting would reach the tests.
    command.env_remove("CARGO_TARGET_DIR");
    let ran = command.current_dir(repo.file("app")).output();
    let ran = ran.expect("guardian runs");
    assert!(ran.status.success(), "{}", stderr(&ran));
    (stdout(&ran), stderr(&ran))
}

/// Mutants of a Rust file each end as they should: caught, missed, not compiling, or hung. The
/// package beside it is found from the copies, a test that runs cargo isn't told where to
/// build, and nothing of the project's changes. The next run keeps every result.
#[test]
fn mutate_tests_rust_functions() {
    if !has("cargo") {
        return;
    }
    let repo = mutated_repo("rust-mutate");
    let (report, said) = mutate_app(&repo, "src/lib.rs");
    for expected in [
        "app/src/lib.rs:5:7: S15 (R5, R10) `<` -> `<=` survived: no test uses the exact boundary",
        "2 timed out",
        "1 did not compile",
    ] {
        assert!(report.contains(expected), "{expected}\n{report}\n{said}");
    }
    assert_eq!(report.matches(" survived").count(), 1, "{report}");
    // Cargo would write both in the project, and the copies go when the run ends.
    for made in ["app/Cargo.lock", "app/target", "app/.guardian/mutate"] {
        assert!(!repo.file(made).exists(), "{made}");
    }
    assert_eq!(git_status(&repo), "");
    assert_eq!(mutate_app(&repo, "src/lib.rs").0, report);
    let log = std::fs::read_to_string(repo.file("app/.guardian/steps/mutate.log"));
    let log = log.expect("each result is logged");
    assert!(log.lines().all(|line| line.ends_with("(kept)")), "{log}");
}

/// A run that is stopped says which mutants it didn't try: each has a result or is listed.
#[cfg(unix)]
#[test]
fn a_stopped_rust_run_lists_what_it_did_not_try() {
    if !has("cargo") {
        return;
    }
    let repo = cargo_repo(
        "rust-stopped",
        "pub fn is_large(x: u32) -> bool {\n    x > 10\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn slow() {\n        \
         std::thread::sleep(std::time::Duration::from_secs(1));\n        \
         assert!(super::is_large(11) && !super::is_large(10));\n    }\n}\n",
    );
    repo.commit();
    let status = stopped_by(&repo, "src/lib.rs", "TERM");
    assert_eq!(status.code(), Some(128 + 15));
    let log = std::fs::read_to_string(repo.file(".guardian/steps/mutate.log")).expect("a log");
    let progress = std::fs::read_to_string(repo.file(".guardian/progress.txt"));
    let progress = progress.expect("it says how far it got");
    assert!(progress.starts_with("status: INCOMPLETE\n"), "{progress}");
    let untried = progress
        .lines()
        .filter(|line| line.starts_with("not tried: src/lib.rs:"));
    let untried = untried.count();
    assert!(untried > 0, "{progress}");
    assert_eq!(untried + log.lines().count(), 3, "{progress}\n{log}");
}

/// The compiler names a module that `#[path]` finds in another folder with a `..`. Its mutant
/// that doesn't compile is still found by that name, so only that one leaves the shared build.
#[test]
fn a_module_in_another_folder_keeps_the_shared_build() {
    if !has("cargo") {
        return;
    }
    let repo = cargo_repo("rust-path", "pub mod a;\n");
    repo.write("src/a/mod.rs", "#[path = \"../b/mod.rs\"]\npub mod b;\n");
    repo.write(
        "src/b/mod.rs",
        "pub fn joined(a: &str) -> String {\n    a.to_owned() + \"!\"\n}\n\n\
         pub fn is_large(x: u32) -> bool {\n    x > 10\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn works() {\n        \
         assert_eq!(super::joined(\"a\"), \"a!\");\n        \
         assert!(super::is_large(11) && !super::is_large(10));\n    }\n}\n",
    );
    repo.commit();
    let output = repo.guardian(&["mutate", "src/b/mod.rs"]);
    let said = stderr(&output);
    assert!(output.status.success(), "{said}");
    assert!(said.contains("4 mutant(s) in one build"), "{said}");
    assert!(said.contains(" 1 mutant(s) one by one"), "{said}");
    let report = stdout(&output);
    assert!(
        report.contains("mutate src/b/mod.rs: 3 of 3 caught"),
        "{report}"
    );
}

/// An error that no mutant can be blamed for is shown, and costs the shared build only the file
/// it is in, or the package when that file has no mutant.
#[test]
fn an_error_no_mutant_is_to_blame_for_leaves_out_little() {
    if !has("cargo") {
        return;
    }
    let repo = Repo::new("rust-blameless");
    repo.write("guardian.toml", "languages = [\"rust\"]\n");
    repo.write(".gitignore", "target/\n.guardian/\n");
    repo.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\", \"strict\"]\nresolver = \"3\"\n",
    );
    let tested = |name: &str, body: &str| {
        format!(
            "\npub fn {name}(x: u32) -> bool {{\n    {body}\n}}\n\n\
             #[cfg(test)]\nmod tests {{\n    #[test]\n    fn edges() {{\n        \
             assert!(super::{name}(10) && !super::{name}(9));\n    }}\n}}\n"
        )
    };
    for name in ["app", "strict"] {
        let manifest = format!("[package]\nname = \"{name}\"\nedition = \"2024\"\n");
        repo.write(&format!("{name}/Cargo.toml"), &manifest);
    }
    repo.write(
        "app/src/lib.rs",
        &format!("pub mod table;\n{}", tested("is_large", "x >= 10")),
    );
    // A reference to a constant can be returned, and one to what a switch gives can't.
    let header = "pub fn header() -> &'static [u8] {\n    &[0, 7]\n}\n";
    repo.write(
        "app/src/table.rs",
        &format!("{header}{}", tested("is_row", "x > 9")),
    );
    repo.write("strict/src/lib.rs", &tested("is_wide", "x >= 10"));
    // The switch's own code breaks this program's rule, in a file with no mutant.
    repo.write(
        "strict/src/main.rs",
        "#![deny(let_underscore_drop)]\n\nfn main() {}\n",
    );
    repo.commit();
    let output = repo.guardian(&["mutate", "--workers", "2", "."]);
    let said = stderr(&output);
    assert!(output.status.success(), "{said}");
    for expected in [
        "10 mutant(s) in one build",
        "4 mutant(s) in app/src/table.rs will be built one by one. The first error:\nerror[E0515]",
        "3 mutant(s) in strict will be built one by one. The first error:\nerror: ",
        "elapsed; copying the build for each worker\n",
        " 7 mutant(s) one by one, 2 worker(s)",
    ] {
        assert!(said.contains(expected), "{expected}\n{said}");
    }
    let report = stdout(&output);
    for expected in [
        "mutate app/src/lib.rs: 3 of 3 caught",
        "mutate app/src/table.rs: 3 of 4 caught",
        "mutate strict/src/lib.rs: 3 of 3 caught",
    ] {
        assert!(report.contains(expected), "{expected}\n{report}");
    }
}

/// Of what changed, a module that only tests compile isn't mutated: that would test the tests.
#[test]
fn mutate_leaves_out_rust_test_support() {
    if !has("cargo") {
        return;
    }
    let repo = mutated_repo("rust-support");
    let helper = "pub fn yes() -> bool {\n    2 > 0\n}\n";
    repo.write("app/src/helper.rs", helper);
    let (report, said) = mutate_app(&repo, "--changed");
    assert!(said.contains("only tests use src/helper.rs"), "{said}");
    assert!(
        report.contains("app/src/helper.rs: 0 of 0 caught"),
        "{report}"
    );
}

/// A seeded fuzz test runs with the count it is given, and one that fails is reported. With no
/// nightly toolchain or cargo-fuzz, its targets are skipped with the reason. The project's own
/// build and its `fuzz/` are left alone.
#[test]
fn fuzz_runs_rust_tests() {
    if !has("cargo") {
        return;
    }
    let library = |most: u64| {
        format!(
            "#[cfg(test)]\nmod tests {{\n    #[test]\n    fn fuzz_count() {{\n        \
             let runs = std::env::var(\"FUZZ_RUNS\").expect(\"it is set\");\n        \
             assert!(runs.parse::<u64>().expect(\"a count\") < {most});\n    }}\n}}\n"
        )
    };
    let repo = cargo_repo("rust-fuzz", &library(100));
    // It has no lock file, so cargo-fuzz would write one: that is said, and it isn't run.
    repo.write(
        "fuzz/Cargo.toml",
        "[package]\nname = \"demo-fuzz\"\n\n[package.metadata]\ncargo-fuzz = true\n\n\
         [workspace]\n\n[[bin]]\nname = \"decode\"\npath = \"fuzz_targets/decode.rs\"\n",
    );
    repo.write("fuzz/fuzz_targets/decode.rs", "fn main() {}\n");
    repo.commit();
    let passing = repo.guardian(&["fuzz", "--runs", "7"]);
    let report = stdout(&passing);
    assert!(passing.status.success(), "{report}{}", stderr(&passing));
    assert!(report.contains("fuzz tests, 7 runs: pass"), "{report}");
    assert!(report.contains("fuzz: skipped: decode: "), "{report}");
    repo.write("src/lib.rs", &library(5));
    let failing = repo.guardian(&["fuzz", "--runs", "7"]);
    let failures = stdout(&failing);
    assert_eq!(failing.status.code(), Some(1), "{failures}");
    for expected in [
        "fuzz tests, 7 runs: fail",
        "test tests::fuzz_count ... FAILED",
    ] {
        assert!(failures.contains(expected), "{expected}\n{failures}");
    }
    for made in ["target", "Cargo.lock", "fuzz/Cargo.lock", "fuzz/target"] {
        assert!(!repo.file(made).exists(), "{made}");
    }
}

/// With a `Cargo.lock`, the tests run in the project's own target and Clippy in guardian's,
/// even when the project keeps its build in a folder of its own: afterwards the project's
/// `cargo test` has nothing to compile.
#[test]
fn rust_steps_leave_the_project_build_alone() {
    if !has("cargo") {
        return;
    }
    let repo = cargo_repo(
        "rust-build",
        "pub fn double(x: u32) -> u32 {\n    x * 2\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn doubles() {\n        \
         assert_eq!(super::double(2), 4);\n    }\n}\n",
    );
    repo.write(".cargo/config.toml", "[build]\ntarget-dir = \"out\"\n");
    repo.write(".gitignore", "out/\n.guardian/\n");
    let cargo = |arguments: &[&str]| {
        Command::new("cargo")
            .args(arguments)
            .current_dir(&repo.path)
            .output()
            .expect("cargo runs")
    };
    assert!(cargo(&["generate-lockfile", "--offline"]).status.success());
    repo.commit();
    let warm = cargo(&["test", "--all-targets"]);
    assert!(warm.status.success(), "{}", stderr(&warm));
    let check = repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert!(check.status.success(), "{report}");
    assert!(repo.file(".guardian/rust/target").is_dir(), "{report}");
    assert!(!repo.file(".guardian/rust/copy").exists(), "{report}");
    let after = cargo(&["test", "--all-targets"]);
    assert!(after.status.success(), "{}", stderr(&after));
    assert!(
        !stderr(&after).contains("Compiling demo"),
        "the project's build was changed:\n{}",
        stderr(&after)
    );
    assert_eq!(git_status(&repo), "");
}

/// With no `Cargo.lock`, everything runs in a copy, so the project is left without one and
/// `git status` is clean.
#[test]
fn rust_check_leaves_no_lock_file() {
    if !has("cargo") {
        return;
    }
    let repo = cargo_repo("rust-unlocked", "pub fn one() -> u32 {\n    1\n}\n");
    repo.write("tests/one.rs", ONE_TEST);
    repo.commit();
    let check = repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert!(check.status.success(), "{report}");
    assert!(report.contains("rust-test-dev: pass"), "{report}");
    assert!(!repo.file("Cargo.lock").exists());
    assert!(!repo.file("target").exists());
    assert_eq!(git_status(&repo), "");
}

/// Recursion that leaves a file and comes back is found in a Rust build, and so is a large
/// stack array in a function that nothing calls, each on its own line. An edit is seen, and the
/// project's own build is untouched, with and without a `Cargo.lock`.
#[test]
fn callgraph_reads_rust_builds() {
    if !has("cargo") {
        return;
    }
    let library = "mod other;\n\npub fn even(n: u32) -> bool {\n    \
                   if n == 0 { true } else { other::odd(n - 1) }\n}\n\n\
                   pub fn large() -> u8 {\n    let bytes = [7u8; 8192];\n    \
                   std::hint::black_box(&bytes)[3]\n}\n";
    let odd = "pub fn odd(n: u32) -> bool {\n    \
               if n == 0 { false } else { crate::even(n - 1) }\n}\n";
    let repo = cargo_repo("rust-callgraph", library);
    repo.write("src/other.rs", odd);
    repo.commit();
    for is_locked in [false, true] {
        if is_locked {
            let mut lock = Command::new("cargo");
            lock.args(["generate-lockfile", "--offline"]);
            let locked = lock.current_dir(&repo.path).output();
            assert!(locked.is_ok_and(|output| output.status.success()));
            repo.commit();
        }
        // The second run has nothing to build, and reads what the first one kept.
        for _ in 0..2 {
            let found = repo.guardian(&["callgraph"]);
            let text = String::from_utf8_lossy(&found.stdout).into_owned();
            assert_eq!(found.status.code(), Some(1), "{text}");
            let line = text
                .lines()
                .find(|line| line.starts_with("src/lib.rs:3:1: R1 "));
            assert!(
                line.is_some_and(|line| line.contains("::other::odd")),
                "{text}"
            );
            assert!(text.contains("src/other.rs:1:1: R1 "), "{text}");
            assert!(text.contains("src/lib.rs:7:1: R3 "), "{text}");
            assert!(text.contains("a 8192-byte array"), "{text}");
        }
        assert!(!repo.file("target").exists());
        assert_eq!(git_status(&repo), "");
    }
    repo.write(
        "src/other.rs",
        "pub fn odd(n: u32) -> bool {\n    n % 2 == 1\n}\n",
    );
    let fixed = repo.guardian(&["callgraph"]);
    let text = String::from_utf8_lossy(&fixed.stdout).into_owned();
    assert!(!text.contains("R1"), "{text}");
    assert!(text.contains("src/lib.rs:7:1: R3 "), "{text}");
}

/// A workspace is one build: packages whose tests have the same name are told apart, one that
/// doesn't compile hides no other, and the build can go to another disk.
#[test]
fn callgraph_builds_a_workspace_at_once() {
    if !has("cargo") {
        return;
    }
    let repo = Repo::new("rust-callgraph-workspace");
    repo.write("guardian.toml", "languages = [\"rust\"]\n");
    repo.write(".gitignore", "target/\n.guardian/\nbuilds/\n");
    repo.write(
        "Cargo.toml",
        "[workspace]\nresolver = \"3\"\nmembers = [\"one\", \"two\", \"bad\"]\n",
    );
    for name in ["one", "two", "bad"] {
        let manifest =
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n");
        repo.write(&format!("{name}/Cargo.toml"), &manifest);
        repo.write(&format!("{name}/src/lib.rs"), "pub const LIMIT: u32 = 7;\n");
    }
    let turns = "fn turn(n: u32) -> u32 {\n    if n == 0 { 0 } else { turn(n - 1) }\n}\n\n\
                 #[test]\nfn turns() {\n    assert_eq!(turn(3), 0);\n}\n";
    repo.write("one/tests/it.rs", turns);
    repo.write("two/tests/it.rs", &format!("\n\n{turns}"));
    repo.write(
        "bad/src/lib.rs",
        "pub fn broken() -> u32 {\n    \"text\"\n}\n",
    );
    repo.commit();
    let builds = repo.file("builds");
    let mut command = guardian_command();
    command.arg("callgraph").current_dir(&repo.path);
    let output = command.env("GUARDIAN_BUILD_DIR", &builds).output();
    let output = output.expect("guardian runs");
    let text = stdout(&output);
    assert!(text.contains("one/tests/it.rs:1:1: R1 "), "{text}");
    assert!(text.contains("two/tests/it.rs:3:1: R1 "), "{text}");
    assert!(text.contains("callgraph doesn't cover bad (lib)"), "{text}");
    assert!(text.contains("mismatched types"), "{text}");
    assert!(builds.is_dir(), "it builds where it was told to");
    assert!(!repo.file(".guardian/rust/ir-target").exists());
}

/// A Cargo project that says nothing to guardian is checked as Rust in every step.
#[test]
fn a_cargo_project_needs_no_settings() {
    if !has("cargo") {
        return;
    }
    let repo = cargo_repo(
        "rust-unsaid",
        "pub fn double(x: u32) -> u32 {\n    x * 2\n}\n",
    );
    std::fs::remove_file(repo.file("guardian.toml")).expect("it was just written");
    repo.write("tests/one.rs", ONE_TEST);
    repo.commit();
    repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert!(report.contains("rust-test-dev: pass"), "{report}");
    assert!(report.contains("rust-clippy: "), "{report}");
    assert!(!report.contains("build.zig"), "{report}");

    repo.write("AGENTS.md", "# The project's own rules\n");
    let init = repo.guardian(&["init", "rust", ".", "--no-check", "--no-git"]);
    assert!(init.status.success(), "{}", stderr(&init));
    let config = std::fs::read_to_string(repo.file("guardian.toml")).expect("init writes it");
    assert!(config.contains("languages = [\"rust\"]"), "{config}");
}

/// With a nextest configuration, each test has a process of its own, and the doctests still
/// run. A test that fails is run again by itself.
#[test]
fn check_uses_nextest_where_it_is_set_up() {
    let nextest = Command::new("cargo")
        .args(["nextest", "--version"])
        .output();
    if !nextest.is_ok_and(|output| output.status.success()) {
        eprintln!("cargo-nextest isn't installed; skipping");
        return;
    }
    let count = |name: &str| {
        format!(
            "    #[test]\n    fn {name}() {{\n        \
             assert_eq!(super::COUNT.fetch_add(1, super::Ordering::SeqCst), 0);\n    }}\n"
        )
    };
    let library = format!(
        "use std::sync::atomic::{{AtomicU32, Ordering}};\n\n\
         static COUNT: AtomicU32 = AtomicU32::new(0);\n\n\
         /// ```\n/// assert_eq!(demo::next(), 0);\n/// ```\n\
         pub fn next() -> u32 {{\n    COUNT.fetch_add(1, Ordering::SeqCst)\n}}\n\n\
         #[cfg(test)]\nmod tests {{\n{}\n{}}}\n",
        count("first"),
        count("second")
    );
    let repo = cargo_repo("rust-nextest", &library);
    repo.write(".config/nextest.toml", "[profile.default]\nretries = 0\n");
    repo.commit();
    repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert!(report.contains("rust-test-dev: pass"), "{report}");
    assert!(report.contains("rust-doctest: pass"), "{report}");

    let failing = library.replace(
        "fetch_add(1, super::Ordering::SeqCst), 0)",
        "load(super::Ordering::SeqCst), 1)",
    );
    repo.write("src/lib.rs", &failing);
    repo.guardian(&["check"]);
    let failed = check_report(&repo);
    assert!(failed.contains("rust-test-dev: fail"), "{failed}");
    assert!(failed.contains("demo tests::first"), "{failed}");
    assert!(failed.contains("failed tests (2):"), "{failed}");
    let log = std::fs::read_to_string(repo.file(".guardian/steps/rust-test-dev.log"));
    assert!(log.is_ok_and(|log| log.contains("2 tests run: 0 passed, 2 failed")));
}

/// A quick check runs the tests and the lints alone, and isn't taken for a pass. A test that
/// fails beside the other steps and passes by itself leaves its first output, with its error.
#[test]
fn a_quick_check_keeps_the_first_failure() {
    if !has("cargo") {
        return;
    }
    let repo = cargo_repo(
        "rust-quick",
        "pub fn one() -> u32 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    \
         fn second_time_lucky() {\n        \
         let mark = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/mark\");\n        \
         let is_second = std::path::Path::new(mark).exists();\n        \
         std::fs::write(mark, \"\").expect(\"written\");\n        \
         assert!(is_second, \"it is the first {}\", super::one());\n    }\n}\n",
    );
    repo.commit();
    let ran = repo.guardian(&["check", "--quick"]);
    let report = check_report(&repo);
    assert!(ran.status.success(), "{report}\n{}", stderr(&ran));
    assert!(report.contains("result: quick pass\n"), "{report}");
    assert!(report.contains("mutate: skipped: --quick\n"), "{report}");
    assert!(!report.contains("last pass: "), "{report}");
    assert!(
        report.contains("the first run failed, beside other steps"),
        "{report}"
    );
    let first = std::fs::read_to_string(repo.file(".guardian/steps/rust-test-dev.first.log"));
    assert!(first.is_ok_and(|first| first.contains("it is the first 1")));
    let said = stderr(&ran);
    assert!(said.contains("second_time_lucky printed:"), "{said}");
}

/// Tests that a project's nextest settings keep apart are kept apart while mutants run too: the
/// ones here fail when two of them run at once.
#[test]
fn mutate_keeps_nextests_groups() {
    let nextest = Command::new("cargo")
        .args(["nextest", "--version"])
        .output();
    if !nextest.is_ok_and(|output| output.status.success()) {
        eprintln!("cargo-nextest isn't installed; skipping");
        return;
    }
    let repo = cargo_repo(
        "rust-groups",
        "pub fn is_large(x: u32) -> bool {\n    x > 10\n}\n",
    );
    let test = |name: &str, body: &str| {
        format!(
            "#[test]\nfn window_{name}() {{\n    let _screen = Screen::take();\n    {body}\n}}\n"
        )
    };
    let screen = "struct Screen;\n\
        const HELD: &str = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/held\");\n\
        impl Screen {\n    fn take() -> Screen {\n        \
        std::fs::File::create_new(HELD).expect(\"nobody else has the screen\");\n        \
        std::thread::sleep(std::time::Duration::from_millis(150));\n        Screen\n    }\n}\n\
        impl Drop for Screen {\n    fn drop(&mut self) {\n        \
        std::fs::remove_file(HELD).expect(\"it was held\");\n    }\n}\n";
    let tests = [
        screen.to_owned(),
        test("a", "assert!(demo::is_large(11));"),
        test("b", "assert!(!demo::is_large(10));"),
        test("c", "assert!(!demo::is_large(9));"),
        test("d", "assert!(demo::is_large(12));"),
    ];
    repo.write("tests/it.rs", &tests.concat());
    repo.write(
        ".config/nextest.toml",
        "[test-groups.screen]\nmax-threads = 1\n\n[[profile.default.overrides]]\n\
         filter = 'binary_id(=demo::it) & test(/^window_/)'\ntest-group = 'screen'\n",
    );
    repo.commit();
    let mut command = guardian_command();
    command.args(["mutate", "--workers", "4", "src/lib.rs"]);
    command
        .env_remove("CARGO_TARGET_DIR")
        .current_dir(&repo.path);
    let ran = command.output().expect("guardian runs");
    let (report, said) = (stdout(&ran), stderr(&ran));
    assert!(ran.status.success(), "{said}");
    assert!(said.contains("in one build"), "{said}");
    assert!(!said.contains("set aside"), "{said}");
    assert!(!said.contains("their limit isn't kept"), "{said}");
    assert!(report.contains("score 100%"), "{report}\n{said}");
}

/// A thread that says how much stack it takes: its bound, down to the project's deepest
/// function, is that much or up to a tenth more.
#[test]
fn callgraph_bounds_a_rust_thread() {
    if !has("cargo") {
        return;
    }
    let repo = cargo_repo("rust-stack", "");
    let main = "use std::hint::black_box;\n\n\
        #[inline(never)]\nfn deep(top: usize) -> usize {\n    let bytes = [7u8; 65536];\n    \
        top - black_box(&bytes).as_ptr().addr()\n}\n\n\
        fn main() {\n    let used = std::thread::spawn(|| {\n        let top = 0u8;\n        \
        deep((&raw const top).addr())\n    });\n    \
        println!(\"{}\", used.join().unwrap_or_default());\n}\n";
    repo.write("src/main.rs", main);
    repo.commit();
    let mut run = Command::new("cargo");
    run.args(["run", "--quiet", "--offline", "--target-dir"]);
    run.arg(repo.path.join(".guardian/run"));
    let run = run.current_dir(&repo.path).output().expect("cargo runs");
    let used = String::from_utf8_lossy(&run.stdout).trim().to_owned();
    let used: u64 = used.parse().expect("it prints a number");
    assert!(used > 65536);
    // The second run reads what the first built.
    for _ in 0..2 {
        let found = repo.guardian(&["callgraph"]);
        let text = String::from_utf8_lossy(&found.stdout).into_owned();
        assert!(text.contains("stack for main "), "{text}");
        let thread = text
            .lines()
            .find(|line| line.starts_with("stack for thread "));
        let thread = thread.expect("the thread is an entry point");
        let own = thread
            .split(", ")
            .nth(1)
            .and_then(|own| own.split(' ').next());
        let own: u64 = own.expect("it says how much").parse().expect("a number");
        assert!(own >= used, "{used} used: {thread}");
        assert!(own < used + used / 10, "{used} used: {thread}");
    }
}

/// In a workspace where one package's tests already fail, `check` still runs every package's
/// tests and names the failing test.
#[test]
fn check_keeps_going_past_a_failing_package() {
    if !has("cargo") {
        return;
    }
    let repo = Repo::new("rust-workspace");
    repo.write("guardian.toml", "[check.rust]\nnextest = false\n");
    repo.write(".gitignore", "target/\n.guardian/\n");
    // The machine's own rustfmt settings would apply otherwise.
    repo.write("rustfmt.toml", "hard_tabs = false\n");
    repo.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"good\", \"bad\"]\nresolver = \"3\"\n",
    );
    for name in ["good", "bad"] {
        repo.write(
            &format!("{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        );
    }
    repo.write(
        "good/src/lib.rs",
        "pub fn big(x: u32) -> bool {\n    x > 10\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn edges() {\n        \
         assert!(super::big(11));\n        assert!(!super::big(10));\n    }\n}\n",
    );
    repo.write(
        "bad/src/lib.rs",
        "pub fn small(x: u32) -> bool {\n    x < 10\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn wrong() {\n        \
         assert!(super::small(10));\n    }\n}\n",
    );
    repo.commit();
    let check = repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert_eq!(check.status.code(), Some(1), "{report}");
    assert!(report.contains("rust-test-dev: fail"), "{report}");
    assert!(report.contains("failed tests (1):"), "{report}");
    assert!(report.contains("test tests::wrong ... FAILED"), "{report}");
    assert!(report.contains("full output: "), "{report}");
    assert!(repo.file(".guardian/steps/rust-test-dev.log").is_file());
}

/// Compares with git's empty tree, so that every line counts as changed.
const EVERY_LINE: &str = "--base=4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Clippy's findings fail `check` with the rule each lint maps to: `unwrap` is R7.
#[test]
fn check_fails_on_clippy_rule_findings() {
    if !has("cargo") {
        return;
    }
    let repo = cargo_repo(
        "clippy",
        "pub fn parse(text: &str) -> u32 {\n    text.parse().unwrap()\n}\n",
    );
    repo.commit();
    let check = repo.guardian(&["check", EVERY_LINE]);
    let report = check_report(&repo);
    assert_eq!(check.status.code(), Some(1), "{report}");
    assert!(
        report.contains("rust-clippy: fail (1 rule violation(s); guardian's levels)"),
        "{report}"
    );
    assert!(
        report.contains("src/lib.rs:2:5: R7 used `unwrap()`"),
        "{report}"
    );
}

/// A default for a `Result` drops its error, which is R7. One for an `Option` drops nothing, and
/// neither does one that is given the error.
#[test]
fn check_fails_on_a_default_that_drops_an_error() {
    if !has("cargo") {
        return;
    }
    let repo = cargo_repo(
        "defaults",
        "pub fn parse(text: &str) -> u32 {\n    text.parse().unwrap_or(1)\n}\n\n\
         pub fn parse_or_none(text: &str) -> u32 {\n    text.parse().unwrap_or_default()\n}\n\n\
         pub fn first(numbers: &[u32]) -> u32 {\n    \
         numbers.first().copied().unwrap_or(1) + numbers.last().copied().unwrap_or_default()\n}\n\n\
         pub fn length(text: &str) -> usize {\n    \
         let number: Result<usize, std::num::ParseIntError> = text.parse();\n    \
         number.unwrap_or_else(|error| error.to_string().len())\n}\n",
    );
    repo.commit();
    let check = repo.guardian(&["check", EVERY_LINE]);
    let report = check_report(&repo);
    assert_eq!(check.status.code(), Some(1), "{report}");
    assert!(
        report.contains("rust-clippy: fail (2 rule violation(s); guardian's levels)"),
        "{report}"
    );
    for place in ["src/lib.rs:2:18: R7", "src/lib.rs:6:18: R7"] {
        assert!(report.contains(place), "{place}\n{report}");
    }
}

/// A project can take guardian up as it goes. What Clippy and rustfmt say of old code fails
/// nothing until it changes, and with no `rustfmt.toml`, rustfmt's defaults count, not the
/// settings of whoever runs it.
#[test]
fn old_rust_code_is_held_to_nothing_until_it_changes() {
    if !has("cargo") {
        return;
    }
    let old = "pub mod untidy;\n\npub fn parse(text: &str) -> u32 {\n    \
               text.parse().unwrap()\n}\n";
    let repo = cargo_repo("gradual", old);
    std::fs::remove_file(repo.file("rustfmt.toml")).expect("it was written");
    repo.write("src/untidy.rs", "pub fn one( ) -> u32 { 1 }\n");
    repo.write("tests/one.rs", ONE_TEST);
    repo.commit();
    repo.write(
        "src/lib.rs",
        &format!("{old}\npub fn two() -> u32 {{\n    2\n}}\n"),
    );
    let check = repo.guardian(&["check", "--base=HEAD"]);
    let report = check_report(&repo);
    assert!(check.status.success(), "{report}");
    let clippy = "rust-clippy: pass (0 rule violation(s); guardian's levels; 1 more on lines";
    for step in [clippy, "rust-fmt: pass"] {
        assert!(report.contains(step), "{step}\n{report}");
    }
    assert!(repo.guardian(&["format"]).status.success(), "as in `check`");

    repo.write("src/untidy.rs", "pub fn one( ) -> u32 { 3 }\n");
    let format = repo.guardian(&["format"]);
    let said = stderr(&format);
    assert_eq!(format.status.code(), Some(1), "{said}");
    for part in [
        "1 changed file(s) to format: src/untidy.rs\n",
        "rustfmt's defaults count, not your own settings",
    ] {
        assert!(said.contains(part), "{part}\n{said}");
    }
}

/// A package with its own `[lints]` keeps its levels; the others get guardian's. So the same
/// `unwrap` fails only where guardian's levels apply.
#[test]
fn own_lints_win_in_a_workspace() {
    if !has("cargo") {
        return;
    }
    let repo = Repo::new("rust-own-lints");
    repo.write("guardian.toml", "languages = [\"rust\"]\n");
    repo.write(".gitignore", "target/\n.guardian/\n");
    // The machine's own rustfmt settings would apply otherwise.
    repo.write("rustfmt.toml", "hard_tabs = false\n");
    repo.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"own\", \"plain\"]\nresolver = \"3\"\n",
    );
    let unwrap = "pub fn parse(text: &str) -> u32 {\n    text.parse().unwrap()\n}\n";
    repo.write(
        "own/Cargo.toml",
        "[package]\nname = \"own\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [lints.clippy]\nall = \"warn\"\n",
    );
    repo.write(
        "plain/Cargo.toml",
        "[package]\nname = \"plain\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    repo.write("own/src/lib.rs", unwrap);
    repo.write("plain/src/lib.rs", unwrap);
    repo.commit();
    let check = repo.guardian(&["check", EVERY_LINE]);
    let report = check_report(&repo);
    assert_eq!(check.status.code(), Some(1), "{report}");
    assert!(
        report.contains(
            "rust-clippy: fail (1 rule violation(s); the project's own levels where it has \
             `[lints]`, guardian's elsewhere)"
        ),
        "{report}"
    );
    assert!(report.contains("plain/src/lib.rs:2:5: R7"), "{report}");
    assert!(!report.contains("own/src/lib.rs:2:5"), "{report}");
}

/// A repository with both languages checks the main build, then the other build that holds
/// changed files, with each step named by its language and the other build's folder.
#[test]
fn check_runs_both_languages() {
    if !has("cargo") || !has("zig") {
        return;
    }
    let repo = Repo::new("both");
    repo.write("guardian.toml", "languages = [\"zig\", \"rust\"]\n");
    repo.write(".gitignore", ".zig-cache/\nzig-out/\ntarget/\n.guardian/\n");
    repo.write("tools/demo/rustfmt.toml", "hard_tabs = false\n");
    repo.write(
        "build.zig",
        "const std = @import(\"std\");\n\
         pub fn build(b: *std.Build) void {\n\
         \x20   const tests = b.addTest(.{ .root_module = b.createModule(.{\n\
         \x20       .root_source_file = b.path(\"src/root.zig\"),\n\
         \x20       .target = b.standardTargetOptions(.{}),\n\
         \x20       .optimize = b.standardOptimizeOption(.{}),\n\
         \x20   }) });\n\
         \x20   b.step(\"test\", \"Run the tests\").dependOn(&b.addRunArtifact(tests).step);\n\
         }\n",
    );
    repo.write(
        "src/root.zig",
        "const std = @import(\"std\");\n\npub fn one() u32 {\n    return 1;\n}\n\n\
         test \"one\" {\n    try std.testing.expect(one() == 1);\n}\n",
    );
    repo.write(
        "tools/demo/Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    repo.write("tools/demo/src/lib.rs", "pub fn one() -> u32 {\n    1\n}\n");
    repo.write("tools/demo/tests/one.rs", ONE_TEST);
    repo.commit();
    repo.write(
        "tools/demo/src/lib.rs",
        "pub fn one() -> u32 {\n    2 - 1\n}\n",
    );
    let check = repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert!(check.status.success(), "{report}");
    for step in [
        "test-debug: pass",
        "rust-test-dev (tools/demo): pass",
        "rust-clippy (tools/demo): pass",
    ] {
        assert!(report.contains(step), "{step}\n{report}");
    }
    assert!(!repo.file("tools/demo/Cargo.lock").exists());
}

/// `init rust` writes a project whose own check passes.
#[test]
fn init_rust_passes_its_own_check() {
    if !has("cargo") {
        return;
    }
    let repo = Repo::new("init-rust");
    let init = repo.guardian(&["init", "rust", ".", "--no-check", "--no-git"]);
    assert!(init.status.success(), "{}", stderr(&init));
    for file in [
        "Cargo.toml",
        "clippy.toml",
        "rustfmt.toml",
        "src/main.rs",
        "src/lib.rs",
        "tests/no_alloc.rs",
        "AGENTS.md",
        "CLAUDE.md",
        ".gitignore",
        ".githooks/pre-commit",
    ] {
        assert!(repo.file(file).exists(), "{file}");
    }
    let hook = std::fs::read_to_string(repo.file(".githooks/pre-commit")).expect("a hook");
    assert!(hook.contains("\nguardian format\n"), "{hook}");
    repo.commit();
    let check = repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert_eq!(check.status.code(), Some(0), "{report}");
    assert!(report.contains("rust-test-release-safe: pass"), "{report}");
    assert!(report.contains("rust-clippy: pass"), "{report}");
    assert_eq!(git_status(&repo), "");
}

/// A Zig project whose `ignore` names `examples`, a package of its own that the project's tests
/// never build.
fn repo_with_ignored_package(name: &str) -> Repo {
    let repo = Repo::new(name);
    repo.write("guardian.toml", "ignore = [\"examples\"]\n");
    repo.write(".gitignore", ".zig-cache/\nzig-out/\n.guardian/\n");
    let build = "const std = @import(\"std\");\n\
         pub fn build(b: *std.Build) void {\n\
         \x20   const tests = b.addTest(.{ .root_module = b.createModule(.{\n\
         \x20       .root_source_file = b.path(\"src/root.zig\"),\n\
         \x20       .target = b.standardTargetOptions(.{}),\n\
         \x20       .optimize = b.standardOptimizeOption(.{}),\n\
         \x20   }) });\n\
         \x20   b.step(\"test\", \"Run the tests\").dependOn(&b.addRunArtifact(tests).step);\n\
         }\n";
    repo.write("build.zig", build);
    repo.write("examples/build.zig", build);
    write_limits(&repo, "src/root.zig", 10);
    write_limits(&repo, "examples/src/root.zig", 10);
    repo.commit();
    repo
}

/// Writes a Zig file with a function that keeps a number to `limit`, and a test of it.
fn write_limits(repo: &Repo, path: &str, limit: u32) {
    let text = format!(
        "const std = @import(\"std\");\n\n\
         pub fn clamp(x: u32) u32 {{\n    if (x > {limit}) return {limit};\n    return x;\n}}\n\n\
         test \"clamp\" {{\n    try std.testing.expect(clamp({}) == {limit});\n    \
         try std.testing.expect(clamp(3) == 3);\n}}\n",
        limit + 1
    );
    repo.write(path, &text);
}

/// `check` mutates what changed outside the folders in `ignore`, and nothing in them.
#[test]
fn check_mutates_nothing_in_ignored_folders() {
    if !has("zig") {
        return;
    }
    let repo = repo_with_ignored_package("check-ignore");
    write_limits(&repo, "src/root.zig", 20);
    write_limits(&repo, "examples/src/root.zig", 20);
    let check = repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert!(check.status.success(), "{report}");
    assert!(report.contains("mutate src/root.zig: "), "{report}");
    assert!(!report.contains("examples/"), "{report}");
}

/// With changes only in the folders in `ignore`, `check` has nothing to mutate, and passes.
#[test]
fn check_passes_when_only_ignored_folders_changed() {
    if !has("zig") {
        return;
    }
    let repo = repo_with_ignored_package("check-ignore-only");
    write_limits(&repo, "examples/src/root.zig", 20);
    let check = repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert!(check.status.success(), "{report}");
    assert!(
        report.contains("mutate: nothing changed to mutate\n"),
        "{report}"
    );
}

/// A recursive function, a call to `unwrap` and bad formatting, each in a function whose name
/// starts with `name`.
fn careless(name: &str) -> String {
    format!(
        "pub fn {name}_turn(n: u32) -> u32 {{\n    if n == 0 {{ 0 }} else {{ \
         {name}_turn(n - 1) }}\n}}\n\n\
         pub fn {name}_first(x: Option<u32>) -> u32 {{\n    x.unwrap( )\n}}\n"
    )
}

/// The call graph, Clippy and `cargo fmt` cover a whole build, and leave out what they find in
/// the folders in `ignore`. A lint that such a package denies, which stops cargo before what
/// depends on it, hides nothing there.
#[test]
fn whole_build_steps_leave_ignored_folders_out() {
    if !has("cargo") {
        return;
    }
    let library = "pub fn two() -> u32 {\n    made::made_turn(2)\n}\n";
    let repo = cargo_repo("rust-ignore", library);
    repo.write(
        "guardian.toml",
        "languages = [\"rust\"]\nignore = [\"made\"]\n",
    );
    let package = "version = \"0.1.0\"\nedition = \"2024\"\n";
    repo.write(
        "Cargo.toml",
        &format!(
            "[package]\nname = \"demo\"\n{package}\n[workspace]\nmembers = [\"made\"]\n\n\
             [dependencies]\nmade = {{ path = \"made\" }}\n\n\
             [lints.clippy]\nunwrap_used = \"deny\"\n"
        ),
    );
    repo.write(
        "made/Cargo.toml",
        &format!("[package]\nname = \"made\"\n{package}\n[lints.clippy]\nunwrap_used = \"deny\"\n"),
    );
    repo.write("made/src/lib.rs", &careless("made"));
    repo.write("tests/one.rs", ONE_TEST);
    repo.commit();
    let check = repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert!(check.status.success(), "{report}");
    for step in ["rust-fmt", "rust-clippy", "callgraph"] {
        assert!(
            report.contains(&format!("{step}: pass")),
            "{step}\n{report}"
        );
    }
    assert!(!report.contains("made/src"), "{report}");

    repo.write("src/lib.rs", &format!("{library}\n{}", careless("own")));
    let failing = repo.guardian(&["check"]);
    let failed = check_report(&repo);
    assert_eq!(failing.status.code(), Some(1), "{failed}");
    for found in [
        "rust-fmt: fail",
        "src/lib.rs:10:5: R7 used `unwrap()`",
        "src/lib.rs:5:1: R1 ",
    ] {
        assert!(failed.contains(found), "{found}\n{failed}");
    }
    assert!(!failed.contains("made/src"), "{failed}");
}

/// `mutate --changed` leaves out the folders in `ignore`, but a file in one that is named is
/// still mutated.
#[test]
fn mutate_leaves_ignored_folders_out() {
    if !has("zig") {
        return;
    }
    let repo = repo_with_ignored_package("mutate-ignore");
    write_limits(&repo, "src/root.zig", 20);
    write_limits(&repo, "examples/src/root.zig", 20);
    let changed = repo.guardian(&["mutate", "--changed", "--workers", "2"]);
    assert!(changed.status.success(), "{}", stderr(&changed));
    let report = stdout(&changed);
    assert!(report.contains("mutate src/root.zig: "), "{report}");
    assert!(!report.contains("examples/"), "{report}");

    let path = "examples/src/root.zig";
    for arguments in [&["mutate", path][..], &["mutate", "--changed", path]] {
        let named = repo.guardian(arguments);
        assert!(named.status.success(), "{}", stderr(&named));
        let mutated = stdout(&named);
        assert!(mutated.contains(&format!("mutate {path}: ")), "{mutated}");
        assert!(!mutated.contains("0 of 0 caught"), "{mutated}");
    }
}

/// The tests leave out a target marked `test = false`, as cargo-fuzz marks each fuzzer, which
/// would never end, and still run the doctests.
#[test]
fn rust_tests_keep_to_cargos_own_targets() {
    if !has("cargo") {
        return;
    }
    let library = |answer: u32| {
        format!(
            "/// ```\n/// assert_eq!(demo::double(2), {answer});\n/// ```\n\
             pub fn double(x: u32) -> u32 {{\n    x * 2\n}}\n"
        )
    };
    let repo = cargo_repo("rust-test-false", &library(4));
    repo.write("guardian.toml", "[check.rust]\nnextest = false\n");
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [[bin]]\nname = \"never\"\npath = \"src/never.rs\"\ntest = false\n",
    );
    repo.write(
        "src/never.rs",
        "fn main() {}\n\n#[test]\nfn never_runs() {\n    panic!(\"test = false\");\n}\n",
    );
    repo.commit();
    let passed = repo.guardian(&["check"]);
    assert!(
        check_report(&repo).contains("rust-test-dev: pass"),
        "{}",
        stderr(&passed)
    );

    repo.write("src/lib.rs", &library(5));
    repo.guardian(&["check"]);
    assert!(
        check_report(&repo).contains("rust-test-dev: fail"),
        "{}",
        check_report(&repo)
    );
}

/// With its own `[lints]`, Clippy runs as the project's own `cargo clippy`, in its own
/// `target`, and a path dependency's warnings, such as a vendored crate's, don't count.
#[test]
fn clippy_keeps_to_the_workspace_in_its_own_target() {
    if !has("cargo") {
        return;
    }
    let repo = Repo::new("rust-vendored");
    repo.write("guardian.toml", "languages = [\"rust\"]\n");
    repo.write(".gitignore", "target/\n.guardian/\n");
    repo.write("rustfmt.toml", "hard_tabs = false\n");
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\nvendored = { path = \"vendor/vendored\" }\n\n\
         [lints.clippy]\nall = \"warn\"\n",
    );
    repo.write(
        "src/lib.rs",
        "pub fn two() -> u32 {\n    vendored::two()\n}\n",
    );
    repo.write(
        "vendor/vendored/Cargo.toml",
        "[package]\nname = \"vendored\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    repo.write(
        "vendor/vendored/src/lib.rs",
        "pub fn two() -> u32 {\n    let unused = 1;\n    2\n}\n",
    );
    let locked = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(&repo.path)
        .output()
        .expect("cargo is on the PATH, as `has` found");
    assert!(locked.status.success(), "{}", stderr(&locked));
    repo.write("tests/one.rs", ONE_TEST);
    repo.commit();
    let check = repo.guardian(&["check"]);
    let report = check_report(&repo);
    assert!(check.status.success(), "{report}");
    assert!(
        report.contains("rust-clippy: pass (0 rule violation(s); the project's own levels)"),
        "{report}"
    );
    assert!(repo.file("target/debug").is_dir(), "{report}");
    assert!(!repo.file(".guardian/rust/target").exists(), "{report}");
}

/// A Rust project whose tests are all for another target runs none, which is no pass, nor is it
/// one the next time. With a doctest, or when `guardian.toml` says so, it is.
#[test]
fn check_fails_when_no_rust_test_runs() {
    let repo = Repo::new("rust-no-tests");
    let source = "//! One.\n#[cfg(all(test, target_arch = \"wasm32\"))]\nmod tests {\n    \
                  #[test]\n    fn one() {\n        assert_eq!(\"1\".parse(), Ok(1));\n    }\n}\n";
    repo.write("guardian.toml", "languages = [\"rust\"]\n");
    repo.write("rustfmt.toml", "hard_tabs = false\n");
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    repo.write(
        "Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n",
    );
    repo.write("src/lib.rs", source);
    for _ in 0..2 {
        assert_eq!(repo.guardian(&["check"]).status.code(), Some(1));
        let report = check_report(&repo);
        assert!(report.contains("rust-test-dev: none"), "{report}");
        assert!(report.contains("rust-test: fail: no test ran"), "{report}");
    }
    repo.write("guardian.toml", "languages = [\"rust\"]\nno_tests = true\n");
    let meant = repo.guardian(&["check"]);
    assert!(meant.status.success(), "{}", check_report(&repo));
    repo.write("guardian.toml", "languages = [\"rust\"]\n");
    repo.write(
        "src/lib.rs",
        &format!("//! ```\n//! assert_eq!(\"1\".parse(), Ok(1));\n//! ```\n{source}"),
    );
    let documented = repo.guardian(&["check"]);
    assert!(documented.status.success(), "{}", check_report(&repo));
}

/// The same for Zig, whose build says nothing of how many tests there were.
#[test]
fn check_fails_when_zig_has_no_test() {
    if Command::new("zig").arg("version").output().is_err() {
        eprintln!("zig isn't installed; skipping");
        return;
    }
    let repo = Repo::new("zig-no-tests");
    repo.write("guardian.toml", "languages = [\"zig\"]\n");
    repo.write(
        "build.zig",
        "const std = @import(\"std\");\npub fn build(b: *std.Build) void {\n    \
         _ = b.step(\"test\", \"Run the tests\");\n}\n",
    );
    assert_eq!(repo.guardian(&["check"]).status.code(), Some(1));
    let report = check_report(&repo);
    assert!(report.contains("test: fail: no test ran"), "{report}");
}
