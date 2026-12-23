//! Mutation testing: are the tests and assertions checking anything? Makes one small change
//! at a time (flips `<` to `<=`, `and` to `or`, `+` to `-`, `0` to `1`, takes a statement
//! out), runs the tests, and reports each change they don't notice as S15. A surviving mutant
//! marks behavior no test or assertion pins down. Ported from the legacy `tools/mutate.zig`,
//! and made faster:
//!
//! - In `check`, only functions that changed are mutated, not whole files.
//! - Mutants run in parallel, in copies of the project, so the working tree never changes.
//! - Mutants the project accepts as invisible, with a reason, aren't reported (`accepted`).
//! - A run counts as hung after a multiple of the baseline test time, not a fixed 10 minutes,
//!   and the whole process group is killed, so no test process lingers.
//! - Each result is kept as soon as it is known, for the next run (`saved`).
//!
//! What to change, what to keep and what to report is shared. How a changed project is built and
//! its tests run is an engine for each language ([`zig`], [`rust`]).
//!
//! A mutant that doesn't compile is reported as such and left out of the score: it says
//! nothing about the tests.
//!
//! R3 exception: guardian is a short-lived tool. It allocates what each file and command
//! needs, and the operating system takes it all back when it exits.

mod accepted;
mod rust;
mod saved;
mod shard;
pub mod unresolved;
mod zig;

pub use saved::replace;

use crate::config;
use crate::finding::Finding;
use crate::git::{self, ChangedLines};
use crate::languages;
use crate::progress;
use crate::project::Project;
use crate::registry::{Language, Registry};
use crate::report::{FileFindings, Show, append};
use saved::Saved;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Where the workers' copies of the project go, under the build root.
const WORK_ROOT: &str = ".guardian/mutate";
/// Held while a run uses `WORK_ROOT`. The system lets go of it however the run ends.
const LOCK: &str = ".guardian/mutate.lock";
/// The build cache that each copy's starts as a clone of. It holds what the tests of the
/// unchanged project need, where the project's own cache holds every build it ever made.
const CACHE: &str = ".guardian/cache";
/// The cache is kept between runs until it is larger than this, then built again.
const CACHE_BYTES_MAX: u64 = 1024 * 1024 * 1024;
/// Every mutant's result, as it came.
const RESULTS_LOG: &str = ".guardian/steps/mutate.log";
/// How often a running test is checked for having finished.
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Workers default to two-thirds of the cores. Each test run compiles, and the compiler uses
/// threads of its own: on 12 cores, 8 workers ran 7.7 times faster than 1, and 12 only a little
/// faster again. This many run at most where the machine doesn't say how much memory it has.
const WORKERS_UNMEASURED_MAX: usize = 8;
/// The memory for each worker to compile in: a Zig test binary was seen to take 2 to 3 GB. With
/// less, the machine swaps, which slows the workers and everything else on it.
const WORKER_BYTES: u64 = 4 << 30;
/// More workers than this mostly wait for the disk.
const WORKERS_DEFAULT_MAX: usize = 32;
/// How often removing a folder is tried.
const REMOVES_MAX: usize = 20;
/// More files than this in one project copy means the copy started in the wrong place.
const COPY_FILES_MAX: usize = 100_000;

/// One mutant: a token's replacement, where it is, and the function it is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mutant {
    pub line: usize,
    pub column: usize,
    /// Byte range of what it changes.
    pub start: usize,
    pub end: usize,
    pub original: String,
    pub replacement: String,
    pub kind: Kind,
    /// The first and last line of the function it is in, if any.
    pub function: Option<(usize, usize)>,
    /// The name of the function it is in, or `file`.
    pub owner: String,
}

/// What sort of change a mutant makes, for the hint on a survivor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// `<`, `<=`, `>` or `>=` swapped.
    Comparison,
    /// `==` and `!=` swapped.
    Equality,
    /// `and` and `or` swapped.
    Logic,
    /// An arithmetic operator, `+=` and `-=`, or `@max` and `@min` swapped.
    Arithmetic,
    /// `0` and `1`, or `true` and `false`, swapped.
    Constant,
    /// A `!` taken out of a condition.
    Negation,
    /// An `if`'s whole condition replaced with `true` or `false`.
    Condition,
    /// A statement taken out.
    Statement,
    /// A function's body replaced with a plain value of its return type.
    DefaultReturn,
    /// What `orelse` or `catch` does replaced with `unreachable`.
    Unreachable,
    /// What an `errdefer` does taken out.
    Errdefer,
    /// A number compared with moved by one.
    Boundary,
    /// One more turn of a loop over a range.
    RangeEnd,
    /// A `switch` prong taken out, so that `else` handles its values.
    Prong,
}

impl Kind {
    /// What a survivor of this kind says is missing from the tests.
    pub fn hint(self) -> &'static str {
        match self {
            Kind::Comparison | Kind::Boundary => "no test uses the exact boundary value",
            Kind::Equality => "no test separates the two cases",
            Kind::Logic => "no test has one condition true and the other false",
            Kind::Arithmetic => {
                "no test uses values where the result differs (try non-zero, non-one)"
            }
            Kind::Constant => "no test checks this starting value",
            Kind::Negation | Kind::Condition => "no test has this condition both true and false",
            Kind::Statement => "no test sees this line's effect",
            Kind::DefaultReturn => "no test checks this function's result or effect",
            Kind::Unreachable => "no test reaches the null or error path",
            Kind::Errdefer => {
                "no test fails after allocating here, or the allocator doesn't check leaks"
            }
            Kind::RangeEnd => "no test checks how many times the loop runs",
            Kind::Prong => "no test reaches this prong with a value `else` handles differently",
        }
    }
}

/// A file to mutate: its path relative to the build root, its text, and its mutants.
#[derive(Debug)]
pub struct Target {
    pub path: String,
    pub text: String,
    pub mutants: Vec<Mutant>,
}

impl Target {
    fn copy(&self) -> Target {
        Target {
            path: self.path.clone(),
            text: self.text.clone(),
            mutants: self.mutants.clone(),
        }
    }
}

/// Why there is nothing to say of the mutants when the unchanged tests ran none.
pub const NO_TESTS: &str = "no test ran, so nothing can notice a change; write a test first";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Caught,
    Survived,
    NoCompile,
    TimedOut,
    /// It survived, and no test calls its function while the tests run: Stryker's "no
    /// coverage". It says to write a test, not to sharpen one.
    NoCoverage,
}

/// What became of a mutant, which test binary decided it, when one did, and with which seed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    outcome: Outcome,
    by: Option<String>,
    /// The seed the tests ran with when they decided it, if a binary ran directly.
    seed: Option<u32>,
    /// Caught with the second seed after the first missed it: the test's random inputs only
    /// sometimes reach the change.
    by_chance: bool,
}

impl Verdict {
    fn of(outcome: Outcome) -> Verdict {
        Verdict {
            outcome,
            by: None,
            seed: None,
            by_chance: false,
        }
    }
}

/// What mutation testing found in one file.
#[derive(Debug, Default)]
pub struct Tally {
    pub path: String,
    pub caught: usize,
    pub no_compile: usize,
    /// Mutants dropped before building, since the compiler's first pass rejects them.
    pub left_out: usize,
    pub survivors: Vec<Mutant>,
    /// The caught mutants, to find entries of the accepted list that are now caught.
    pub caught_mutants: Vec<Mutant>,
    /// Of those, the ones only timing out caught.
    pub timed_out: usize,
    /// Of those, the ones a second seed caught after the first missed, with that seed.
    pub by_chance: Vec<(Mutant, u32)>,
    /// Mutants in functions no test calls: not run, or run and not noticed.
    pub no_coverage: Vec<Mutant>,
    /// Mutants that can't go in the combined build (outside a function, or in one that runs
    /// only at compile time), so each costs a build of its own.
    pub alone_static: usize,
    /// Of those, the ones `[mutate] static = "skip"` left out.
    pub skipped_static: usize,
    /// The seeds that decided this file's results, to replay them with `--seed`.
    pub seeds: std::collections::BTreeSet<u32>,
}

impl Tally {
    /// Detected over valid, as Stryker defines its score: caught and timed out over those and
    /// the survivors and the mutants no test covers. What didn't compile, and what the project
    /// accepted, don't count. None with nothing valid.
    pub fn score(&self, accepted: usize) -> Option<f64> {
        let valid = self.caught + self.survivors.len() - accepted + self.no_coverage.len();
        (valid > 0).then(|| {
            let detected = u32::try_from(self.caught).map_or(f64::MAX, f64::from);
            let valid = u32::try_from(valid).map_or(f64::MAX, f64::from);
            100.0 * detected / valid
        })
    }
}

#[derive(Debug, Default)]
struct Options {
    changed: Option<String>,
    workers: Option<usize>,
    /// The tests' first seed, to replay a run; the second is derived from it.
    seed: Option<u32>,
    /// One machine's share of the files.
    shard: Option<shard::Shard>,
    /// Results of other machines to add to this one's, in place of a run.
    merges: bool,
    paths: Vec<String>,
}

const USAGE: &str = "usage: guardian mutate [--changed[=<ref>]] [--workers <n>] [--seed <n>] \
                     [--shard <n>/<count>] [<file or folder>...], or guardian mutate --merge \
                     <results>...";

pub fn command(registry: &Registry, arguments: &[String]) -> Result<ExitCode, String> {
    let options = parse(arguments)?;
    let cwd = std::env::current_dir().and_then(|cwd| cwd.canonicalize());
    let cwd = cwd.map_err(|error| format!("working directory: {error}"))?;
    let project = Project::containing(&cwd);
    let build_root = project.build_root(&cwd, &project.languages()?);
    if options.merges {
        let others: Vec<PathBuf> = options.paths.iter().map(|path| cwd.join(path)).collect();
        let count = saved::merge(&build_root, &others)?;
        println!("guardian: {count} result(s) merged; the next run uses those that still hold");
        return Ok(ExitCode::SUCCESS);
    }
    let _watch = progress::Watch::begin(&project.root)?;
    let _step = progress::Step::start("mutate");
    let changed = match &options.changed {
        Some(base) => Some(git::changed(&project.root, base, &[".".to_owned()])?),
        None => None,
    };
    let (mut paths, names_a_file) = named_paths(&project, &cwd, &options.paths)?;
    if options.paths.is_empty() {
        paths = match &changed {
            Some(changed) => changed_paths(&project, changed)?,
            None => project.sources(&[".".to_owned()])?,
        };
    }
    let language = languages::language_for(&project, &build_root, languages::Step::Mutation)?;
    let mut targets = targets(&project, &build_root, language, &paths, changed.as_ref())?;
    if let Some(shard) = options.shard {
        let units = units(language, &build_root, &targets)?;
        targets = shard::take(targets, &units, shard);
    }
    let tallies = run(
        language,
        &build_root,
        &targets,
        options.workers.unwrap_or_else(default_workers),
        names_a_file,
        options.seed,
    )?;
    let (summary, files) = summarize(&project, &build_root, &targets, &tallies)?;
    let rendered = crate::report::render(registry, &files, Show::Suggestions, None);
    print!("{summary}{}", rendered.text);
    Ok(ExitCode::SUCCESS)
}

/// The files that these arguments name, by path from the project's root, and whether any names a
/// file itself. A folder stands for the source in it, without the folders in `ignore`, as
/// `check` would take it.
fn named_paths(
    project: &Project,
    cwd: &Path,
    named: &[String],
) -> Result<(Vec<String>, bool), String> {
    assert!(cwd.is_absolute(), "each is found from there");
    let mut paths = Vec::new();
    let mut names_a_file = false;
    for path in named {
        let absolute = cwd
            .join(path)
            .canonicalize()
            .map_err(|error| format!("{path}: {error}"))?;
        let relative = project
            .relative(&absolute)
            .ok_or_else(|| format!("{path}: outside the project"))?;
        if absolute.is_dir() {
            paths.extend(project.sources(&[relative])?);
        } else {
            names_a_file = true;
            paths.push(relative);
        }
    }
    paths.sort();
    paths.dedup();
    assert!(!names_a_file || !paths.is_empty());
    Ok((paths, names_a_file))
}

/// What each target is built with, for sharing them out: its package, or for Zig, where every
/// mutant is in one build anyway, its file.
fn units(language: Language, build_root: &Path, targets: &[Target]) -> Result<Vec<String>, String> {
    assert!(build_root.is_absolute(), "cargo runs in other folders");
    let workspace = match language {
        Language::Zig => None,
        Language::Rust => Some(languages::rust::cargo::workspace(build_root)?),
    };
    let units = targets.iter().map(|target| {
        let path = build_root.join(&target.path);
        let package = workspace.as_ref().and_then(|found| found.owner(&path));
        package.map_or_else(|| target.path.clone(), |package| package.name.clone())
    });
    let units: Vec<String> = units.collect();
    assert_eq!(units.len(), targets.len());
    Ok(units)
}

fn parse(arguments: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut rest = arguments.iter();
    for _ in 0..arguments.len() {
        let Some(argument) = rest.next() else {
            break;
        };
        match argument.as_str() {
            "--changed" => options.changed = Some("HEAD".to_owned()),
            flag if flag.starts_with("--changed=") => {
                options.changed = Some(flag["--changed=".len()..].to_owned());
            }
            "--workers" => {
                let count = rest
                    .next()
                    .and_then(|count| count.parse::<usize>().ok())
                    .filter(|&count| count > 0);
                options.workers = Some(count.ok_or("--workers needs a number above 0")?);
            }
            "--seed" => {
                let seed = rest.next().and_then(|seed| parse_seed(seed));
                options.seed = Some(seed.ok_or("--seed needs a number, decimal or 0x hex")?);
            }
            "--shard" => {
                let shard = rest.next().and_then(|text| shard::parse(text));
                options.shard = Some(shard.ok_or("--shard needs a share, such as 2/8")?);
            }
            "--merge" => options.merges = true,
            flag if flag.starts_with('-') => {
                return Err(format!("mutate: unknown option `{flag}`"));
            }
            path => options.paths.push(path.to_owned()),
        }
    }
    if options.merges && options.paths.is_empty() {
        return Err(USAGE.to_owned());
    }
    Ok(options)
}

/// A seed as `--seed` and the reports write it: decimal, or hex after `0x`.
fn parse_seed(text: &str) -> Option<u32> {
    match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// The two seeds a run's tests get: the second far from the first, since a test can count up
/// from its seed.
fn seeds_from(seed: u32) -> [u32; 2] {
    [seed, seed ^ 0x5555_5555]
}

pub fn default_workers() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    workers_for((cores * 2 / 3).max(1), memory_bytes())
}

/// As many of the `wanted` workers as this much memory is enough for, and at least one.
fn workers_for(wanted: usize, memory: Option<u64>) -> usize {
    assert!(wanted > 0, "something runs the tests");
    let Some(memory) = memory else {
        return wanted.min(WORKERS_UNMEASURED_MAX);
    };
    let fitting = usize::try_from(memory / WORKER_BYTES);
    let fitting = fitting.expect("even 32 bits count this many times 4 GiB");
    let workers = fitting.clamp(1, WORKERS_DEFAULT_MAX).min(wanted);
    assert!(workers > 0, "or nothing would run");
    workers
}

/// The machine's memory, from Linux's `/proc/meminfo` or macOS's `sysctl`. None elsewhere.
fn memory_bytes() -> Option<u64> {
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        let total = text
            .lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))?;
        let kilobytes: u64 = total.split_whitespace().next()?.parse().ok()?;
        assert!(kilobytes > 0, "the system runs in some");
        return kilobytes.checked_mul(1024);
    }
    let mut command = Command::new("sysctl");
    let output = crate::process::output(command.args(["-n", "hw.memsize"])).ok()?;
    let bytes = String::from_utf8_lossy(&output.stdout).trim().parse().ok();
    assert!(bytes != Some(0), "the system runs in some");
    bytes
}

/// The changed files to mutate when none is named: those outside the folders in `ignore`.
pub fn changed_paths(
    project: &Project,
    changed: &std::collections::BTreeMap<String, ChangedLines>,
) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    for path in changed.keys() {
        if !project.is_ignored(path)? {
            paths.push(path.clone());
        }
    }
    assert!(paths.len() <= changed.len(), "paths are only left out");
    Ok(paths)
}

/// The files to mutate, and their mutants. With `changed`, only mutants in functions that
/// changed (or on changed lines outside functions) are kept; a new file keeps every one.
/// Paths are project-relative on the way in, build-root-relative on the way out.
pub fn targets(
    project: &Project,
    build_root: &Path,
    language: Language,
    paths: &[String],
    changed: Option<&std::collections::BTreeMap<String, ChangedLines>>,
) -> Result<Vec<Target>, String> {
    let skipped = skipped_calls(language, build_root)?;
    let mut targets = Vec::new();
    for path in paths {
        // Only the build's own language: its tests can't notice changes to other files.
        if languages::detect(path) != Some(language) {
            continue;
        }
        let absolute = project.root.join(path);
        let Ok(relative) = absolute.strip_prefix(build_root) else {
            continue; // Another build's file: its tests are elsewhere.
        };
        let Ok(text) = std::fs::read_to_string(&absolute) else {
            continue; // Deleted since the base.
        };
        let mut mutants = languages::mutants(language, path, &text);
        mutants.retain(|mutant| {
            mutant.kind != Kind::Statement
                || !languages::callee(language, &mutant.original)
                    .is_some_and(|callee| skipped.iter().any(|name| is_call_to(&callee, name)))
        });
        if let Some(lines) = changed.and_then(|changed| changed.get(path)) {
            mutants.retain(|mutant| touches_change(mutant, lines));
        }
        let relative = relative
            .iter()
            .filter_map(|part| part.to_str())
            .collect::<Vec<_>>()
            .join("/");
        targets.push(Target {
            path: relative,
            text,
            mutants,
        });
    }
    Ok(targets)
}

/// The calls that aren't taken out: the defaults, unless `[mutate] skip_calls_defaults =
/// false`, and those in `[mutate] skip_calls`.
fn skipped_calls(language: Language, build_root: &Path) -> Result<Vec<String>, String> {
    let wrong =
        |name: &str, what: &str| format!("{}: `[mutate] {name}` must be {what}", config::FILE);
    let defaults = match config::nearest(build_root, "mutate", "skip_calls_defaults")? {
        None => true,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| wrong("skip_calls_defaults", "true or false"))?,
    };
    let mut names: Vec<String> = if defaults {
        languages::skipped_calls(language)
            .iter()
            .map(|&name| name.to_owned())
            .collect()
    } else {
        Vec::new()
    };
    if let Some(value) = config::nearest(build_root, "mutate", "skip_calls")? {
        let listed: Option<Vec<String>> = value.as_array().and_then(|entries| {
            entries
                .iter()
                .map(|name| name.as_str().map(str::to_owned))
                .collect()
        });
        names.extend(listed.ok_or_else(|| wrong("skip_calls", "a list of names"))?);
    }
    Ok(names)
}

/// Whether a call to `callee`, such as `std.log.debug`, is one that `name` names: by its last
/// part when `name` has no dot, and by its last parts when it has, as `log.debug` does.
fn is_call_to(callee: &str, name: &str) -> bool {
    if name.contains('.') {
        callee == name || callee.ends_with(&format!(".{name}"))
    } else {
        callee.rsplit('.').next() == Some(name)
    }
}

/// A mutant counts as changed code when its function overlaps a changed line, or, outside
/// any function, when its own line changed.
fn touches_change(mutant: &Mutant, lines: &ChangedLines) -> bool {
    if lines.new_file {
        return true;
    }
    let (first, last) = mutant.function.unwrap_or((mutant.line, mutant.line));
    lines
        .ranges
        .iter()
        .any(|&(start, end)| first <= end && start <= last)
}

/// By file and mutant: what became of each, or None for those still to run.
type Results = Vec<Vec<Option<Verdict>>>;

/// What an engine did with the targets it was given.
struct Tested {
    /// The same files in the same order, with the mutants that were tried.
    targets: Vec<Target>,
    results: Results,
}

/// What each engine is asked to do.
struct Request<'a> {
    build_root: &'a Path,
    targets: &'a [Target],
    workers: usize,
    /// Whether files that only tests use are mutated too.
    keeps_tests: bool,
    seed: Option<u32>,
}

/// Runs every mutant of every target, and tallies the outcomes per file.
pub fn run(
    language: Language,
    build_root: &Path,
    given: &[Target],
    workers: usize,
    keeps_tests: bool,
    seed: Option<u32>,
) -> Result<Vec<Tally>, String> {
    let mut tallies: Vec<Tally> = given
        .iter()
        .map(|target| Tally {
            path: target.path.clone(),
            ..Tally::default()
        })
        .collect();
    if given.iter().all(|target| target.mutants.is_empty()) {
        return Ok(tallies);
    }
    let lock = lock(build_root)?
        .ok_or_else(|| format!("another mutation run is using {}", build_root.display()))?;
    crate::process::lower_priority();
    let home = home(language, build_root)?;
    if home.join(WORK_ROOT).is_dir() {
        stop_in_copies(&home);
    }
    remove_copies(&home);
    progress::copies_in(Some(home.join(WORK_ROOT)));
    let request = Request {
        build_root,
        targets: given,
        workers,
        keeps_tests,
        seed,
    };
    let tested = match language {
        Language::Zig => zig::run(&request, &mut tallies)?,
        Language::Rust => rust::run(&request)?,
    };
    assert_eq!(tested.results.len(), given.len());
    count(&mut tallies, &tested);
    remove_copies(&home);
    progress::copies_in(None);
    drop(lock);
    Ok(tallies)
}

/// Adds each mutant to the tally of its file.
fn count(tallies: &mut [Tally], tested: &Tested) {
    assert_eq!(tested.targets.len(), tallies.len());
    assert_eq!(tested.results.len(), tallies.len());
    for (file, verdicts) in tested.results.iter().enumerate() {
        let tally = &mut tallies[file];
        for (mutant, verdict) in verdicts.iter().enumerate() {
            let mutant = tested.targets[file].mutants[mutant].clone();
            let verdict = verdict
                .as_ref()
                .expect("every mutant has a verdict once the run ends");
            tally.seeds.extend(verdict.seed);
            match verdict.outcome {
                Outcome::Caught | Outcome::TimedOut => {
                    tally.caught += 1;
                    if verdict.outcome == Outcome::TimedOut {
                        tally.timed_out += 1;
                    }
                    if let (true, Some(second)) = (verdict.by_chance, verdict.seed) {
                        tally.by_chance.push((mutant.clone(), second));
                    }
                    tally.caught_mutants.push(mutant);
                }
                Outcome::NoCompile => tally.no_compile += 1,
                Outcome::Survived => tally.survivors.push(mutant),
                Outcome::NoCoverage => tally.no_coverage.push(mutant),
            }
        }
    }
}

/// Where results go as they come: the kept ones, the log, and the progress.
struct Recorder<'a> {
    saved: &'a Saved,
    log: Option<Mutex<std::fs::File>>,
}

impl Recorder<'_> {
    fn new<'a>(build_root: &Path, saved: &'a Saved) -> Recorder<'a> {
        let path = build_root.join(RESULTS_LOG);
        let parent = path.parent().expect("the log is in a folder");
        let log = std::fs::create_dir_all(parent).and_then(|()| std::fs::File::create(&path));
        if let Err(error) = &log {
            eprintln!("guardian: {}: {error}", path.display());
        }
        Recorder {
            saved,
            log: log.ok().map(Mutex::new),
        }
    }

    /// A final result, just found.
    fn found(&self, target: &Target, mutant: &Mutant, verdict: &Verdict) {
        self.saved.put(&target.path, mutant, verdict);
        self.note(target, mutant, verdict, false);
    }

    /// One kept from an earlier run.
    fn reused(&self, target: &Target, mutant: &Mutant, verdict: &Verdict) {
        self.note(target, mutant, verdict, true);
    }

    fn note(&self, target: &Target, mutant: &Mutant, verdict: &Verdict, is_reused: bool) {
        let shown = format!("{}:{}: {}", target.path, mutant.line, describe(mutant));
        if let Some(log) = &self.log {
            let by = verdict.by.as_deref().unwrap_or("-");
            let kept = if is_reused { " (kept)" } else { "" };
            let seed = verdict
                .seed
                .map_or_else(String::new, |seed| format!(" seed {seed:#x}"));
            let chance = if verdict.by_chance { " by chance" } else { "" };
            let line = format!(
                "{}:{}:{}: {}: {}{chance} by {by}{seed}{kept}\n",
                target.path,
                mutant.line,
                mutant.column,
                describe(mutant),
                label(verdict.outcome)
            );
            let mut log = log.lock().expect("no writer panics while it holds the log");
            if let Err(error) = log.write_all(line.as_bytes()) {
                eprintln!("guardian: {RESULTS_LOG}: {error}");
            }
        }
        let kind = match verdict.outcome {
            Outcome::Caught => progress::Kind::Caught,
            Outcome::Survived | Outcome::NoCoverage => progress::Kind::Survived,
            Outcome::NoCompile => progress::Kind::NoCompile,
            Outcome::TimedOut => progress::Kind::TimedOut,
        };
        progress::result(kind, &shown, is_reused);
    }
}

/// The folder whose `WORK_ROOT` this language's copies go in: Rust's can be on another disk.
fn home(language: Language, build_root: &Path) -> Result<PathBuf, String> {
    assert!(build_root.is_absolute(), "copies are named in full");
    match language {
        Language::Zig => Ok(build_root.to_path_buf()),
        Language::Rust => languages::rust::cargo::mutation_home(build_root),
    }
}

/// The lock on `WORK_ROOT`, or None when another run holds it.
fn lock(build_root: &Path) -> Result<Option<std::fs::File>, String> {
    let path = build_root.join(LOCK);
    let failed = |error: std::io::Error| format!("{}: {error}", path.display());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    let file = std::fs::File::create(&path).map_err(failed)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(failed(error)),
    }
}

/// Removes the copies of a run that was killed before it could. Cheap when there are none, so
/// the hooks call it.
pub fn remove_leftovers(build_root: &Path) {
    crate::process::stop_leftovers(&Project::containing(build_root).root);
    let homes = Language::ALL.map(|language| home(language, build_root));
    for home in homes.into_iter().flatten() {
        if !home.join(WORK_ROOT).is_dir() {
            continue;
        }
        // Without the lock, a run may be using them; the next call tries again.
        if let Ok(Some(_lock)) = lock(build_root) {
            stop_in_copies(&home);
            remove_copies(&home);
        }
    }
}

/// Stops what still builds or tests in copies that no run holds. Their cache is inside
/// `WORK_ROOT`, where only guardian puts one, so whoever has it in the environment is guardian's.
fn stop_in_copies(build_root: &Path) {
    let cache = build_root.join(WORK_ROOT).join("");
    let variables = Language::ALL
        .into_iter()
        .flat_map(|language| languages::cache_environment(language, &cache));
    for (name, place) in variables {
        let killed = crate::process::kill_marked(&format!(" {name}={}", place.display()));
        if killed > 0 {
            eprintln!("guardian: stopped {killed} process(es) that a killed run left behind");
        }
    }
}

/// Whether the files under `directory` add up to more than `bytes`.
fn is_larger(directory: &Path, bytes: u64) -> bool {
    let mut pending = vec![directory.to_path_buf()];
    let mut total = 0;
    for _ in 0..COPY_FILES_MAX {
        let Some(path) = pending.pop() else {
            return false;
        };
        for entry in std::fs::read_dir(&path).into_iter().flatten().flatten() {
            // A file removed while it is counted takes no space.
            let Ok(found) = entry.metadata() else {
                continue;
            };
            if found.is_dir() {
                pending.push(entry.path());
            } else {
                total += found.len();
            }
        }
        if total > bytes {
            return true;
        }
    }
    true // Too many folders to count.
}

/// The change, as `a` -> `b`, or what was taken out.
fn describe(mutant: &Mutant) -> String {
    match mutant.kind {
        Kind::DefaultReturn => {
            // What is left once the parameters are discarded.
            let value: Vec<&str> = mutant
                .replacement
                .split_terminator(';')
                .map(str::trim)
                .filter(|statement| !statement.is_empty() && !statement.starts_with("_ ="))
                .collect();
            let value = match value.as_slice() {
                // Rust's are whole blocks.
                [block] if block.starts_with('{') => (*block).to_owned(),
                [] => "{}".to_owned(),
                statements => format!("{};", statements.join("; ")),
            };
            format!("body of `{}` -> `{value}`", mutant.owner)
        }
        Kind::Unreachable | Kind::Errdefer | Kind::RangeEnd => {
            let original = mutant.original.lines().next().unwrap_or_default().trim();
            let more = if mutant.original.contains('\n') {
                " ..."
            } else {
                ""
            };
            format!("`{original}{more}` -> `{}`", mutant.replacement)
        }
        Kind::Comparison
        | Kind::Equality
        | Kind::Logic
        | Kind::Arithmetic
        | Kind::Constant
        | Kind::Negation
        | Kind::Condition
        | Kind::Statement
        | Kind::Boundary
        | Kind::Prong => {
            if mutant.replacement.is_empty() {
                format!("`{}` taken out", mutant.original)
            } else {
                format!("`{}` -> `{}`", mutant.original, mutant.replacement)
            }
        }
    }
}

fn label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Caught => "caught",
        Outcome::Survived => "SURVIVED",
        Outcome::NoCompile => "did not compile",
        Outcome::TimedOut => "caught (timed out)",
        Outcome::NoCoverage => "SURVIVED (no test calls its function)",
    }
}

/// The test command for mutation testing that the nearest `guardian.toml` names, as
/// `[mutate] test = ["zig", "build", "unit"]`. A project whose usual test step also lints or
/// checks formatting names one that only runs the tests: those checks would see mutants. Rust's
/// is under `[mutate.rust]`.
pub fn configured_command(
    language: Language,
    build_root: &Path,
) -> Result<Option<Vec<String>>, String> {
    config::test_command(language, build_root, "mutate")
}

/// Runs the tests with a time limit, and `variable` set if given. Standard error goes to
/// `errors`, not a pipe, so a chatty test can't fill the pipe and stall while nobody reads it.
/// Returns the outcome and what the tests wrote there.
fn run_tests(
    language: Language,
    copy: &Path,
    command: &[String],
    timeout: Duration,
    variable: Option<(&str, &str)>,
    errors: &Path,
) -> (Outcome, String) {
    let mut process = Command::new(&command[0]);
    process.args(&command[1..]).envs(variable).current_dir(copy);
    run_command(language, copy, &mut process, timeout, errors)
}

/// Runs a command that builds in the copy's own cache, with a time limit.
fn run_command(
    language: Language,
    copy: &Path,
    process: &mut Command,
    timeout: Duration,
    errors: &Path,
) -> (Outcome, String) {
    process.envs(languages::copy_environment(language, copy));
    run_timed(language, process, timeout, errors)
}

fn run_timed(
    language: Language,
    process: &mut Command,
    timeout: Duration,
    errors: &Path,
) -> (Outcome, String) {
    let Ok(stderr_file) = std::fs::File::create(errors) else {
        return (Outcome::NoCompile, String::new());
    };
    process
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_file);
    let Ok(mut child) = crate::process::spawn(process) else {
        return (Outcome::NoCompile, String::new());
    };
    let started = Instant::now();
    let status = loop_until_exit(&mut child, started, timeout);
    let Some(status) = status else {
        crate::process::kill_group(&mut child);
        return (Outcome::TimedOut, String::new());
    };
    let output = match crate::read::output(errors) {
        Ok(output) => output,
        // As above: with no output, a failure can't be told from code that doesn't compile.
        Err(error) => return (Outcome::NoCompile, error),
    };
    let outcome = if status.success() {
        Outcome::Survived
    } else if languages::is_compile_error(language, &output) {
        Outcome::NoCompile
    } else {
        Outcome::Caught
    };
    (outcome, output)
}

/// Waits for the child to exit, up to `timeout`. None when it ran out of time.
fn loop_until_exit(
    child: &mut std::process::Child,
    started: Instant,
    timeout: Duration,
) -> Option<std::process::ExitStatus> {
    let polls = timeout.as_millis() / POLL_INTERVAL.as_millis() + 1;
    for _ in 0..polls {
        match crate::process::poll(child) {
            Ok(Some(status)) => return Some(status),
            Ok(None) if started.elapsed() < timeout => std::thread::sleep(POLL_INTERVAL),
            Ok(None) | Err(_) => return None,
        }
    }
    None
}

/// What a worker's copy is made from.
struct CopySource<'a> {
    /// The folder that is copied.
    root: &'a Path,
    /// Where the copies go: `WORK_ROOT`, in the build root.
    work: &'a Path,
    /// The build cache that each copy's starts as a clone of, if it gets one.
    cache: Option<&'a Path>,
    /// Folders that aren't copied, besides those that only hold build outputs.
    skipped: &'a [PathBuf],
}

/// A copy of the build root for each name, without build outputs, caches or `.git`, each
/// with a clone of the build cache.
fn make_copies(
    language: Language,
    build_root: &Path,
    names: &[&str],
) -> Result<Vec<PathBuf>, String> {
    // A cache the project keeps inside the build root under a name of its own isn't copied.
    // Canonical, as `build_root` is, so a cache named through a symlink still matches.
    let skipped: Vec<PathBuf> = languages::cache_directories(language, build_root)
        .into_iter()
        .map(|cache| crate::read::canonical(&cache))
        .collect();
    let source = CopySource {
        root: build_root,
        work: &build_root.join(WORK_ROOT),
        cache: Some(&build_root.join(CACHE)),
        skipped: &skipped,
    };
    copies_from(language, &source, names)
}

/// A copy for each name, without build outputs, caches or `.git`.
fn copies_from(
    language: Language,
    source: &CopySource<'_>,
    names: &[&str],
) -> Result<Vec<PathBuf>, String> {
    assert!(source.work.ends_with(WORK_ROOT), "only guardian's folder");
    let files = source_files(source.root, source.skipped)?;
    let is_in_git = git::run(source.root, &["rev-parse", "--is-inside-work-tree"]).is_ok();
    let mut copies = Vec::with_capacity(names.len());
    for name in names {
        let copy = source.work.join(name);
        for relative in &files {
            let (from, target) = (source.root.join(relative), copy.join(relative));
            let parent = target.parent().expect("a copied file is inside the copy");
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("{}: {error}", parent.display()))?;
            std::fs::copy(&from, &target)
                .map_err(|error| format!("{}: {error}", target.display()))?;
            keep_time(&from, &target);
        }
        if is_in_git {
            give_git(&copy);
        }
        if let Some(cache) = source.cache {
            clone_cache(cache, &languages::copy_cache(language, &copy));
        }
        link_outside(language, source, &copy)?;
        copies.push(copy);
    }
    assert_eq!(copies.len(), names.len());
    Ok(copies)
}

/// Gives a copy a git repository of its own, with its files added. The copies are inside
/// `.guardian/`, which projects ignore, so without one git lists no files there: a test that
/// asks git for the project's files, such as a lint test that runs `git ls-files`, fails in
/// every copy, and the combined build gives way to running each mutant on its own. The copy's
/// `.gitignore` is copied too, so git leaves out there what it leaves out in the project.
/// Where git fails, the copy is as it was without it.
fn give_git(copy: &Path) {
    let given =
        git::run(copy, &["init", "--quiet"]).and_then(|_| git::run(copy, &["add", "--all"]));
    if let Err(error) = given {
        eprintln!("guardian: {}: {error}", copy.display());
    }
}

/// Gives a copied file the time of the one it stands for: cargo builds what is newer than its
/// last build.
fn keep_time(from: &Path, to: &Path) {
    let time = std::fs::metadata(from).and_then(|found| found.modified());
    let kept = time.and_then(|time| std::fs::File::open(to)?.set_modified(time));
    if let Err(error) = kept {
        eprintln!("guardian: {}: {error}", to.display());
    }
}

/// Links each dependency the build names by a path outside it, such as `../lib`, where that
/// path leads from the copy, which is deeper in the tree than the build root.
fn link_outside(language: Language, source: &CopySource<'_>, copy: &Path) -> Result<(), String> {
    for path in languages::outside_dependencies(language, source.root) {
        let Ok(real) = source.root.join(&path).canonicalize() else {
            continue; // The build fails the same way in the project.
        };
        let mut link = copy.to_path_buf();
        for part in Path::new(&path).components() {
            match part {
                std::path::Component::ParentDir => {
                    link.pop();
                }
                std::path::Component::Normal(name) => link.push(name),
                std::path::Component::CurDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_) => {}
            }
        }
        if link.exists() || !link.starts_with(source.work) {
            continue;
        }
        if let Some(parent) = link.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("{}: {error}", parent.display()))?;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link)
            .map_err(|error| format!("{}: {error}", link.display()))?;
    }
    Ok(())
}

/// Gives a worker's copy the warm build cache, so its first test run compiles only what the
/// mutant changed. A copy-on-write clone (APFS, Btrfs, XFS) is near instant and takes no
/// space. Where cloning fails, the worker builds cold, which is slower but no less correct.
pub fn clone_cache(source: &Path, target: &Path) {
    if !source.is_dir() {
        return;
    }
    let mut command = Command::new("cp");
    if cfg!(target_os = "macos") {
        command.arg("-cR");
    } else {
        command.args(["-R", "--reflink=auto"]);
    }
    let cloned = crate::process::output(command.arg(source).arg(target));
    if !cloned.is_ok_and(|output| output.status.success()) {
        eprintln!(
            "guardian: couldn't clone {}; that worker builds cold",
            source.display()
        );
    }
}

/// The files to copy under `build_root`: everything but generated folders and `skipped`.
fn source_files(build_root: &Path, skipped: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut pending = vec![PathBuf::new()];
    let mut files = Vec::new();
    for _ in 0..COPY_FILES_MAX {
        let Some(relative) = pending.pop() else {
            return Ok(files);
        };
        let entries = std::fs::read_dir(build_root.join(&relative))
            .map_err(|error| format!("{}: {error}", relative.display()))?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            if languages::is_build_output(&build_root.join(&relative), &name) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && skipped.iter().any(|cache| *cache == entry.path()) {
                continue;
            }
            if kind.is_dir() {
                pending.push(relative.join(&name));
            } else if kind.is_file() {
                files.push(relative.join(&name));
            }
        }
    }
    Err(format!(
        "more than {COPY_FILES_MAX} entries under {}",
        build_root.display()
    ))
}

fn remove_copies(build_root: &Path) {
    remove_directory(&build_root.join(WORK_ROOT));
}

/// Removes a folder, again if something was still writing to it.
pub fn remove_directory(directory: &Path) {
    let mut failed = None;
    for _ in 0..REMOVES_MAX {
        match std::fs::remove_dir_all(directory) {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => failed = Some(error),
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    if let Some(error) = failed {
        eprintln!("guardian: couldn't remove {}: {error}", directory.display());
    }
}

/// A summary line per file, and each survivor as an S15 finding at its project path. Survivors
/// the project's accepted list names aren't reported; an entry whose mutant is now caught is.
pub fn summarize(
    project: &Project,
    build_root: &Path,
    targets: &[Target],
    tallies: &[Tally],
) -> Result<(String, Vec<FileFindings>), String> {
    let accepted = accepted::Accepted::load(&project.root)?;
    let mut summary = String::new();
    let mut files = Vec::new();
    for (tally, target) in tallies.iter().zip(targets) {
        let path = project
            .relative(&build_root.join(&tally.path))
            .unwrap_or_else(|| tally.path.clone());
        let key = |mutant: &Mutant| accepted::key(&path, &target.text, mutant);
        let (kept, survivors): (Vec<&Mutant>, Vec<&Mutant>) = tally
            .survivors
            .iter()
            .partition(|&mutant| accepted.holds(&key(mutant)));
        let compiled = tally.caught + tally.survivors.len() + tally.no_coverage.len();
        append(
            &mut summary,
            format_args!("mutate {path}: {} of {compiled} caught", tally.caught),
        );
        if let Some(score) = tally.score(kept.len()) {
            append(&mut summary, format_args!(", score {score:.0}%"));
        }
        if tally.timed_out > 0 {
            append(
                &mut summary,
                format_args!("; {} timed out", tally.timed_out),
            );
        }
        if !tally.by_chance.is_empty() {
            append(
                &mut summary,
                format_args!("; {} caught by chance", tally.by_chance.len()),
            );
        }
        if !tally.no_coverage.is_empty() {
            append(
                &mut summary,
                format_args!("; {} in functions no test calls", tally.no_coverage.len()),
            );
        }
        if !kept.is_empty() {
            append(&mut summary, format_args!("; {} accepted", kept.len()));
        }
        if tally.no_compile > 0 {
            append(
                &mut summary,
                format_args!("; {} did not compile", tally.no_compile),
            );
        }
        if tally.left_out > 0 {
            append(
                &mut summary,
                format_args!("; {} left out: wouldn't compile", tally.left_out),
            );
        }
        if tally.skipped_static > 0 {
            append(
                &mut summary,
                format_args!(
                    "; {} left out: outside the combined build (`[mutate] static`)",
                    tally.skipped_static
                ),
            );
        } else if tally.alone_static > 0 {
            append(
                &mut summary,
                format_args!(
                    "; {} outside the combined build, each built alone \
                     (`[mutate] static = \"skip\"` leaves them out)",
                    tally.alone_static
                ),
            );
        }
        if !tally.seeds.is_empty() {
            let seeds: Vec<String> = tally
                .seeds
                .iter()
                .map(|seed| format!("{seed:#x}"))
                .collect();
            append(&mut summary, format_args!("; seeds {}", seeds.join(", ")));
        }
        summary.push('\n');
        for mutant in &tally.caught_mutants {
            let entry = key(mutant);
            if accepted.holds(&entry) {
                append(
                    &mut summary,
                    format_args!(
                        "  now caught, so take it out of {}: {entry}\n",
                        accepted::FILE
                    ),
                );
            }
        }
        let findings = survivors
            .iter()
            .map(|mutant| {
                let message = format!(
                    "{} survived: {}. If no test can notice it, add `{}` to {} with the reason",
                    describe(mutant),
                    mutant.kind.hint(),
                    key(mutant),
                    accepted::FILE
                );
                Finding::at("S15", mutant.line, mutant.column, message)
            })
            .chain(tally.by_chance.iter().map(|(mutant, seed)| {
                let message = format!(
                    "{} was caught only by the second seed ({seed:#x}): the test's random \
                     inputs rarely reach this line, so another run may miss it. Test the \
                     case directly; `guardian mutate --seed {:#x}` replays it",
                    describe(mutant),
                    seed ^ 0x5555_5555
                );
                Finding::at("S15", mutant.line, mutant.column, message)
            }))
            .chain(uncovered(&tally.no_coverage))
            .collect();
        files.push(FileFindings {
            unfollowed: Vec::new(),
            path,
            findings,
            notes: Vec::new(),
            unparsed: None,
        });
    }
    Ok((summary, files))
}

/// One S15 finding per function that no test calls, however many of its mutants survived:
/// Stryker's "no coverage", which needs a test, not a sharper one.
fn uncovered(mutants: &[Mutant]) -> impl Iterator<Item = Finding> + '_ {
    let mut by_function: BTreeMap<(usize, &str), Vec<&Mutant>> = BTreeMap::new();
    for mutant in mutants {
        let first = mutant.function.map_or(mutant.line, |(first, _)| first);
        by_function
            .entry((first, mutant.owner.as_str()))
            .or_default()
            .push(mutant);
    }
    by_function.into_iter().map(|((line, owner), found)| {
        let message = format!(
            "no test calls `{owner}`, so none of its {} mutant(s) can be caught; test it",
            found.len()
        );
        let mut finding = Finding::at("S15", line, 1, message);
        if let Some((_, last)) = found[0].function {
            finding.line_last = last;
        }
        finding
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each verdict goes to its own count, and a hang counts as caught too.
    #[test]
    fn verdicts_are_counted_by_outcome() {
        let text = "fn f(a: u8) -> u8 { a + 2 + a + 2 + a }\n";
        let mutants = languages::mutants(Language::Rust, "src/a.rs", text);
        assert_eq!(mutants.len(), 4);
        let outcomes = [
            Outcome::Caught,
            Outcome::TimedOut,
            Outcome::NoCompile,
            Outcome::Survived,
        ];
        let tested = Tested {
            targets: vec![Target {
                path: "src/a.rs".to_owned(),
                text: text.to_owned(),
                mutants,
            }],
            results: vec![outcomes.map(|one| Some(Verdict::of(one))).to_vec()],
        };
        let mut tallies = [Tally::default()];
        count(&mut tallies, &tested);
        let [tally] = tallies;
        assert_eq!((tally.caught, tally.timed_out), (2, 1));
        assert_eq!((tally.no_compile, tally.survivors.len()), (1, 1));
    }

    #[test]
    fn more_workers_need_more_memory() {
        assert_eq!(workers_for(10, None), 8, "a machine that doesn't say");
        assert_eq!(workers_for(2, None), 2);
        assert_eq!(workers_for(8, Some(16 << 30)), 4, "12 cores with 16 GB");
        assert_eq!(
            workers_for(8, Some(2 << 30)),
            1,
            "too little for one still runs one"
        );
        assert_eq!(workers_for(40, Some(48 << 30)), 12);
        assert_eq!(workers_for(40, Some(512 << 30)), WORKERS_DEFAULT_MAX);
        assert_eq!(workers_for(10, Some(512 << 30)), 10);
        assert!(memory_bytes().is_none_or(|bytes| bytes > 1 << 20));
    }

    #[test]
    fn shares_and_merges_are_options() {
        let read = |arguments: &[&str]| {
            let arguments: Vec<String> = arguments.iter().map(|&one| one.to_owned()).collect();
            parse(&arguments)
        };
        let shared = read(&["src", "--shard", "2/3"]).expect("it is a share");
        assert_eq!(shared.shard, shard::parse("2/3"));
        assert!(!shared.merges);
        assert!(read(&["--merge", "a.txt"]).is_ok_and(|options| options.merges));
        assert!(read(&["--merge"]).is_err());
        assert!(read(&["--shard", "4/3"]).is_err());
    }

    /// A folder stands for its source files, but not for those in `ignore`.
    #[test]
    fn a_folder_names_its_files() {
        let dir = crate::testing::TempDir::new("mutate-named");
        dir.write("guardian.toml", "ignore = [\"src/made\"]\n");
        for path in ["src/a.zig", "src/made/b.zig", "c.zig"] {
            dir.write(path, "");
        }
        let root = dir.path().canonicalize().expect("it was just made");
        let project = Project::containing(&root);
        let named = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(|&one| one.to_owned()).collect();
            named_paths(&project, &root, &names)
        };
        let folder = (vec!["src/a.zig".to_owned()], false);
        assert_eq!(named(&["src"]), Ok(folder));
        let file = (vec!["src/made/b.zig".to_owned()], true);
        assert_eq!(named(&["src/made/b.zig"]), Ok(file));
        assert!(named(&["none"]).is_err());
    }

    /// cargo builds what is newer than its last build, so a copy has its source's time.
    #[test]
    fn a_copy_keeps_its_time() {
        let dir = crate::testing::TempDir::new("keep-time");
        dir.write("a", "");
        dir.write("b", "");
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let file = std::fs::File::open(&a).expect("it is there");
        file.set_modified(old).expect("its time can be set");
        keep_time(&a, &b);
        let kept = std::fs::metadata(&b).and_then(|found| found.modified());
        assert_eq!(kept.expect("it is there"), old);
    }

    /// A name with a dot matches the end of the call's path; one without, its last part.
    #[test]
    fn calls_are_matched_by_their_last_parts() {
        assert!(is_call_to(
            "list.ensureTotalCapacity",
            "ensureTotalCapacity"
        ));
        assert!(is_call_to("std.log.debug", "log.debug"));
        assert!(is_call_to("log.debug", "log.debug"));
        assert!(!is_call_to("catalog.debug", "log.debug"));
        assert!(!is_call_to("std.log.debugger", "log.debug"));
        assert!(!is_call_to("self.debug", "log.debug"));
    }

    /// Seeds read as the reports write them, and the second is far from the first.
    #[test]
    fn seeds_parse_in_hex_and_decimal() {
        assert_eq!(parse_seed("0x1234"), Some(0x1234));
        assert_eq!(parse_seed("4660"), Some(0x1234));
        assert_eq!(parse_seed("0xnope"), None);
        let [first, second] = seeds_from(0x1234);
        assert_eq!(first, 0x1234);
        assert_eq!(second ^ 0x5555_5555, first);
    }

    /// Survivors in a function no test calls make one finding for the function.
    #[test]
    fn uncalled_functions_are_reported_once() {
        let mutant = |line| Mutant {
            line,
            column: 5,
            start: line,
            end: line + 1,
            original: "+".to_owned(),
            replacement: "-".to_owned(),
            kind: Kind::Arithmetic,
            function: Some((3, 9)),
            owner: "halve".to_owned(),
        };
        let found: Vec<Finding> = uncovered(&[mutant(4), mutant(6), mutant(7)]).collect();
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].line, found[0].line_last), (3, 9));
        assert!(found[0].message.contains("its 3 mutant(s)"), "{found:?}");
    }

    /// The score is detected over valid: what didn't compile and what is accepted don't count.
    #[test]
    fn the_score_counts_only_valid_mutants() {
        let mut tally = Tally {
            caught: 3,
            no_compile: 5,
            ..Tally::default()
        };
        assert_eq!(tally.score(0), Some(100.0));
        tally.survivors = vec![Mutant {
            line: 1,
            column: 1,
            start: 0,
            end: 1,
            original: "<".to_owned(),
            replacement: "<=".to_owned(),
            kind: Kind::Comparison,
            function: None,
            owner: "file".to_owned(),
        }];
        assert_eq!(tally.score(0), Some(75.0));
        assert_eq!(tally.score(1), Some(100.0));
        assert_eq!(Tally::default().score(0), None);
    }

    /// The defaults apply unless turned off, and the project's names are added.
    #[test]
    fn skipped_calls_come_from_the_defaults_and_the_project() {
        let dir = crate::testing::TempDir::new("skip-calls");
        assert_eq!(
            skipped_calls(Language::Zig, dir.path()).map(|names| names.len()),
            Ok(8)
        );
        dir.write(config::FILE, "[mutate]\nskip_calls = [\"prefetch\"]\n");
        let names = skipped_calls(Language::Zig, dir.path()).expect("the list reads");
        assert_eq!(
            (names.len(), names.last().map(String::as_str)),
            (9, Some("prefetch"))
        );
        dir.write(
            config::FILE,
            "[mutate]\nskip_calls = [\"prefetch\"]\nskip_calls_defaults = false\n",
        );
        assert_eq!(
            skipped_calls(Language::Zig, dir.path()),
            Ok(vec!["prefetch".to_owned()])
        );
        dir.write(config::FILE, "[mutate]\nskip_calls = \"prefetch\"\n");
        assert!(skipped_calls(Language::Zig, dir.path()).is_err());
    }

    fn mutant(line: usize, function: Option<(usize, usize)>) -> Mutant {
        Mutant {
            line,
            column: 1,
            start: 0,
            end: 1,
            original: "<".to_owned(),
            replacement: "<=".to_owned(),
            kind: crate::mutate::Kind::Comparison,
            function,
            owner: "f".to_owned(),
        }
    }

    /// Only mutants in a changed function, or on a changed line outside functions, are kept.
    #[test]
    fn only_changed_functions_are_mutated() {
        let lines = ChangedLines {
            new_file: false,
            ranges: vec![(12, 12)],
        };
        assert!(touches_change(&mutant(15, Some((10, 20))), &lines));
        assert!(!touches_change(&mutant(25, Some((22, 30))), &lines));
        assert!(touches_change(&mutant(12, None), &lines));
        assert!(!touches_change(&mutant(13, None), &lines));
        let new_file = ChangedLines {
            new_file: true,
            ranges: Vec::new(),
        };
        assert!(touches_change(&mutant(99, None), &new_file));
    }

    #[test]
    fn options_parse() {
        let arguments = |list: &[&str]| list.iter().map(|&a| a.to_owned()).collect::<Vec<_>>();
        let options = parse(&arguments(&[
            "--changed=main",
            "--workers",
            "3",
            "src/a.zig",
        ]))
        .expect("valid");
        assert_eq!(options.changed.as_deref(), Some("main"));
        assert_eq!(options.workers, Some(3));
        assert_eq!(options.paths, ["src/a.zig"]);
        assert!(parse(&arguments(&["--workers", "0"])).is_err());
        assert!(parse(&arguments(&["--workers"])).is_err());
    }

    /// A cache the project keeps under a name of its own is left out of the copied sources:
    /// it is cloned whole instead.
    #[test]
    fn copies_leave_out_the_build_cache() {
        let dir = crate::testing::TempDir::new("copy-sources");
        dir.write("src/main.zig", "pub fn main() void {}\n");
        dir.write("out/o/ab/main.o", "built");
        dir.write("zig-out/bin/main", "built");
        let skipped = [dir.path().join("out")];
        let mut files = source_files(dir.path(), &skipped).expect("the directory reads");
        files.sort();
        assert_eq!(files, [PathBuf::from("src/main.zig")]);
        let everything = source_files(dir.path(), &[]).expect("the directory reads");
        assert_eq!(everything.len(), 2, "{everything:?}");
    }

    /// A clone holds what the cache held, so a copy starts warm; a missing cache clones
    /// nothing.
    #[test]
    fn clone_cache_copies_the_build() {
        let dir = crate::testing::TempDir::new("clone-cache");
        dir.write("out/o/ab/main.o", "built");
        let clone = dir.path().join("copy/.zig-cache");
        std::fs::create_dir_all(clone.parent().expect("the clone has a parent"))
            .expect("the directory is writable");
        clone_cache(&dir.path().join("out"), &clone);
        let built = std::fs::read_to_string(clone.join("o/ab/main.o"));
        assert_eq!(built.expect("the clone holds the build"), "built");
        let absent = dir.path().join("copy/none");
        clone_cache(&dir.path().join("missing"), &absent);
        assert!(!absent.exists());
    }

    /// A copy inside the project's ignored `.guardian/` gets a repository of its own, so git
    /// lists the same files there as in the project.
    #[test]
    fn copies_list_their_files_in_git() {
        let dir = crate::testing::TempDir::new("copy-git");
        dir.write(".gitignore", "/.guardian/\n/built/\n");
        dir.write("src/main.zig", "pub fn main() void {}\n");
        dir.write("built/a", "");
        dir.git(&["init", "--quiet"]);
        let source = CopySource {
            root: dir.path(),
            work: &dir.path().join(WORK_ROOT),
            cache: None,
            skipped: &[],
        };
        let copies = copies_from(Language::Zig, &source, &["0"]).expect("the copy is made");
        let arguments = ["ls-files", "--cached", "--others", "--exclude-standard"];
        let listed = git::run(&copies[0], &arguments);
        assert_eq!(listed.expect("git runs"), ".gitignore\nsrc/main.zig\n");
    }

    /// The copies of a killed run go, and those of a run still going stay.
    #[test]
    fn leftovers_go_when_no_run_holds_the_lock() {
        let dir = crate::testing::TempDir::new("leftovers");
        dir.write(".guardian/mutate/0/a.zig", "");
        let copies = dir.path().join(WORK_ROOT);
        let held = lock(dir.path()).expect("the directory is writable");
        assert!(held.is_some());
        remove_leftovers(dir.path());
        assert!(copies.is_dir(), "a run is using them");
        drop(held);
        // A process that another test is starting can hold the lock's file for a moment, and
        // then the next call tries again.
        for _ in 0..REMOVES_MAX {
            remove_leftovers(dir.path());
            if !copies.exists() {
                break;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        assert!(!copies.exists());
    }

    #[test]
    fn size_counts_nested_files() {
        let dir = crate::testing::TempDir::new("size");
        dir.write("a", "12345");
        dir.write("b/c", "12345");
        assert!(is_larger(dir.path(), 9));
        assert!(!is_larger(dir.path(), 10));
        assert!(!is_larger(&dir.path().join("missing"), 0));
    }
}
