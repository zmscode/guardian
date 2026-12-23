//! Zig's engine for mutation testing.
//!
//! - Most mutants are compiled into one build and chosen at run time (`combined`), so the
//!   project compiles once, not once per mutant. The rest run one at a time.
//! - The fastest test command that works is used (`zig test src/root.zig` before
//!   `zig build test`).
//! - Test binaries are run directly, not through `zig build`, and only those that could notice
//!   the mutant, quickest first, up to the first that fails (`units`, `direct`).
//!
//! R3 exception: guardian is a short-lived tool. It allocates what each file and command
//! needs, and the operating system takes it all back when it exits.

mod combined;
mod direct;
mod first_pass;
mod probes;
mod session;

use super::saved::{self, Depends, Saved};
use super::{
    CACHE, CACHE_BYTES_MAX, Mutant, Outcome, Recorder, Request, Results, Tally, Target, Tested,
    Verdict, WORK_ROOT, clone_cache, configured_command, default_workers, is_larger, make_copies,
    remove_directory, replace, run_command, run_tests, seeds_from,
};
use crate::config;
use crate::languages;
use crate::languages::zig::units::{self, History, Log, Unit, Units};
use crate::languages::zig::{combine, compiler_version, test_support};
use crate::progress;
use crate::project::Project;
use crate::registry::Language;
use direct::{End, Limits};
use probes::Needed;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// What this engine builds, for the parts of mutation testing that every language shares.
const LANGUAGE: Language = Language::Zig;
/// A worker's cache gains a build of the tests with each mutant, so after this many it
/// starts again from the clone.
const MUTANTS_PER_CACHE: usize = 8;
/// What the project's build has run with `CACHE`, kept inside it.
const HISTORY: &str = ".guardian/cache/guardian-history.txt";
/// The unchanged project's test run, kept for when it fails.
const BASELINE_LOG: &str = ".guardian/steps/mutate-baseline.log";
/// A whole test command this many times slower than the baseline is taken to be a hang the
/// mutant caused, and counts as caught. A test binary by itself has `direct::Limits`.
const TIMEOUT_FACTOR: u32 = 20;
/// The shortest hang timeout: a mutant recompiles, which the baseline run may not have.
const TIMEOUT_MIN: Duration = Duration::from_secs(60);

/// Runs every mutant. Those that can be are compiled into one build first; the rest, and any it
/// didn't catch, run one at a time. `tallies` gets what was left out, by file.
pub fn run(request: &Request<'_>, tallies: &mut [Tally]) -> Result<Tested, String> {
    let &Request {
        build_root,
        targets: given,
        workers,
        keeps_tests,
        seed,
    } = request;
    let files: Vec<String> = given
        .iter()
        .filter(|target| !target.mutants.is_empty())
        .map(|target| target.path.clone())
        .collect();
    clear_useless_cache(build_root);
    progress::phase("running the unchanged tests", 0.0);
    let chosen = choose_command(build_root, &files, seed)?;
    let given = if keeps_tests {
        given.iter().map(Target::copy).collect()
    } else {
        without_tests(build_root, given, &chosen)?
    };
    let owned = narrowed(build_root, given, tallies)?;
    let targets = owned.as_slice();
    // Counted once the files that only tests use, and what can't compile, are left out.
    super::announce(targets);
    let saved = Saved::open(
        build_root,
        &saved::identity(&compiler_version(), &chosen.command)?,
        depends(build_root, &chosen, targets),
    );
    let recorder = Recorder::new(build_root, &saved);
    let mut results = reused(&saved, &recorder, targets);
    let ran = combined::run(
        build_root,
        targets,
        &chosen,
        workers,
        &recorder,
        &mut results,
    );
    let jobs = unanswered(&results);
    if !jobs.is_empty() {
        let alone = Alone {
            build_root,
            chosen: &chosen,
            limits: ran.limits,
            unnoticed: ran.unnoticed,
        };
        for (index, verdict) in alone.run(targets, &jobs, workers, &recorder)? {
            let (file, mutant) = jobs[index];
            results[file][mutant] = Some(verdict);
        }
    }
    Ok(Tested {
        targets: owned,
        results,
    })
}

/// Without its history, a pass in the cache would hide a test binary.
fn clear_useless_cache(build_root: &Path) {
    let cache = build_root.join(CACHE);
    if is_larger(&cache, CACHE_BYTES_MAX) || !build_root.join(HISTORY).is_file() {
        remove_directory(&cache);
    }
}

/// The targets without the mutants that can't compile, or that `skip_static` leaves out. The
/// `tallies` get how many those are.
fn narrowed(
    build_root: &Path,
    mut owned: Vec<Target>,
    tallies: &mut [Tally],
) -> Result<Vec<Target>, String> {
    assert_eq!(owned.len(), tallies.len(), "a tally for each file");
    progress::phase("leaving out mutants that can't compile", 0.0);
    let left_out = first_pass::drop_failing(build_root, &mut owned);
    for (tally, count) in tallies.iter_mut().zip(left_out) {
        tally.left_out = count;
    }
    let skips_static = skips_static(build_root)?;
    for (target, tally) in owned.iter_mut().zip(tallies.iter_mut()) {
        let copyables = combine::copyable(&target.text);
        let is_static =
            |mutant: &Mutant| combine::function_of(&copyables, mutant.start, mutant.end).is_none();
        tally.alone_static = target.mutants.iter().filter(|&m| is_static(m)).count();
        if skips_static {
            target.mutants.retain(|mutant| !is_static(mutant));
            tally.skipped_static = tally.alone_static;
        }
    }
    Ok(owned)
}

/// What a kept result depends on: the files its tests are built from, where the build says.
fn depends(build_root: &Path, chosen: &Chosen, targets: &[Target]) -> Depends {
    match &chosen.units {
        Ok(units) => {
            if let Some(other) = units.others.first() {
                eprintln!(
                    "guardian: the test command also runs `{other}`, so survivors are checked \
                     with the whole command"
                );
            }
            Depends::on(units, targets)
        }
        Err(reason) => {
            eprintln!("guardian: each mutant runs the whole test command: {reason}");
            Depends::Everything(hash_everything(build_root))
        }
    }
}

/// What is known from earlier runs, which the `recorder` keeps for the next.
fn reused(saved: &Saved, recorder: &Recorder<'_>, targets: &[Target]) -> Results {
    let results: Results = targets
        .iter()
        .map(|target| {
            let known = |mutant| saved.get(&target.path, mutant);
            target.mutants.iter().map(known).collect()
        })
        .collect();
    for (target, verdicts) in targets.iter().zip(&results) {
        for (mutant, verdict) in target.mutants.iter().zip(verdicts) {
            if let Some(verdict) = verdict {
                recorder.reused(target, mutant, verdict);
            }
        }
    }
    assert_eq!(results.len(), targets.len(), "verdicts for each file");
    results
}

/// The file and mutant of each that has no verdict yet.
fn unanswered(results: &Results) -> Vec<(usize, usize)> {
    results
        .iter()
        .enumerate()
        .flat_map(|(file, verdicts)| {
            verdicts
                .iter()
                .enumerate()
                .filter(|(_, verdict)| verdict.is_none())
                .map(move |(mutant, _)| (file, mutant))
        })
        .collect()
}

/// The targets with no mutants left in the files that only tests use: a change there tests the
/// tests, not the product. Which files those are needs the build's module roots, which `zig
/// build` names in its compile commands; without them every file is kept.
fn without_tests(
    build_root: &Path,
    targets: &[Target],
    chosen: &Chosen,
) -> Result<Vec<Target>, String> {
    let Ok(units) = &chosen.units else {
        return Ok(targets.iter().map(Target::copy).collect());
    };
    let project = Project::containing(build_root);
    let prefix = project
        .relative(build_root)
        .unwrap_or_else(|| ".".to_owned());
    let files: Vec<(String, String)> = project
        .sources(&[prefix])?
        .iter()
        .filter(|path| languages::detect(path) == Some(LANGUAGE))
        .filter_map(|path| {
            let absolute = project.root.join(path);
            let relative = absolute.strip_prefix(build_root).ok()?;
            let relative = relative.to_string_lossy().replace('\\', "/");
            Some((relative, std::fs::read_to_string(&absolute).ok()?))
        })
        .collect();
    let roots = units.module_roots(build_root);
    let support = test_support(&files, &roots);
    let mut left = Vec::new();
    let kept = targets
        .iter()
        .map(|target| {
            let mut kept = target.copy();
            if support.contains(&target.path) && !target.mutants.is_empty() {
                left.push(target.path.as_str());
                kept.mutants.clear();
            }
            kept
        })
        .collect();
    if !left.is_empty() {
        eprintln!(
            "guardian: only tests use {}, so {} not mutated",
            left.join(", "),
            if left.len() == 1 { "it is" } else { "they are" }
        );
    }
    Ok(kept)
}

/// A hash of every file that could change a result when the tests can only be run whole: the
/// project's, and those of the dependencies beside it.
fn hash_everything(build_root: &Path) -> String {
    let mut hash = units::hash_folder(build_root);
    for path in languages::outside_dependencies(LANGUAGE, build_root) {
        hash.push_str(&units::hash_folder(&build_root.join(path)));
    }
    hash
}

impl Depends {
    /// On the files that each test binary is made from.
    fn on(units: &Units, targets: &[Target]) -> Depends {
        let names = units.units.iter().map(|unit| unit.name.as_str());
        Depends::On {
            by_binary: names
                .filter_map(|name| Some((name.to_owned(), units.hash_named(name)?)))
                .collect(),
            by_file: targets
                .iter()
                .map(|target| (target.path.clone(), units.hash_holding(&target.path)))
                .collect(),
            runs_others: !units.others.is_empty(),
        }
    }
}

/// Mutants that run by themselves, in the plain code.
struct Alone<'a> {
    build_root: &'a Path,
    chosen: &'a Chosen,
    /// How long each test binary may take, for those whose unchanged run was timed.
    limits: BTreeMap<String, Limits>,
    unnoticed: combined::Unnoticed,
}

impl Alone<'_> {
    /// Runs each job by itself, each worker in its own copy: writes the mutant, runs the tests
    /// and puts the file back. Returns each job's place in `jobs` with its verdict.
    fn run(
        &self,
        targets: &[Target],
        jobs: &[(usize, usize)],
        workers: usize,
        recorder: &Recorder<'_>,
    ) -> Result<Vec<(usize, Verdict)>, String> {
        let workers = workers.clamp(1, jobs.len());
        eprintln!(
            "guardian: {} mutant(s) one by one, {workers} worker(s)",
            jobs.len()
        );
        let names: Vec<String> = (0..workers).map(|worker| worker.to_string()).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let copies = make_copies(LANGUAGE, self.build_root, &names)?;
        progress::phase("finding which test binaries use what is left", 0.0);
        let needed = match &self.chosen.units {
            Ok(units) if units.others.is_empty() => {
                probes::needed(self, units, &copies, targets, jobs)
            }
            Ok(_) | Err(_) => vec![Needed::All; jobs.len()],
        };
        let proven = needed.iter().filter(|&needed| *needed == Needed::Proven);
        let proven = proven.count();
        if proven > 0 {
            eprintln!(
                "guardian: {proven} of them survived the combined build and nothing runs them \
                 while compiling, so they aren't compiled again (`[mutate] recheck`)"
            );
        }
        let work = u32::try_from(jobs.len() - proven).map_or(0.0, f64::from);
        progress::later(0.0);
        progress::phase("running the rest one by one", work);
        let next = AtomicUsize::new(0);
        let verdicts = std::thread::scope(|scope| {
            let handles: Vec<_> = copies
                .iter()
                .map(|copy| {
                    scope.spawn(|| {
                        let mut finished: Vec<(usize, Verdict)> = Vec::new();
                        for _ in 0..jobs.len() {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some(&(file, mutant)) = jobs.get(index) else {
                                break;
                            };
                            if !finished.is_empty()
                                && finished.len().is_multiple_of(MUTANTS_PER_CACHE)
                            {
                                let cache = languages::copy_cache(LANGUAGE, copy);
                                remove_directory(&cache);
                                clone_cache(&self.build_root.join(CACHE), &cache);
                            }
                            let target = &targets[file];
                            let mutant = &target.mutants[mutant];
                            let callers = self.unnoticed.get(&jobs[index]);
                            let verdict =
                                self.run_mutant(copy, target, mutant, &needed[index], callers);
                            recorder.found(target, mutant, &verdict);
                            if needed[index] != Needed::Proven {
                                progress::worked(1.0);
                            }
                            finished.push((index, verdict));
                        }
                        finished
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().expect("a mutation worker doesn't panic"))
                .collect::<Vec<_>>()
        });
        assert_eq!(verdicts.len(), jobs.len());
        Ok(verdicts)
    }

    /// Writes one mutant into the worker's copy, runs the tests there, and puts the file back.
    fn run_mutant(
        &self,
        copy: &Path,
        target: &Target,
        mutant: &Mutant,
        needed: &Needed,
        callers: Option<&std::collections::BTreeSet<String>>,
    ) -> Verdict {
        // The combined build ran it, and no test binary called its function.
        let is_uncalled = callers.is_some_and(std::collections::BTreeSet::is_empty);
        let survived = if is_uncalled {
            Outcome::NoCoverage
        } else {
            Outcome::Survived
        };
        if *needed == Needed::Proven {
            return Verdict::of(survived);
        }
        let path = copy.join(&target.path);
        let mutated = format!(
            "{}{}{}",
            &target.text[..mutant.start],
            mutant.replacement,
            &target.text[mutant.end..]
        );
        if std::fs::write(&path, mutated).is_err() {
            return Verdict::of(Outcome::NoCompile);
        }
        let verdict = match &self.chosen.units {
            Ok(units) if units.others.is_empty() => {
                self.run_units(copy, units, &target.path, needed)
            }
            Ok(_) | Err(_) => None,
        };
        let mut verdict = verdict.unwrap_or_else(|| {
            let errors = copy.with_extension("stderr");
            let (command, timeout) = (&self.chosen.command, self.chosen.timeout);
            let (outcome, _) = run_tests(LANGUAGE, copy, command, timeout, None, &errors);
            Verdict::of(outcome)
        });
        if verdict.outcome == Outcome::Survived {
            verdict.outcome = survived;
        }
        if let Err(error) = std::fs::write(&path, &target.text) {
            eprintln!("guardian: couldn't restore {}: {error}", path.display());
        }
        verdict
    }

    /// Compiles and runs what holds the changed file, or of those only the `needed` ones, lowest
    /// layer first, up to the first that notices. None when one can't be run this way.
    fn run_units(
        &self,
        copy: &Path,
        units: &Units,
        path: &str,
        needed: &Needed,
    ) -> Option<Verdict> {
        let mut holding: Vec<&Unit> = units
            .holding(path)
            .filter(|unit| match needed {
                Needed::All => true,
                Needed::Only(names) => names.contains(&unit.name),
                Needed::Proven => false,
            })
            .collect();
        holding.sort_by_key(|unit| unit.size());
        for unit in holding {
            let binary = copy.with_extension("test");
            let compile = in_copy(self.build_root, copy, &unit.compile_to(&binary));
            let errors = copy.with_extension("stderr");
            let timeout = self.chosen.timeout;
            let mut command = compile.command(copy);
            let (outcome, _) = run_command(LANGUAGE, copy, &mut command, timeout, &errors);
            match outcome {
                Outcome::Survived | Outcome::NoCoverage => {}
                Outcome::NoCompile | Outcome::TimedOut => return Some(Verdict::of(outcome)),
                Outcome::Caught => return None, // It failed, but not at the project's code.
            }
            let baseline = self.limits.get(&unit.name).copied();
            let limits = baseline.unwrap_or_else(|| Limits::same(timeout));
            for run in &unit.runs {
                let mut run = in_copy(self.build_root, copy, run);
                run.argv[0] = binary.to_string_lossy().into_owned();
                let run = run.direct(self.chosen.seeds[1]);
                let mut end = direct::run(&mut run.command(copy), limits, true).end;
                if end == End::TimedOut && baseline.is_some() {
                    // Its limit came from an unchanged run, timed while less was compiling.
                    end = direct::run(&mut run.command(copy), Limits::same(timeout), true).end;
                }
                let noticed = match end {
                    End::Passed => continue,
                    End::Failed => Outcome::Caught,
                    End::TimedOut => Outcome::TimedOut,
                    End::NotRun(_) => return None,
                };
                // One that the combined build missed is caught here for running while compiling,
                // not by the chance of a seed: that build tried both.
                return Some(Verdict {
                    outcome: noticed,
                    by: Some(unit.name.clone()),
                    seed: Some(self.chosen.seeds[1]),
                    by_chance: false,
                });
            }
        }
        Some(Verdict::of(Outcome::Survived))
    }
}

/// A command of the build in `build_root`, with its cache in `CACHE`, as the copy's own build
/// would run it.
fn in_copy(build_root: &Path, copy: &Path, command: &units::Invocation) -> units::Invocation {
    let cache = languages::copy_cache(LANGUAGE, copy);
    let shown = crate::read::inside(&cache, copy);
    command
        .moved(&build_root.join(CACHE), &cache)
        .moved(Path::new(CACHE), shown)
        .moved(build_root, Path::new("\0")) // So that a copy's own path isn't moved again.
        .moved(
            Path::new("\0/.guardian/mutate"),
            &build_root.join(WORK_ROOT),
        )
        .moved(Path::new("\0"), copy)
}

/// A test command that passes on the unchanged project.
struct Chosen {
    command: Vec<String>,
    /// How long one run of it may take.
    timeout: Duration,
    /// Its test binaries, or why they can't be run without it.
    units: Result<Units, String>,
    /// For the tests' random numbers: new each run, as `zig build` has them, and the same for
    /// every mutant. One that the first doesn't catch is tried with the second, since a test of
    /// random inputs can miss it by bad luck.
    seeds: [u32; 2],
    /// Whether one that `probes::Needed::Proven` describes counts as a survivor as it is.
    skips_proven: bool,
}

/// The first test command that passes on the unchanged project, and the hang timeout its
/// time suggests. A command that doesn't compile (the root needs modules from the build)
/// gives way to the next; tests that fail before any change stop everything. The project's
/// own command, from `guardian.toml`, is the only one tried when it has one.
fn choose_command(
    build_root: &Path,
    files: &[String],
    seed: Option<u32>,
) -> Result<Chosen, String> {
    let skips_proven = skips_proven(build_root)?;
    let mut last_error = String::new();
    let log = build_root.join(BASELINE_LOG);
    let commands = match configured_command(LANGUAGE, build_root)? {
        Some(command) => vec![command],
        None => languages::test_commands(LANGUAGE, build_root, files),
    };
    for command in commands {
        let started = Instant::now();
        let shown = units::verbose(&command);
        let mut history = read_history(build_root);
        let mut process = Command::new(&shown[0]);
        process
            .args(&shown[1..])
            .envs(languages::cache_environment(
                LANGUAGE,
                &build_root.join(CACHE),
            ))
            .current_dir(build_root);
        let ended = crate::process::run_logged(&mut process, &log, crate::process::idle_limit());
        let elapsed = started.elapsed();
        let written = crate::read::log(&log);
        let ran = Log::read(&written);
        history.add(&ran);
        write_history(build_root, &history);
        let output = units::without_commands(&written);
        match ended {
            crate::process::Ended::Exited(status) if status.success() => {
                let units = units::units(build_root, &command, &ran, &history);
                let seed = seed.unwrap_or_else(new_seed);
                return Ok(Chosen {
                    command,
                    timeout: (elapsed * TIMEOUT_FACTOR).max(TIMEOUT_MIN),
                    units,
                    seeds: seeds_from(seed),
                    skips_proven,
                });
            }
            crate::process::Ended::Exited(_) => {}
            crate::process::Ended::Silent(quiet) => {
                return Err(hung_tests(&command, &output, &log, quiet));
            }
            crate::process::Ended::NotRun(error) => return Err(format!("{}: {error}", command[0])),
        }
        if !languages::is_compile_error(LANGUAGE, &output) {
            return Err(unchanged_tests("fail", &command, &output));
        }
        last_error = output;
    }
    Err(format!(
        "no test command compiles in {}:\n{}",
        build_root.display(),
        crate::check::failure_text(LANGUAGE, &last_error)
    ))
}

fn new_seed() -> u32 {
    // A clock set before 1970 gives as good a seed.
    let since = std::time::UNIX_EPOCH.elapsed();
    let since = since.unwrap_or_else(|error| error.duration());
    since.subsec_nanos()
}

/// The same, of tests that were stopped for silence: what they were at, and what was running.
fn hung_tests(command: &[String], output: &str, log: &Path, quiet: Duration) -> String {
    assert!(!command.is_empty(), "a command names a program");
    let why = unchanged_tests("hang", command, output);
    assert!(why.contains("hang"), "{why}");
    format!("{why}\n{}", crate::check::stopped_text(log, quiet))
}

/// Why nothing can be said of any mutant: what the tests do before there is one.
fn unchanged_tests(what: &str, command: &[String], output: &str) -> String {
    format!(
        "the tests {what} before any change (`{}`); fix them first.\n{}",
        command.join(" "),
        crate::check::failure_text(LANGUAGE, output)
    )
}

/// What builds with the cache have run. It is taken away until the next build has ended, so
/// that one that is killed leaves none, and the cache is made anew.
fn read_history(build_root: &Path) -> History {
    let path = build_root.join(HISTORY);
    let text = crate::read::kept(&path);
    if let Err(error) = std::fs::remove_file(&path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("guardian: {}: {error}", path.display());
    }
    History::parse(&text)
}

fn write_history(build_root: &Path, history: &History) {
    if let Err(error) = replace(&build_root.join(HISTORY), &history.text()) {
        eprintln!("guardian: {HISTORY}: {error}");
    }
}

/// Whether `[mutate] static = "skip"` leaves out the mutants that can't go in the combined
/// build: Stryker's `ignoreStatic`. Each costs a build of its own.
fn skips_static(build_root: &Path) -> Result<bool, String> {
    match config::nearest(build_root, "mutate", "static")? {
        None => Ok(false),
        Some(value) => match value.as_str() {
            Some("skip") => Ok(true),
            Some("run") => Ok(false),
            Some(_) | None => Err(format!(
                "{}: `[mutate] static` must be \"run\" or \"skip\"",
                config::FILE
            )),
        },
    }
}

/// Whether mutants that the combined build proves survivors aren't run again in plain code, from
/// `[mutate] recheck`: `"unproven"`, as when it isn't set, or `"all"`.
pub(super) fn skips_proven(build_root: &Path) -> Result<bool, String> {
    match config::nearest(build_root, "mutate", "recheck")? {
        None => Ok(true),
        Some(value) => match value.as_str() {
            Some("all") => Ok(false),
            Some("unproven") => Ok(true),
            Some(_) | None => Err(format!(
                "{}: `[mutate] recheck` must be \"all\" or \"unproven\"",
                config::FILE
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Survivors the combined build proves aren't run again, unless the project asks for all.
    #[test]
    fn recheck_defaults_to_the_unproven() {
        let dir = crate::testing::TempDir::new("recheck");
        assert_eq!(skips_proven(dir.path()), Ok(true));
        dir.write(config::FILE, "[mutate]\nrecheck = \"all\"\n");
        assert_eq!(skips_proven(dir.path()), Ok(false));
        dir.write(config::FILE, "[mutate]\nrecheck = \"unproven\"\n");
        assert_eq!(skips_proven(dir.path()), Ok(true));
        dir.write(config::FILE, "[mutate]\nrecheck = \"some\"\n");
        assert!(skips_proven(dir.path()).is_err());
    }
}
