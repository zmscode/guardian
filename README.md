# guardian

Power of Ten rules for Zig and Rust, with one analyser that runs on any source tree. Nothing is copied into the project it checks: point `guardian` at the code and it reports which rules are broken, with a one-line fix for each.

The rules are Gerard Holzmann's [Power of Ten](https://spinroot.com/gerard/pdf/P10.pdf), plus parts of TigerBeetle's [TigerStyle](https://github.com/tigerbeetle/tigerbeetle/blob/main/docs/TIGER_STYLE.md), adapted to each language.

**Status:** done for Zig: the rules, the per-file checks, the call graph, mutation testing, fuzzing, `guardian init zig`, the hooks and `guardian report`. It matches the old zig-guardrails it replaces. Rust has the same commands, with `cargo fmt` and Clippy as steps of `check`, and fewer kinds of mutant. Known gaps are in [PLAN.md](PLAN.md). guardian once covered Python, TypeScript and Swift too; that support was removed to keep it small, and is in the git history.

## Layout

| Path                       | What it is                                                                  |
| -------------------------- | --------------------------------------------------------------------------- |
| `rules/registry.toml`      | Every rule and suggestion: ID, title, hint, how each language checks it     |
| `rules/core.md`            | The rules, independent of language                                          |
| `rules/zig.md`             | What Zig adds: examples, Zig specifics, tools, version notes                |
| `rules/rust.md`            | What Rust adds                                                              |
| `docs/AGENTS.zig.md`       | The generated AGENTS.md; a test fails if it is stale                        |
| `docs/AGENTS.rust.md`      | The same for Rust                                                           |
| `docs/power-of-ten-zig.md` | An explainer: how each of the ten rules maps to Zig                         |
| `src/`                     | guardian itself, in Rust                                                    |
| `templates/`               | What `guardian init` writes: `zig/`, `rust/`, and the files both get        |
| `tests/fixtures/zig/`      | Sources with the findings each must give; keep them byte-exact, unformatted |
| `tests/fixtures/rust/`     | The same for Rust; `line:column ID` where the column is checked             |

## Use

```bash
cargo install --git https://github.com/zmscode/guardian guardian --locked
```

From a checkout, `cargo install --path . --locked`. guardian needs git, and the compiler of each language it checks.

| Command                                                                                            | What it does                                                                                                                                                                                                                                                                                                                                                                                                                        |
| -------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `guardian init <zig\|rust> [dir] [--no-check] [--no-git]`                                          | A new project, or guardian added to one: AGENTS.md, the build files, a starter program, CLAUDE.md and the pre-commit hook. Existing files and git hooks are kept                                                                                                                                                                                                                                                                                  |
| `guardian hooks [--install]`                                                                       | Shows the Claude Code hooks for your user settings; `--install` adds them, keeping everything else                                                                                                                                                                                                                                                                                                                                  |
| `guardian scope [--files]`                                                                         | What would be checked: languages, builds and folders, what is left out and why, and what looks wrong, which fails it. The first `check` prints it too                                                                                                                                                                                                                                                                               |
| `guardian lint [--advice] [--changed[=ref]] [path...]`                                             | The rules, per file. `--advice` adds suggestions; `--changed` keeps only lines changed since `ref` (default `HEAD`), with no baseline                                                                                                                                                                                                                                                                                               |
| `guardian baseline [path...]`                                                                      | Records today's rule violations in `guardian-baseline.txt`                                                                                                                                                                                                                                                                                                                                                                          |
| `guardian check [--base=ref] [--all] [--quick]`                                                    | Before calling work done: tests in Debug and ReleaseSafe, the formatter, every rule on lines changed since the last passing check, the call graph, mutation testing of changed functions, and fuzzing. Rust packages that are as they were when their tests passed are left out, unless `--all` is given. `--quick` runs only the tests and lints, and is no pass. Writes `.guardian/check-report.txt` and keeps each step's output in `.guardian/steps/`                                    |
| `guardian format [--changed=ref]`                                                                  | Whether the files changed since `ref` (default `HEAD`) are laid out as `cargo fmt` or `zig fmt` would, as `check` asks. Changes nothing; the pre-commit hook runs it                                                                                                                                                                                                                                                                |
| `guardian report [--refresh] [--json]`                                                             | Everything guardian found, ranked as a plan of work: findings grouped by cause and ordered by what they break and what fixing them takes, plus hotspots, surviving mutants by function, weak and stale exceptions, baseline progress, tests and clean-ups worth adding, and what changed since the last report. Writes `.guardian/report.md` and a snapshot in `.guardian/history/`. It never fails; `--refresh` runs `check` first |
| `guardian callgraph`                                                                               | Recursion across files, stack arrays, and the most stack that `main`, each thread and each exported function can use, from the compiler's LLVM IR and assembly. Says how many functions it covers                                                                                                                                                                                                                                   |
| `guardian mutate [--changed[=ref]] [--workers n] [--seed n] [--shard n/count] [file or folder...]` | Mutation testing of the files named, or the whole project: most mutants compiled into one build and picked at run time, the rest in parallel copies; `--changed` keeps only functions changed since `ref`. Survivors listed in `accepted-mutants.txt` with a reason aren't reported                                                                                                                                                 |
| `guardian mutate --merge results...`                                                               | Adds the results that other machines' shares left in `.guardian/mutants.txt` to this project's                                                                                                                                                                                                                                                                                                                                      |
| `guardian fuzz [--runs n]`                                                                         | Runs the fuzz tests for `n` inputs each                                                                                                                                                                                                                                                                                                                                                                                             |
| `guardian hook`                                                                                    | Claude Code's `PostToolUse` and `Stop` hook                                                                                                                                                                                                                                                                                                                                                                                         |
| `guardian explain [ID or section]`                                                                 | A rule in full, with its examples, or a section that AGENTS.md leaves out. With no argument, all of it                                                                                                                                                                                                                                                                                                                              |
| `guardian reduce <file> <ID\|unparsed\|crash>`                                                     | The smallest part of a file that still gives a finding, that guardian still can't parse though the language's formatter can, or that still crashes it: for a bug report                                                                                                                                                                                                                                                             |
| `guardian agents zig`                                                                              | Prints the Zig AGENTS.md; `agents rust` prints Rust's                                                                                                                                                                                                                                                                                                                                                                               |

### Checks that read more than one file

- **Files the build doesn't reach (R10).** Zig compiles only what is imported, and says nothing about tests in a file that isn't. guardian follows imports from each `.zig` path in `build.zig` and the files it imports. It says nothing about a folder without a `build.zig`, or whose build looks for files itself or joins paths with `++`, and it can't tell an import that nothing uses. A file that something else builds, such as a script, has `//! R10 exception: <what builds it>`.
- **The same for Rust.** From each target in `Cargo.toml`, and those Cargo finds by itself, guardian follows `mod`, and any string that names a `.rs` file or a folder: `#[path]`, `include!`, the cases a test hands to a compiler. `cfg` is ignored, so a file for another platform is reached. It says nothing about a package where a macro makes up module names, and doesn't see a file that only another package names by path.
- **Reasons.** An exception needs a reason of at least four different words, and one for a whole file goes in the `//!` comments before its first code. `R1 exception: ok` waives nothing. `check` lists each new file-wide exception in its report.
- **Approved exceptions.** `guardian init` writes a `docs/exceptions.md`. In a project that has one, every exception comment for a rule must be in that list, by the file's path or its folder's. Suggestions need no row:

    ```text
    | R9 | `src/state/erased.zig` | Casts stored entities back to their type |
    ```

    `guardian.toml` can name another file:

    ```toml
    [exceptions]
    approved = "docs/approved.md"
    ```

The edit hook checks the list, but not which files are reached. `--changed` reports an unreached file only when the file is new, so run `guardian lint` to find one that lost its last import.

### Mutation testing

- **One build.** Each function with mutants becomes one copy of itself per mutant, and `GUARDIAN_MUTANT` picks the copy at run time, so the project compiles once. A mutant that can't go in that build (outside a function, in one that returns a type) runs by itself, and so does one the build's tests don't notice, unless that build proves the plain code would do the same.
- **Only the tests that matter.** guardian runs the build's test binaries itself, with the folder, arguments and environment the build gives them. For each mutant it runs the tests that call the changed function, quickest first, and stops at the first failure. A mutant survives only once every binary that calls it has passed. Where a binary can't be run this way, guardian says why and runs the whole test command.
- **Hangs.** A test that takes 10 times as long as it does unchanged, and at least 3 seconds, counts as hung, which catches the mutant. Where something compiles first, the limit is at least a minute.
- **Random tests.** A run picks one seed for all mutants, and tries a mutant that it doesn't catch with a second. A test of random inputs can still miss a mutant that another run catches. One that only the second seed catches is reported as caught by chance: the test rarely reaches that line. Each file's line gives the seeds behind its results, the log gives each mutant's, and `guardian mutate --seed <n> <file>` runs with that seed again. A kept result isn't run again, so to replay one, remove `.guardian/mutants.txt` first.
- **No coverage.** A mutant that survives in a function no test calls is counted by itself, and the function gets one finding, "no test calls `name`", in place of one per mutant.
- **Score.** Each file's score is the mutants caught or timed out, over those and the survivors, the ones in uncalled functions included. What didn't compile, and what the project accepted, don't count.
- **Outside the combined build.** Mutants outside a function, or in one that returns a type, each cost a build. Their count is in the file's line. To leave them out:

    ```toml
    [mutate]
    static = "skip"
    ```

- **Kept results.** Each result goes in `.guardian/mutants.txt` as it comes, with a hash of the files its test binaries are made from. The next run uses those that still hold, whether the last one finished or not. Another Zig, guardian or test command drops them all.
- **Which survivors run again.** A survivor that the one build proves isn't compiled again by itself: it ran in every binary that calls it, in a function that nothing runs while compiling. In gui that was 500 to 540 of 5,038 mutants and more than half of the time, and running them again changed no result. To run every survivor again in the plain code, as guardian once did:

    ```toml
    [mutate]
    recheck = "all"
    ```

- **Only product code.** `check` and `mutate --changed` leave out the folders in `ignore`, and files that only tests use: files with tests and nothing `pub`, and files that are only imported from test code (a test, or a declaration named `test*`, such as `pub const testing = @import("samples.zig")`). The root of a module the build compiles always counts as product code. A file named on the command line is mutated whatever it is.
- **Kinds.** Comparisons, `and`/`or`, `+ - * /`, `+=`/`-=`, `@max`/`@min`, `true`/`false`, `0`/`1`, a `!` taken out of a condition, an `if`'s whole condition replaced with `true` or `false`, and statements taken out: assignments, calls and early `if (...) return`. Also:
    - a function's body replaced with a plain value of its return type: `return 0;` and `return 1;`, `true` and `false`, `null`, `&.{}` for a slice, nothing for `void`, and `error.GuardianMutant` for an inferred error set;
    - what `orelse` or `catch` does replaced with `unreachable`, and what an `errdefer` does taken out;
    - a number compared with moved by one, the way that swapping `<` for `<=` doesn't cover;
    - one more turn of a `for` over one range, unless the loop can leave early, which makes the range a bound;
    - a one-line `switch` prong taken out, when an `else` that isn't `unreachable` would get its values.

    Each survivor says what the tests are likely missing, such as "no test uses the exact boundary value".

- **What can't compile is left out.** A mutant that can leave a name unused is first put through `zig ast-check`, which rejects unused names without building. Those that fail are counted as `left out: wouldn't compile`. What it said is kept in `.guardian/first-pass.txt`.
- **Calls that change nothing a test sees** aren't taken out: `ensureTotalCapacity`, `ensureTotalCapacityPrecise`, `ensureUnusedCapacity`, `log.debug`, `log.info`, `log.warn`, `log.err` and `debug.print`. A name with a dot matches the end of the call, one without its last part. Mutants inside their arguments stay.

    ```toml
    [mutate]
    skip_calls = ["prefetch"]     # added to those
    skip_calls_defaults = false   # leaves those out
    ```

- **The test command.** `zig test src/root.zig` when its imports reach the files being mutated, else `zig build test`. A project whose test step also lints or checks formatting names one that only runs the tests in `guardian.toml`:

    ```toml
    [mutate]
    test = ["zig", "build", "unit"]
    ```

- **Disk space.** Each worker's copy starts as a clone of `.guardian/cache`, a build cache that holds only what the project's tests need, so a copy is as big as one build of the tests and not the project's whole `.zig-cache`. The first run builds it, which takes longer; later ones keep it until it passes 1 GiB. The copies go when the run ends, or, if it was killed, at the next run or `Stop` hook.
- **What `check` asks.** It fails when fewer than half of the changed functions' mutants are caught, once there are at least four. Another share, or 0 for none:

    ```toml
    [mutate]
    score_min = 70
    ```

- **Survivors stay.** Those of a check that passed are kept in `.guardian/survivors.txt`, and each later check tries them again, until they are caught, accepted, or their code is gone.
- **Accepted mutants.** A change no test can see goes in `accepted-mutants.txt` at the project root, under a `#` line giving the reason. The entry is the line the report prints: file, function, and the line before and after, so it survives edits elsewhere. An entry whose mutant is now caught is reported, to be taken out.

Findings read `path:line:column: ID message`, followed by one line per ID with its title and what to do instead.

### Mutation testing on Rust

The report, the score, accepted mutants and kept results are the same as Zig's. The engine differs:

- **One build for most mutants,** each behind a switch that an environment variable picks. Each test runs alone, and a mutant only in the tests that reach it, up to the first that fails.
- **The rest, one build each.** A mutant that can't sit behind a switch, or didn't compile there, is written into a worker's copy of the workspace, where `cargo test -p <its package>` builds it and runs the tests, doctests included. When the shared build fails with an error that no mutant can be blamed for, guardian shows it, and only the mutants of that file go this way, or of its package when the file has none.
- **nextest's limits are kept.** In a project with a `.config/nextest.toml`, where nextest is installed, `cargo nextest run` takes the place of `cargo test` there, so doctests aren't run. Tests that a `test-group` or `threads-required` in the default profile keeps apart are kept apart in the shared build too, and mutants built by themselves then run their tests one copy at a time.
- **Workers** are two-thirds of the cores, up to 8, or up to 32 where there are 4 GB of memory for each.
- **Only its own package's tests** run, not those of packages that use it.
- **The copies have no `.git`.** The unchanged tests run in one first, so a test that needs the project's own folder stops the run with a message, instead of seeming to catch every mutant.
- **Nothing of the project's changes.** The copies start as clones of `.guardian/rust/mutate-target`, which holds one build of the tests; `GUARDIAN_BUILD_DIR` moves both. A path in a manifest that leaves the workspace is written out in full in the copy.
- **Hangs.** In the shared build, a test hangs when it reaches the mutant's switch 200 times more often than unchanged, and at least 10 million times, which finds most endless loops in well under a second. One that never reaches the switch has a time limit: 10 times as long as unchanged, and at least 3 seconds, then once more with 30 times as long, and at least 10 seconds. For a mutant built by itself, the limit is 10 times the whole test run, and at least 10 seconds. The build isn't counted.
- **Kinds.** `<` and `<=`, `>` and `>=`, `==` and `!=`, `&&` and `||`, `+` and `-`, `0` and `1`, and the whole body of a function that returns `bool` or nothing. An `&&` beside a `let` stays, as no `||` can stand there. Zig has more.
- **Left out:** test code, `const` and `static` items, the arguments of macros, build scripts, examples, benchmarks, and modules that only a `#[cfg(test)] mod` declares.
- **Kept results** hold until a file of their package changes, or of a member it needs, or one that every package shares (see [`guardian check` on Rust](#guardian-check-on-rust)). With a test command of the project's own, any file of the workspace counts.
- **The test command** can be the project's own. It must build in `CARGO_TARGET_DIR`:

    ```toml
    [mutate.rust]
    test = ["cargo", "nextest", "run"]
    ```

`--seed`, `[mutate] static`, `recheck` and `skip_calls` are Zig's only.

### A whole codebase, on several machines

`guardian mutate .` mutates everything outside the folders in `ignore`. To share that out, give each machine the same sources, guardian and compiler, and its own share:

```bash
guardian mutate . --shard 1/8
```

Each works out the same shares: whole packages for Rust, files for Zig, and a package too large for one machine by file. Then copy each machine's `.guardian/mutants.txt` to one of them, under names of their own, and merge them there:

```bash
guardian mutate --merge results/1.txt results/2.txt
```

`guardian mutate .` then reports everything, and runs only what is missing.

### Progress

`guardian check` and `guardian mutate` print each step's name when it starts and its time when it ends. During mutation testing a line at least every 10 seconds gives the mutants done, caught, survived and timed out, the time so far and an estimate of the time left, once there are enough results to tell. While it times each test, the line counts them and names the one that has taken longest. Every 30 seconds each other step under way gets a line too: its time, the last line it printed, and, if it has printed nothing for 30 seconds, for how long and what it was at. `.guardian/progress.txt` holds the same, replaced in one step, and each survivor is printed as it is found. When mutation testing is stopped, that file lists the mutants that weren't tried.

`guardian check --quick` runs only the tests, the formatter, Clippy and the rules on changed lines. Its report says `result: quick pass`, which isn't a pass: the Stop hook still asks for a whole check, and the next one still covers everything since the last that passed.

Ctrl-C, SIGTERM and SIGHUP stop everything guardian started, remove its copies, and leave a report marked `INCOMPLETE`, which never counts as a pass. After a SIGKILL the next run stops what was left, but only processes that carry guardian's own mark. A signal that was ignored when guardian started, as under `nohup`, stays ignored.

The tests, fuzzing and lints run beside the other steps of `check`. Its cargo commands share one limit on compile jobs, `build.jobs` in cargo's configuration or else one per core, so they don't start several times as many compilers. One that fails there runs again by itself before it counts. A project whose `zig build test` does more than run tests can name a step with only its fuzz tests, since `--fuzz` runs the whole step again:

```toml
[fuzz]
test = ["zig", "build", "fuzz"]
```

`check` and `fuzz` run every step to the end, so one failure hides no other. A step that prints nothing for 15 minutes is stopped as hung, with everything it started; `GUARDIAN_IDLE_MINUTES` changes the limit. One that is waiting for cargo's lock, because another cargo command is using the same build folder, is given four times as long. The report says whether a stopped step was waiting for that lock, compiling or running tests, and names the processes that were there; `.guardian/steps/<step>.stuck.txt` has them all and, on macOS, says where to find the stacks of up to three of them.

A failed step's report names each failed test with what it printed. When a step runs again by itself, the first run's output stays in `.guardian/steps/<step>.first.log`.

`zig build test --fuzz` ends with success even when an input fails, so guardian reads its output. Each failing input is kept in `.guardian/fuzz/`. Zig can't be told to try one first, so put it beside its test and in the test's options, `.corpus = &.{@embedFile("<name>")}`. Every test run then tries it.

On Rust, `fuzz` runs two kinds. `#[test] fn fuzz_<name>()` functions read how many inputs to try from `FUZZ_RUNS`, and run in `release-safe` if the project defines it, else in `release`; `[fuzz.rust] test` names another command. The cargo-fuzz targets that `fuzz/Cargo.toml` declares are built once and then each run, for 30 seconds unless `--runs` gives a count; a target that is still loading its saved inputs then runs on until they are loaded. They need a nightly toolchain, cargo-fuzz and an up-to-date `fuzz/Cargo.lock`; without those they are skipped, with the reason. They start from `fuzz/corpus` and `fuzz/seeds`, and what they add goes in `.guardian/rust/fuzz`, not the project. The tests build in `.guardian/rust/fuzz-target`, only the targets that hold a fuzz test, and the cargo-fuzz targets beside them in `.guardian/rust/guided-target`.

### Starting a project

```bash
guardian init zig my-app
```

This runs `zig init --minimal`, then adds AGENTS.md, a drop-in `build.zig`, a starter `src/main.zig`, CLAUDE.md, a `.gitignore` and a git pre-commit hook. The hook runs `guardian format` and `guardian lint --changed` on every commit. A project with git hooks of its own, in the folder that `core.hooksPath` names or in `.git/hooks`, keeps them: guardian writes no hook, and says which lines to add.

```bash
guardian init rust my-app
```

This writes a `Cargo.toml` with a `release-safe` profile and guardian's Clippy levels in `[lints]`, `clippy.toml`, `rustfmt.toml`, a starter `src/main.rs` and `src/lib.rs`, `tests/no_alloc.rs`, and the same shared files. Existing files are kept, and a project that has a `Cargo.toml` gets no `rustfmt.toml`, so its layout stays its own. In a project that already has guardian's AGENTS.md for Zig, it keeps that and writes a `guardian.toml` that names both languages; beside an AGENTS.md that isn't guardian's, it writes one that names Rust.

### `guardian check` on Rust

The tests run with `cargo test --no-fail-fast`, doctests included, in `dev` and in `release-safe` if `Cargo.toml` defines it, and beside them `cargo fmt --check` and Clippy, all across the workspace. Where cargo-nextest 0.9.85 or later is installed, it runs the tests, each in a process of its own and those of every package side by side; the doctests are then a step called `rust-doctest`, and only the tests that failed run again. `nextest = false` under `[check.rust]` in `guardian.toml` keeps `cargo test`, as does a test target with `harness = false`, unless the project has a `.config/nextest.toml` or says `nextest = true`. No target is named, so one marked `test = false`, as each cargo-fuzz target is, stays out. A package with its own `[lints]` (or `lints.workspace = true`) keeps its levels; any other gets guardian's from the registry, as flags. A Clippy warning fails the check with the rule the registry maps its lint to, or R10. At guardian's levels it does so only on lines that changed, and `cargo fmt --check` only for files that changed, so a project can take guardian up as it goes; the report counts the rest, and `guardian check --base=4b825dc642cb6eb9a060e54bf8d69288fbee4904`, git's empty tree, holds every line to the rules. At a project's own levels a warning fails the check wherever it is, and so does code that doesn't compile. A change can also cause a warning on a line it doesn't touch, such as a function that nothing calls any more: that is in the count only.

**Formatting is the project's, not yours.** rustfmt takes settings from your home folder when the project has no `rustfmt.toml`, so one person's commit can fail where another's passes. `check` and `guardian format` then use rustfmt's defaults. An empty `rustfmt.toml` makes plain `cargo fmt` do the same.

**Only what changed is tested.** When a package's tests pass, guardian keeps a hash of what they are made from in `.guardian/rust/passed.txt`: its files, those of the workspace members it needs, however far down, and the files that every package shares. Those are `Cargo.lock`, every manifest, the toolchain, cargo and nextest settings, and any file in no package's folder. The compiler and `RUSTFLAGS` count too. While the hash is the same, its tests, doctests and fuzz tests aren't run again, and the report says so. It goes by contents, so a change that is undone needs no new run. A test that reads another package's files without depending on it isn't seen, nor is what is in a folder that git ignores, so run `guardian check --all` in CI and before a release. Without a `Cargo.lock`, everything runs every time.

Nothing of the project's changes. With a `Cargo.lock`, every command passes `--locked`, and the tests use the project's own target. So does Clippy at the project's own levels, since that is the project's own `cargo clippy`; with guardian's flags, which would rebuild that output, it builds in `.guardian/rust/target`. The call graph builds every library, binary and test target with one cargo command, in `.guardian/rust/ir-target`, which starts as a copy-on-write clone of the dependencies in the project's debug build. Clippy's findings in a path dependency that isn't a workspace member, such as a vendored crate, don't count. Nor do lints of what an attribute or derive from another crate generates, as `#[wasm_bindgen]` does, since the project can't fix that code; compile errors always count. When a lint denied in a folder in `ignore` stops cargo before the packages that depend on it, Clippy runs again with every lint at most a warning. With no `Cargo.lock`, everything runs in a copy in `.guardian/rust/copy/`, so the project gets no `Cargo.lock`.

guardian's own builds are gigabytes, so on a slow disk, such as a USB drive, `check` mostly waits for it. `GUARDIAN_BUILD_DIR=/a/folder/elsewhere` puts them there, in a folder for each project, with mutation testing's copies: on guardian's own code that step took 189 s on a USB drive and 32 s like this. `CARGO_TARGET_DIR` does the same for the project's own builds. A compiler cache works too, since guardian passes cargo's settings on: with `RUSTC_WRAPPER=sccache` and a full cache, building guardian's own tests from nothing took 18.3 s in place of 20.7 s, so guardian doesn't set one itself. To limit them, set `gigabytes_max` under `[builds]` in `guardian.toml`: when `check` ends over it, whole builds go, largest first. Set it above what one check needs, or each will build everything again.

In a huge repository, git itself can be the slow part of the hooks. `git config core.fsmonitor true` and `git config core.untrackedCache true` make it keep track of changes instead of looking for them.

On Zig, `check` runs `zig fmt --check` on the files that changed.

A pre-commit hook that an earlier guardian wrote runs `cargo fmt --check` or `zig fmt --check` over the whole project; put `guardian format` in its place.

In a repository with both languages, `check` runs the build at the working directory, then each other build that holds changed files: its tests, and for Rust its lints too. Those steps carry the build's folder, as in `rust-test-dev (tools/demo)`. The call graph, mutation testing and fuzzing are for the main build.

### What the first check covers

Run `guardian scope` before anything else in a project. It shows the languages and where they were chosen, each build, how many files are checked in each folder, what is left out and why, files that no build reaches, and what `check` will compare with. What git ignores isn't listed.

It fails when something looks wrong: a build in a language that isn't chosen, a chosen language with no files, an `ignore` folder with no source, or no build at all. `check` fails when no test ran, too: `cargo test` succeeds with none, as when each is for another target. A project that means it says `no_tests = true` in `guardian.toml`, and with nothing to catch its mutants, `score_min = 0` under `[mutate]`. For Zig, whose build doesn't count its tests, it looks for a `test` in the source. `check` fails too when something would go untested: a build in a language that isn't chosen, a chosen language with sources and no build, or no build at all. A project that has nothing to build says so with `no_build = true` in `guardian.toml`.

`check` covers what changed since the last one that passed. Before any has, it compares with where the branch left the main one; on the main branch, with the commit that added `guardian.toml` or guardian's AGENTS.md; else with `HEAD`. A check that fails keeps its base for the next. So the first check of an old project doesn't lint and mutate all of its history: `guardian lint` and `guardian mutate` do that, and `--base=<ref>` chooses another commit. To hold all of an old project to the full check, compare it with git's empty tree: `guardian check --base=4b825dc642cb6eb9a060e54bf8d69288fbee4904`.

### Opting a project in

`guardian lint` and `guardian check` work in any directory. The hooks act only in projects that opt in, so they can be installed once for every session. A project opts in with either of these at its root:

- a `guardian.toml`, or
- an AGENTS.md from `guardian agents zig > AGENTS.md` or `guardian agents rust > AGENTS.md`.

Either one says which languages to check: `languages = ["zig", "rust"]` in `guardian.toml`, or else the first line of AGENTS.md. When neither does, guardian checks Rust in a project with a `Cargo.toml` and no `build.zig`, and Zig in any other: `.rs` files in a Zig project that didn't name Rust are left alone. A Rust file that can't be parsed, as while it is half-written, gets a note and only the checks that need no syntax tree (R11, R20 and exceptions); the note doesn't fail `lint` or block the edit hook. In Zig, only the part that can't be parsed goes unchecked, except for what a few tokens show: `while (true)`, `catch {}`, `always_tail`, skipped tests, runtime safety turned off, and pointer casts.

Sources that break the rules on purpose, such as test fixtures, can be left out with `ignore = ["tests/fixtures"]` in `guardian.toml`: root-relative folders that `lint`, `lint --changed`, `mutate --changed`, `check` and the hooks pass over. `check` doesn't mutate what changed in one, and doesn't test a build in one. The call graph, Clippy and `cargo fmt` cover the whole build, folders in `ignore` included, and what they find in one isn't reported and fails nothing. The project's own tests still run whole, and code in one that doesn't compile still fails the build it is part of. A file in one is still linted or mutated when it is named.

### Claude Code hooks

Install once, for every project, with `guardian hooks --install`. It backs your settings up to `settings.json.before-guardian` first, and adds these entries to `~/.claude/settings.json` (`guardian hooks` shows the change without making it):

```json
{
	"hooks": {
		"PostToolUse": [
			{
				"matcher": "Edit|MultiEdit|Write|Bash",
				"hooks": [{ "type": "command", "command": "guardian hook", "timeout": 60 }]
			}
		],
		"Stop": [{ "hooks": [{ "type": "command", "command": "guardian hook", "timeout": 60 }] }]
	}
}
```

- **After an edit,** guardian lints the file. A rule finding blocks the agent until it's fixed; suggestions come back as a note.
- **After a shell command,** it lints lines changed since `HEAD`, and reports only when that report changed.
- **On stop,** it blocks once while source has changed since the last passing `guardian check`.

The hooks find the project from the edited file, so a session started in a parent folder is covered too.

## Changing the rules

`guardian agents zig` prints the AGENTS.md: `core.md` merged with `zig.md`, with titles, limits, commands and tables filled from the registry. A line in `rules/` that ends in `<!-- detail -->`, and each rule's examples, are left out to keep that file short: `guardian explain` prints them. To change a rule, edit `rules/`, then regenerate:

```bash
cargo run -q -- agents zig > docs/AGENTS.zig.md
```

## Testing guardian

```bash
cargo test
```

The unit tests and `tests/cli.rs` take a few seconds. `tests/builds.rs` builds Zig and Rust projects, and takes about half a minute; `cargo test --lib --test cli` leaves it out. The tests include random-input tests of guardian's parsers. Each failure is first made as small as it can be, then prints a seed that `GUARDIAN_SEED=<seed>` replays, with the name of its test to run that test alone. `GUARDIAN_FUZZ_RUNS=<n>` runs more inputs. `cargo test --release std_relations -- --ignored` checks over Zig's std that a blank line, a rename or a mutant changes only what it should.

For deep, coverage-guided fuzzing there is a cargo-fuzz harness in `fuzz/`. It needs nightly Rust and `cargo install cargo-fuzz`:

```bash
cd fuzz
cargo +nightly fuzz run zig_lint corpus/zig_lint seeds/zig_lint -- -max_total_time=300
```

| Target      | What it feeds arbitrary text to                                                          |
| ----------- | ---------------------------------------------------------------------------------------- |
| `zig_lint`  | The whole Zig lint and mutant selection; findings and mutants must stay in the file      |
| `rust_lint` | The whole Rust lint: nesting guard, `syn` and the checks; findings must stay in the file |
| `git_diff`  | The `git diff -U0` parser; changed ranges must be 1-based and in order                   |
| `llvm_ir`   | The LLVM IR parser and the call-graph analysis                                           |
| `baseline`  | The `guardian-baseline.txt` parser                                                       |

`seeds/` holds real starting inputs, and is committed. `corpus/` grows as the fuzzer runs, and isn't.

## Rule IDs

An ID means one thing and is never reused. Rules are R1–R26 and suggestions S1–S32. R23 (headers), R26 (SwiftUI views), S19, S21, S22, S24 and S25 belonged to languages guardian no longer checks, and stay retired. R21 (undefined behavior) and S23 (indexing that can panic) are for Rust only.

S20, S31 and S32 follow ownership along each path of a function, and through calls into other files. They know no types, so they say nothing about what they can't resolve. `guardian lint` names each function that is too long, has too many paths or has a labelled switch, since ownership isn't checked there. The hook after each edit leaves S30 (unused declarations) out, as the next edit may use them.
