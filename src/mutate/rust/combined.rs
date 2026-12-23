//! Most of Rust's mutants from one build. Each mutant costs a build when it runs by itself, and
//! a build of a crate is a build of all of it, so every mutant that can be is compiled into one
//! copy of the workspace behind `combine`'s switch, and the tests then run once per mutant.
//!
//! What this says is checked before anything counts:
//!
//! - A mutant whose switch doesn't compile is taken out, and the rest are built again, up to
//!   `ROUNDS_MAX` times. It is built by itself afterwards, where it may compile. An error that
//!   no mutant can be blamed for is shown, and takes out the mutants of the file it is in, or of
//!   the package when that file has none.
//! - Each test runs alone, in a process of its own (`--exact`), first with no mutant chosen.
//!   Those that `.config/nextest.toml` keeps apart are kept apart here too ([`limits`]).
//!   One that fails then is set aside, and named; it can't judge a mutant here, so a mutant
//!   that the rest miss in its package is built by itself, where every test runs.
//! - The unchanged run of each test notes the switches it reaches. Until a mutant's switch is
//!   reached, a run is the same as the unchanged one, so a test that never reached it can't
//!   notice it, and only those that did run it, quickest first, up to the first that fails.
//! - A failure is run again, and counts only if it fails again; a test that fails at random
//!   leaves the mutant to be built by itself. A run hangs when it reaches the mutant's switch far
//!   more often than the unchanged one did, or runs out of time twice, the second time with
//!   longer.
//! - A mutant that nothing notices here survived, as its own build would say, unless
//!   `[mutate] recheck = "all"` asks for that build anyway.
//!
//! R3 exception: guardian is a short-lived tool. It allocates what each file and command
//! needs, and the operating system takes it all back when it exits.

use super::limits::{self, Gate, Need, Needs};
use super::{Engine, LANGUAGE, Tests};
use crate::languages::rust::combine::{self, Choice, Expanded, Site};
use crate::languages::rust::mutants;
use crate::mutate::{Outcome, Recorder, Target, Verdict, remove_directory, run_timed};
use crate::progress;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// More rounds than this of taking out mutants that don't compile, and the rest run alone.
const ROUNDS_MAX: usize = 8;
/// A test this many times slower than unchanged may hang; it is given longer to be sure.
const FACTOR: u32 = 10;
/// The shortest limit on one test, as Zig's is: a mutant that hangs holds a worker for this and
/// `SURE_MIN`, so on a large project they are most of the wait.
const LIMIT_MIN: Duration = Duration::from_secs(3);
/// How much longer a test that ran out of time is given, to be sure it hangs.
const SURE_FACTOR: u32 = 30;
const SURE_MIN: Duration = Duration::from_secs(10);
/// A test that reaches the mutant's switch this many times more often than unchanged hangs,
const TURNS_FACTOR: u64 = 200;
/// if that is at least this often: a tenth of a second or so of doing nothing else.
const TURNS_MIN: u64 = 10_000_000;
/// The limit on a test's unchanged run.
const BASELINE_LIMIT: Duration = Duration::from_mins(10);

/// One mutant compiled in: its job's place in `jobs`, and where it goes.
struct Active {
    job: usize,
    file: usize,
    mutant: usize,
    number: u32,
    site: Site,
}

/// One test of a test binary, and what its unchanged run showed.
struct Test {
    binary: usize,
    name: String,
    /// What it takes of what the tests share.
    need: Need,
    elapsed: Duration,
    /// The switches it reached, and how often.
    reached: BTreeMap<u32, u64>,
}

/// A test that a binary lists, before it has run.
struct Listed {
    binary: usize,
    name: String,
    need: Need,
}

/// An error of the compiler's.
struct CompileError {
    /// The package that was being compiled.
    package: String,
    /// Where it is, by file from the workspace's root and byte. None when it is in no file, as
    /// when a program can't be linked.
    places: Vec<(PathBuf, usize)>,
    /// As the compiler prints it.
    shown: String,
}

/// A test binary of the combined build.
struct Binary {
    /// Its target's name, which says which binary caught a mutant.
    name: String,
    package: String,
    path: PathBuf,
}

/// The verdict for each job that the combined build decides, by its place in `jobs`.
pub(super) fn run(
    engine: &Engine<'_>,
    targets: &[Target],
    jobs: &[(usize, usize)],
    tests: &BTreeMap<&str, Tests>,
    workers: usize,
    recorder: &Recorder<'_>,
) -> Vec<Option<Verdict>> {
    assert!(workers > 0, "something runs the tests");
    let mut verdicts = vec![None; jobs.len()];
    let Some(builds) = build_commands(engine, tests) else {
        return verdicts;
    };
    let mut active = active(targets, jobs);
    assert!(active.iter().all(|entry| entry.job < jobs.len()));
    if active.len() < 2 {
        return verdicts; // One mutant gains nothing from a build of its own.
    }
    let copy = match engine.copies_named(&["combined"], true) {
        Ok(mut copies) => copies.remove(0),
        Err(error) => {
            eprintln!("guardian: no combined build ({error}); mutants are built one by one");
            return verdicts;
        }
    };
    eprintln!("guardian: {} mutant(s) in one build", active.len());
    let build = Build {
        engine,
        copy: &copy,
        targets,
    };
    if let Some(binaries) = build.compile(&builds, &mut active) {
        let judged = build.judge(&binaries, &active, workers, recorder);
        for (entry, verdict) in active.iter().zip(judged) {
            verdicts[entry.job] = verdict;
        }
    }
    remove_directory(&copy);
    assert_eq!(verdicts.len(), jobs.len());
    verdicts
}

/// The command that builds each package's tests without running them, telling what it built
/// and what didn't compile. None when one of them can't: a project's own command that isn't
/// `cargo test`, or that passes arguments to the tests.
fn build_commands<'a>(
    engine: &Engine<'_>,
    tests: &BTreeMap<&'a str, Tests>,
) -> Option<BTreeMap<&'a str, Vec<String>>> {
    let mut builds = BTreeMap::new();
    for (&name, package) in tests {
        let mut build = if let Some(build) = &package.build {
            build.clone()
        } else {
            let is_cargo_test = package.run.get(..2) == Some(&["cargo".into(), "test".into()]);
            if !is_cargo_test || package.run.iter().any(|argument| argument == "--") {
                eprintln!(
                    "guardian: `[mutate] test` isn't a plain `cargo test`, so each mutant is \
                     built by itself"
                );
                return None;
            }
            let mut build = package.run.clone();
            build.push("--no-run".to_owned());
            build
        };
        build.push("--message-format=json".to_owned());
        builds.insert(name, build);
    }
    assert_eq!(builds.len(), tests.len());
    assert!(
        builds
            .values()
            .all(|build| build.iter().any(|argument| argument == "--no-run"))
    );
    assert!(!engine.packages.is_empty(), "each target has a package");
    Some(builds)
}

/// The jobs whose mutants can sit behind a switch, numbered from 1.
fn active(targets: &[Target], jobs: &[(usize, usize)]) -> Vec<Active> {
    let files: BTreeSet<usize> = jobs.iter().map(|&(file, _)| file).collect();
    let sites: BTreeMap<usize, BTreeMap<(usize, usize), Site>> = files
        .into_iter()
        .filter_map(|file| Some((file, mutants::sites(&targets[file].text)?)))
        .collect();
    let mut active = Vec::new();
    for (job, &(file, mutant)) in jobs.iter().enumerate() {
        let found = &targets[file].mutants[mutant];
        let Some(&site) = sites
            .get(&file)
            .and_then(|sites| sites.get(&(found.start, found.end)))
        else {
            continue;
        };
        let number = u32::try_from(active.len() + 1).expect("fewer than 4 billion mutants");
        active.push(Active {
            job,
            file,
            mutant,
            number,
            site,
        });
    }
    assert!(active.len() <= jobs.len());
    let numbers = active.windows(2);
    assert!(
        numbers
            .into_iter()
            .all(|pair| pair[0].number < pair[1].number)
    );
    active
}

/// The combined build, in its copy of the workspace.
struct Build<'a> {
    engine: &'a Engine<'a>,
    copy: &'a Path,
    targets: &'a [Target],
}

impl Build<'_> {
    /// Builds with every active mutant, taking out those that don't compile, and returns the
    /// test binaries. None when it can't be made to compile.
    fn compile(
        &self,
        builds: &BTreeMap<&str, Vec<String>>,
        active: &mut Vec<Active>,
    ) -> Option<Vec<Binary>> {
        assert!(!builds.is_empty(), "a package's tests are built");
        let roots = self.roots(active)?;
        for round in 1..=ROUNDS_MAX {
            let name = format!(
                "building {} mutants into one program, round {round}",
                active.len()
            );
            progress::phase(&name, 0.0);
            let expanded = self.write(active, &roots)?;
            let (binaries, errors) = self.build_once(builds, active);
            if errors.is_empty() {
                return binaries;
            }
            let places = errors.iter().flat_map(|error| &error.places);
            let mut left_out: BTreeSet<u32> = places
                .filter_map(|(file, at)| expanded.get(file)?.blame(*at))
                .collect();
            if left_out.is_empty() {
                left_out = self.around(&errors, active);
            }
            if left_out.is_empty() {
                return None;
            }
            active.retain(|entry| !left_out.contains(&entry.number));
            assert!(active.iter().all(|entry| !left_out.contains(&entry.number)));
            if active.is_empty() {
                return None;
            }
        }
        eprintln!("guardian: the combined build still doesn't compile; the rest run one by one");
        None
    }

    /// The mutants to leave out for errors that none of them can be blamed for: those in the
    /// files with the errors, or in the packages when those files have none. Says so, with the
    /// first error. Every other mutant stays in the build.
    fn around(&self, errors: &[CompileError], active: &[Active]) -> BTreeSet<u32> {
        assert!(!errors.is_empty(), "only a build that fails leaves any out");
        let engine = self.engine;
        let places = errors.iter().flat_map(|error| &error.places);
        let files: BTreeSet<PathBuf> = places.map(|(file, _)| file.clone()).collect();
        let packages: BTreeSet<&str> = errors.iter().map(|error| &*error.package).collect();
        let mut names = BTreeSet::new();
        let mut left_out = BTreeSet::new();
        for entry in active {
            let path = &self.targets[entry.file].path;
            if files.contains(&engine.inner.join(path)) {
                names.insert(path.as_str());
                left_out.insert(entry.number);
            }
        }
        if left_out.is_empty() {
            for entry in active {
                let package = engine.packages[entry.file].as_str();
                if packages.contains(package) {
                    names.insert(package);
                    left_out.insert(entry.number);
                }
            }
        }
        assert_eq!(names.is_empty(), left_out.is_empty());
        let names: Vec<&str> = names.into_iter().collect();
        let which = if names.is_empty() {
            "all mutants".to_owned()
        } else {
            format!("{} mutant(s) in {}", left_out.len(), names.join(", "))
        };
        eprintln!(
            "guardian: the combined build doesn't compile, and no mutant is to blame; {which} \
             will be built one by one. The first error:\n{}",
            errors[0].shown.trim_end()
        );
        left_out
    }

    /// The packages with active mutants.
    fn packages_of(&self, active: &[Active]) -> BTreeSet<&str> {
        assert!(active.iter().all(|entry| entry.file < self.targets.len()));
        let packages = active
            .iter()
            .map(|entry| &*self.engine.packages[entry.file]);
        packages.collect()
    }

    /// Each crate root that could hold an active mutant's file, from the workspace's root, with
    /// its package: the roots of the packages with mutants. None when one is `no_std`, which has
    /// no `std` for the switch to read the environment with.
    fn roots(&self, active: &[Active]) -> Option<BTreeMap<PathBuf, String>> {
        assert!(
            !active.is_empty(),
            "only a build with mutants needs the switch"
        );
        let engine = self.engine;
        let packages = self.packages_of(active);
        let mut roots = BTreeMap::new();
        for package in engine
            .workspace
            .packages
            .iter()
            .filter(|p| packages.contains(&*p.name))
        {
            for target in &package.targets {
                let root = &target.root;
                let relative = root
                    .strip_prefix(&engine.workspace.root)
                    .ok()?
                    .to_path_buf();
                let text = match std::fs::read_to_string(root) {
                    Ok(text) => text,
                    Err(error) => {
                        eprintln!("guardian: {}: {error}", root.display());
                        return None;
                    }
                };
                if text.contains("#![no_std]") {
                    eprintln!(
                        "guardian: {} is `no_std`; mutants are built one by one",
                        package.name
                    );
                    return None;
                }
                roots.insert(relative, package.name.clone());
            }
        }
        assert!(roots.keys().all(|root| root.is_relative()));
        Some(roots)
    }

    /// Writes each file with its active mutants, and the switch at each crate root of a package
    /// that still has any; the other roots are as in the project. Returns each expanded file by
    /// its path from the workspace's root.
    fn write(
        &self,
        active: &[Active],
        roots: &BTreeMap<PathBuf, String>,
    ) -> Option<BTreeMap<PathBuf, Expanded>> {
        // Mutants keep their numbers when others are taken out, so the last is the highest.
        let highest = active.iter().map(|entry| entry.number).max().unwrap_or(0);
        assert!(highest > 0, "a build with no mutant isn't written");
        let mut written: BTreeMap<PathBuf, String> = BTreeMap::new();
        let mut expanded = BTreeMap::new();
        for (file, target) in self.targets.iter().enumerate() {
            let chosen: Vec<Choice<'_>> = active
                .iter()
                .filter(|entry| entry.file == file)
                .map(|entry| Choice {
                    number: entry.number,
                    mutant: &target.mutants[entry.mutant],
                    site: entry.site,
                })
                .collect();
            let path = self.engine.inner.join(&target.path);
            let with_switches = combine::expand(&target.text, &chosen);
            written.insert(path.clone(), with_switches.text.clone());
            expanded.insert(path, with_switches);
        }
        let packages = self.packages_of(active);
        for (root, package) in roots {
            let mut text = match written.remove(root) {
                Some(text) => text,
                None => std::fs::read_to_string(self.engine.workspace.root.join(root)).ok()?,
            };
            if packages.contains(package.as_str()) {
                text.push_str(&combine::module(highest));
            }
            written.insert(root.clone(), text);
        }
        for (path, text) in &written {
            let place = self.copy.join(path);
            if let Err(error) = std::fs::write(&place, text) {
                eprintln!("guardian: {}: {error}", place.display());
                return None;
            }
        }
        assert!(expanded.len() <= written.len());
        Some(expanded)
    }

    /// Builds the tests of each package with active mutants once. Returns the test binaries, or
    /// the errors.
    fn build_once(
        &self,
        builds: &BTreeMap<&str, Vec<String>>,
        active: &[Active],
    ) -> (Option<Vec<Binary>>, Vec<CompileError>) {
        assert!(!builds.is_empty(), "a package's tests are built");
        let engine = self.engine;
        let target = crate::languages::copy_cache(LANGUAGE, self.copy);
        let mut binaries = Vec::new();
        let mut errors = Vec::new();
        let packages = self.packages_of(active);
        let builds = builds
            .iter()
            .filter(|(package, _)| packages.contains(*package));
        for (_, build) in builds {
            let mut command = engine.command(self.copy, &target, build);
            if engine.configured.is_some() {
                command.envs(crate::languages::copy_environment(LANGUAGE, self.copy));
            }
            let output = match crate::process::output(&mut command) {
                Ok(output) => output,
                Err(error) => {
                    eprintln!("guardian: {}: {error}", build[0]);
                    return (None, Vec::new());
                }
            };
            let messages = String::from_utf8_lossy(&output.stdout);
            for line in messages.lines() {
                read_message(line, self.copy, &mut binaries, &mut errors);
            }
            if !output.status.success() && errors.is_empty() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                eprintln!("guardian: the combined build failed\n{}", stderr.trim());
                return (None, Vec::new());
            }
        }
        assert!(errors.is_empty() || binaries.iter().all(|binary: &Binary| binary.path.exists()));
        (Some(binaries), errors)
    }

    /// Times each test with no mutant chosen, then runs each mutant in the tests that reach
    /// it. None for a mutant left to build by itself.
    fn judge(
        &self,
        binaries: &[Binary],
        active: &[Active],
        workers: usize,
        recorder: &Recorder<'_>,
    ) -> Vec<Option<Verdict>> {
        assert!(workers > 0, "something runs the tests");
        progress::phase("timing each test", 0.0);
        let gate = Gate::new(workers, &self.engine.limits.clone().unwrap_or_default());
        let listed = self.list(binaries);
        progress::pieces(listed.len());
        let (tests, set_aside) = self.baseline(binaries, &listed, &gate, workers);
        let packages_set_aside: BTreeSet<&str> = set_aside
            .iter()
            .map(|test| binaries[test.0].package.as_str())
            .collect();
        for (binary, name) in &set_aside {
            eprintln!(
                "guardian: `{name}` in `{}` fails with no mutant chosen, so it is set aside \
                 here; a mutant the other tests miss is built by itself",
                binaries[*binary].name
            );
        }
        let work = u32::try_from(active.len()).map_or(0.0, f64::from);
        progress::phase("running each mutant", work);
        let engine = self.engine;
        let judged = in_turn(workers, active.len(), |worker, at| {
            let entry = &active[at];
            let package = engine.packages[entry.file].as_str();
            let mut verdict = self.try_mutant((binaries, &gate), &tests, entry, package, worker);
            let is_unsure = engine.rechecks_all || packages_set_aside.contains(package);
            if verdict
                .as_ref()
                .is_some_and(|v| v.outcome == Outcome::Survived)
                && is_unsure
            {
                verdict = None;
            }
            if let Some(verdict) = &verdict {
                let target = &self.targets[entry.file];
                recorder.found(target, &target.mutants[entry.mutant], verdict);
            }
            progress::worked(1.0);
            verdict
        });
        assert_eq!(judged.len(), active.len());
        judged
    }

    /// Each binary's tests, by name.
    fn list(&self, binaries: &[Binary]) -> Vec<Listed> {
        let needs = self.needs(binaries);
        let mut listed = Vec::new();
        for (index, binary) in binaries.iter().enumerate() {
            let mut command = self.test_command(binary);
            command.args(["--list", "--format=terse"]);
            let Ok(output) = crate::process::output(&mut command) else {
                continue;
            };
            let text = String::from_utf8_lossy(&output.stdout);
            let names = text.lines().filter_map(|line| line.strip_suffix(": test"));
            listed.extend(names.map(|name| {
                let key = (binary.package.clone(), binary.name.clone(), name.to_owned());
                Listed {
                    binary: index,
                    name: name.to_owned(),
                    need: limits::need_of(&needs, &key),
                }
            }));
        }
        assert!(listed.iter().all(|test| test.binary < binaries.len()));
        assert!(
            listed.iter().all(|test| !test.name.is_empty()),
            "each test has a name"
        );
        listed
    }

    /// Which tests the project keeps apart from others. nextest is asked about each limit, for
    /// one package at a time, as each was built: then nothing is built again.
    fn needs(&self, binaries: &[Binary]) -> Needs {
        let engine = self.engine;
        let target = crate::languages::copy_cache(LANGUAGE, self.copy);
        let packages: BTreeSet<&str> = binaries.iter().map(|one| &*one.package).collect();
        let mut needs = Needs::new();
        for rule in engine.limits.iter().flat_map(|limits| &limits.rules) {
            for package in &packages {
                let mut words = vec!["cargo", "nextest", "list", "--message-format", "json"];
                words.extend(["--ignore-default-filter", "-p", package, "-E", &rule.filter]);
                words.extend(engine.workspace.locking());
                let words: Vec<String> = words.into_iter().map(str::to_owned).collect();
                let mut command = engine.command(self.copy, &target, &words);
                if engine.configured.is_some() {
                    command.envs(crate::languages::copy_environment(LANGUAGE, self.copy));
                }
                if let Err(error) = listed_by(&mut command)
                    .and_then(|listed| limits::add(&mut needs, rule, &listed))
                {
                    eprintln!(
                        "guardian: nextest can't say which tests of {package} `{}` names, so \
                         their limit isn't kept: {error}",
                        rule.filter
                    );
                }
            }
        }
        assert!(engine.limits.is_some() || needs.is_empty());
        assert!(
            needs
                .keys()
                .all(|(package, _, _)| packages.contains(&**package))
        );
        needs
    }

    /// Runs each test alone with no mutant chosen. Returns those that pass, and the binary and
    /// name of each that doesn't.
    fn baseline(
        &self,
        binaries: &[Binary],
        listed: &[Listed],
        gate: &Gate,
        workers: usize,
    ) -> (Vec<Test>, Vec<(usize, String)>) {
        let ran = in_turn(workers, listed.len(), |worker, at| {
            let Listed { binary, name, need } = &listed[at];
            let _room = gate.enter(*need);
            let _shown = progress::piece(name);
            let reach = self.copy.with_extension(format!("reach{worker}"));
            if let Err(error) = std::fs::write(&reach, "") {
                eprintln!("guardian: {}: {error}", reach.display());
            }
            let mut command = self.test_command(&binaries[*binary]);
            command.args(["--exact", name]).env(combine::REACH, &reach);
            let (outcome, elapsed) = self.run_test(command, 0, BASELINE_LIMIT, worker);
            match std::fs::read_to_string(&reach) {
                Ok(text) => (outcome, elapsed, combine::reached(&text)),
                Err(error) => {
                    // What it reaches isn't known, so it can't be chosen by that.
                    eprintln!("guardian: {}: {error}", reach.display());
                    (Outcome::NoCompile, elapsed, combine::reached(""))
                }
            }
        });
        let mut tests = Vec::new();
        let mut set_aside = Vec::new();
        for (test, (outcome, elapsed, reached)) in listed.iter().zip(ran) {
            let (binary, name) = (test.binary, test.name.clone());
            if outcome == Outcome::Survived {
                tests.push(Test {
                    binary,
                    name,
                    need: test.need,
                    elapsed,
                    reached,
                });
            } else {
                set_aside.push((binary, name));
            }
        }
        tests.sort_by_key(|test| test.elapsed);
        assert_eq!(tests.len() + set_aside.len(), listed.len());
        assert!(
            tests
                .windows(2)
                .all(|pair| pair[0].elapsed <= pair[1].elapsed)
        );
        (tests, set_aside)
    }

    /// Runs one mutant in the tests of its package that reach it, quickest first, up to the
    /// first that fails twice. None when the tests can't say.
    fn try_mutant(
        &self,
        (binaries, gate): (&[Binary], &Gate),
        tests: &[Test],
        entry: &Active,
        package: &str,
        worker: usize,
    ) -> Option<Verdict> {
        assert!(entry.number > 0, "zero chooses no mutant");
        let reaching = tests
            .iter()
            .filter(|test| binaries[test.binary].package == package)
            .filter_map(|test| Some((test, *test.reached.get(&entry.number)?)));
        for (test, count) in reaching {
            let turns_max = count.saturating_mul(TURNS_FACTOR).max(TURNS_MIN);
            let binary = &binaries[test.binary];
            let limit = (test.elapsed * FACTOR).max(LIMIT_MIN);
            let run = |allowed: Duration| {
                let _room = gate.enter(test.need);
                let mut command = self.test_command(binary);
                command.args(["--exact", &test.name]);
                command.env(combine::TURNS, turns_max.to_string());
                self.run_test(command, entry.number, allowed, worker).0
            };
            let mut outcome = run(limit);
            if outcome == Outcome::TimedOut {
                outcome = run((test.elapsed * SURE_FACTOR).max(SURE_MIN));
            } else if outcome == Outcome::Caught && run(limit) != Outcome::Caught {
                return None; // It fails at random: the mutant's own build decides.
            }
            if outcome == Outcome::Survived {
                continue;
            }
            assert!(matches!(outcome, Outcome::Caught | Outcome::TimedOut));
            let mut verdict = Verdict::of(outcome);
            verdict.by = Some(binary.name.clone());
            return Some(verdict);
        }
        Some(Verdict::of(Outcome::Survived))
    }

    /// A test binary, run as cargo runs it: in its package's folder, with cargo's variables.
    fn test_command(&self, binary: &Binary) -> Command {
        let engine = self.engine;
        let package = engine
            .workspace
            .packages
            .iter()
            .find(|p| p.name == binary.package);
        let manifest = package.map(|package| self.copy.join(&package.manifest));
        let folder = manifest
            .as_ref()
            .and_then(|manifest| manifest.parent())
            .map_or_else(|| self.copy.to_path_buf(), Path::to_path_buf);
        assert!(folder.starts_with(self.copy), "tests run in the copy");
        assert!(binary.path.is_absolute(), "cargo names its outputs in full");
        let mut command = Command::new(&binary.path);
        command
            .current_dir(&folder)
            .env("CARGO_MANIFEST_DIR", &folder)
            .env("CARGO_PKG_NAME", &binary.package);
        command
    }

    /// Runs a test with this mutant chosen, and returns how it ended and how long it took.
    fn run_test(
        &self,
        mut command: Command,
        number: u32,
        limit: Duration,
        worker: usize,
    ) -> (Outcome, Duration) {
        assert!(!limit.is_zero(), "a test has time to run");
        let errors = self.copy.with_extension(format!("test{worker}.stderr"));
        command.env(combine::VARIABLE, number.to_string());
        let started = Instant::now();
        let (outcome, output) = run_timed(LANGUAGE, &mut command, limit, &errors);
        let elapsed = started.elapsed();
        let outcome = match outcome {
            Outcome::Survived | Outcome::TimedOut => outcome,
            // What a test prints about compiling is its own: it failed.
            Outcome::Caught | Outcome::NoCompile | Outcome::NoCoverage => Outcome::Caught,
        };
        if outcome == Outcome::TimedOut {
            assert!(elapsed >= limit / 2, "it ran out of time, not out of luck");
        }
        if outcome == Outcome::Caught && output.contains(combine::ENDLESS) {
            return (Outcome::TimedOut, elapsed);
        }
        (outcome, elapsed)
    }
}

/// What a command that lists tests printed.
fn listed_by(command: &mut Command) -> Result<String, String> {
    let output = crate::process::output(command).map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "it says why it failed");
    Err(said.trim().to_owned())
}

/// Reads one line of cargo's JSON messages: a test binary it built, or an error.
fn read_message(
    line: &str,
    copy: &Path,
    binaries: &mut Vec<Binary>,
    errors: &mut Vec<CompileError>,
) {
    assert!(
        copy.is_absolute(),
        "cargo names files in full outside the workspace"
    );
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return;
    };
    match value["reason"].as_str() {
        Some("compiler-artifact") if value["profile"]["test"].as_bool() == Some(true) => {
            let Some(path) = value["executable"].as_str() else {
                return;
            };
            let package = value["package_id"].as_str().unwrap_or_default();
            binaries.push(Binary {
                name: value["target"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                package: package_name(package).to_owned(),
                path: PathBuf::from(path),
            });
        }
        Some("compiler-message") if value["message"]["level"].as_str() == Some("error") => {
            let spans = value["message"]["spans"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let primary = spans
                .iter()
                .filter(|span| span["is_primary"].as_bool() == Some(true));
            let mut places = Vec::new();
            for span in primary {
                let file = named_file(span["file_name"].as_str().unwrap_or_default(), copy);
                let at = span["byte_start"]
                    .as_u64()
                    .and_then(|at| usize::try_from(at).ok());
                places.extend(at.map(|at| (file, at)));
            }
            let package = value["package_id"].as_str().unwrap_or_default();
            let shown = value["message"]["rendered"].as_str().unwrap_or_default();
            errors.push(CompileError {
                package: package_name(package).to_owned(),
                places,
                shown: shown.to_owned(),
            });
        }
        Some(_) | None => {}
    }
    assert!(
        binaries
            .iter()
            .all(|binary| !binary.path.as_os_str().is_empty())
    );
}

/// The file that the compiler names, from the copy's root. After `#[path = "../b.rs"]` the name
/// still has the `..` in it: that is looked up on the disk, as the folder before it can be a
/// link.
fn named_file(name: &str, copy: &Path) -> PathBuf {
    let named = Path::new(name);
    let mut parts = named.components();
    if parts.any(|part| part == Component::ParentDir)
        && let (Ok(file), Ok(root)) = (copy.join(named).canonicalize(), copy.canonicalize())
    {
        assert!(file.is_absolute(), "a file that is there has a full path");
        return crate::read::inside(&file, &root).to_path_buf();
    }
    crate::read::inside(named, copy).to_path_buf()
}

/// The package's name in a package id: `path+file:///…/app#name@0.1.0`, or `…/app#0.1.0`
/// when the folder is named as the package is.
fn package_name(id: &str) -> &str {
    let (place, after) = id.rsplit_once('#').unwrap_or(("", id));
    let name = match after.split_once('@') {
        Some((name, _)) => name,
        None => place.rsplit('/').next().unwrap_or(after),
    };
    assert!(id.contains(name), "the name is part of the id");
    name
}

/// Does `count` pieces of work on `workers` threads, each taking the next, and returns what
/// each gave, in order.
fn in_turn<T: Send>(
    workers: usize,
    count: usize,
    work: impl Fn(usize, usize) -> T + Sync,
) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let workers = workers.clamp(1, count.max(1));
    assert!(workers >= 1, "one thread at least");
    let mut done: Vec<(usize, T)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|worker| {
                let (next, work) = (&next, &work);
                scope.spawn(move || {
                    let mut done = Vec::new();
                    for _ in 0..count {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= count {
                            break;
                        }
                        done.push((index, work(worker, index)));
                    }
                    done
                })
            })
            .collect();
        let handles = handles.into_iter();
        handles
            .flat_map(|handle| handle.join().expect("a worker doesn't panic"))
            .collect()
    });
    done.sort_by_key(|&(index, _)| index);
    assert_eq!(done.len(), count);
    done.into_iter().map(|(_, value)| value).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// cargo names a package in its id after `#`, or by its folder when they agree.
    #[test]
    fn package_names_are_read_from_ids() {
        assert_eq!(
            package_name("path+file:///w/app#guardian@0.1.0"),
            "guardian"
        );
        assert_eq!(package_name("path+file:///w/guardian#0.1.0"), "guardian");
    }

    /// A test binary and an error are read from cargo's messages; other messages aren't.
    #[test]
    fn messages_name_binaries_and_errors() {
        let copy = Path::new("/c");
        let (mut binaries, mut errors) = (Vec::new(), Vec::new());
        let artifact = serde_json::json!({
            "reason": "compiler-artifact", "profile": { "test": true },
            "executable": "/c/target/debug/deps/app-1", "package_id": "path+file:///c#app@0.1.0",
            "target": { "name": "app" },
        });
        let error = serde_json::json!({
            "reason": "compiler-message", "package_id": "path+file:///c#app@0.1.0",
            "message": { "level": "error", "rendered": "error: no\n", "spans": [
                { "is_primary": true, "file_name": "src/lib.rs", "byte_start": 40 },
                { "is_primary": false, "file_name": "src/lib.rs", "byte_start": 9 },
            ] },
        });
        let library = serde_json::json!({
            "reason": "compiler-artifact", "profile": { "test": false }, "executable": null,
        });
        for message in [artifact, error, library] {
            read_message(&message.to_string(), copy, &mut binaries, &mut errors);
        }
        assert_eq!(binaries.len(), 1);
        assert_eq!(binaries[0].package, "app");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].places, [(PathBuf::from("src/lib.rs"), 40)]);
        assert_eq!(errors[0].package, "app");
        assert_eq!(errors[0].shown, "error: no\n");
    }

    /// A module that `#[path]` finds beside its parent's folder is named with a `..`, and is
    /// still the file that was written; a file that isn't there keeps its name.
    #[test]
    fn a_file_named_through_its_parent_is_found() {
        let dir = crate::testing::TempDir::new("combined-path");
        dir.write("src/a/mod.rs", "");
        dir.write("src/b/mod.rs", "");
        let named = |name: &str| named_file(name, dir.path());
        assert_eq!(named("src/a/../b/mod.rs"), Path::new("src/b/mod.rs"));
        let whole = dir.path().join("src/a/../b/mod.rs");
        assert_eq!(named(&whole.to_string_lossy()), Path::new("src/b/mod.rs"));
        assert_eq!(named("src/b/mod.rs"), Path::new("src/b/mod.rs"));
        assert_eq!(named("../gone.rs"), Path::new("../gone.rs"));
    }

    /// Every piece of work is done once, and the results come back in order.
    #[test]
    fn work_is_shared_and_kept_in_order() {
        assert_eq!(
            in_turn(3, 10, |_, at| at * 2),
            (0..10).map(|at| at * 2).collect::<Vec<_>>()
        );
        assert_eq!(in_turn(4, 0, |_, at| at), Vec::<usize>::new());
    }
}
