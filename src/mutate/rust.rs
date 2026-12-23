//! Rust's engine for mutation testing: one mutant at a time, each in a worker's own copy of the
//! workspace, where `cargo test` for its package builds and runs. Each mutant costs a build, so
//! this is slow; the count and the time one takes are printed.
//!
//! - The unchanged tests run in a copy first, so a test that only passes in the project's own
//!   folder is reported, and doesn't count as catching every mutant.
//! - That run builds in a cache of guardian's, and each copy starts with a clone of it: only
//!   what a mutant changes is compiled. The project's own `target` is never written.
//! - A mutant is tested by its own package's tests, not those of the packages that use it.
//! - The build and the tests are separate commands, so a change that doesn't compile can't look
//!   caught, and a hang is timed against the tests alone.
//!
//! R3 exception: guardian is a short-lived tool. It allocates what each file and command
//! needs, and the operating system takes it all back when it exits.

mod combined;
mod limits;

use super::saved::{self, Depends, Saved};
use super::{
    CopySource, Mutant, Outcome, Recorder, Request, Results, Target, Tested, Verdict, clone_cache,
    configured_command, copies_from, keep_time, remove_directory, replace, run_command, run_timed,
};
use crate::languages;
use crate::languages::rust::cargo::{self, Package, Workspace};
use crate::languages::rust::{BUILD_FILE, inputs, mutants, nextest, programs};
use crate::process::Ended;
use crate::progress;
use crate::project::Project;
use crate::registry::Language;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

const LANGUAGE: Language = Language::Rust;
/// The build that each copy's starts as a clone of: the unchanged tests, and nothing else.
const CACHE: &str = cargo::MUTATION_CACHE;
/// The compiler that `CACHE` was built by. Another leaves its output behind in it, so the
/// cache starts again.
const CACHE_COMPILER: &str = ".guardian/rust/mutate-compiler.txt";
/// The unchanged tests' output, kept for when they fail.
const BASELINE_LOG: &str = ".guardian/steps/mutate-baseline.log";
const LOCK_FILE: &str = "Cargo.lock";
/// Tests this many times slower than unchanged are taken to hang, which catches the mutant.
const TESTS_FACTOR: u32 = 10;
/// The shortest limit on the tests: the workers share the machine, so quick ones vary a lot.
const TESTS_MIN: Duration = Duration::from_secs(10);
/// The same, for the project's own command, which compiles too.
const COMMAND_FACTOR: u32 = 20;
const COMMAND_MIN: Duration = Duration::from_secs(60);

/// Runs every mutant that a test could notice.
pub fn run(request: &Request<'_>) -> Result<Tested, String> {
    if request.seed.is_some() {
        return Err("--seed is for Zig's tests: Rust's get no seed from guardian".to_owned());
    }
    let build_root = request.build_root;
    assert!(build_root.is_absolute(), "cargo runs in other folders");
    let workspace = cargo::workspace(build_root)?;
    let mut targets: Vec<Target> = request.targets.iter().map(Target::copy).collect();
    let packages = owners(&workspace, build_root, &mut targets);
    if !request.keeps_tests {
        leave_out_test_support(build_root, &mut targets)?;
    }
    assert_eq!(packages.len(), request.targets.len());
    super::announce(&targets);
    let configured = configured_command(LANGUAGE, build_root)?;
    let compiler = cargo::compiler_version(build_root);
    let limits = nextest_limits(&workspace, build_root)?;
    let runner = if limits.is_some() { "nextest" } else { "test" };
    let default = ["cargo".to_owned(), runner.to_owned()];
    let command = configured.as_deref().unwrap_or(&default);
    let saved = Saved::open(
        build_root,
        &saved::identity(&compiler, command)?,
        depends(&workspace, &targets, &packages, configured.is_some()),
    );
    let recorder = Recorder::new(build_root, &saved);
    let mut results = reused(&saved, &recorder, &targets);
    assert_eq!(results.len(), targets.len());
    let mut jobs = Vec::new();
    for (file, verdicts) in results.iter().enumerate() {
        let left = verdicts.iter().enumerate();
        let left = left.filter(|(_, verdict)| verdict.is_none());
        jobs.extend(left.map(|(mutant, _)| (file, mutant)));
    }
    if !jobs.is_empty() {
        let engine = Engine {
            build_root,
            home: cargo::mutation_home(build_root)?,
            // A member can be outside its workspace's folder.
            inner: if build_root.starts_with(&workspace.root) {
                crate::read::inside(build_root, &workspace.root)
            } else {
                Path::new("")
            },
            workspace: &workspace,
            packages: &packages,
            configured,
            limits,
            alone: Mutex::new(()),
            rechecks_all: !super::zig::skips_proven(build_root)?,
        };
        keep_cache_of(&engine.home, &compiler);
        for (index, verdict) in engine.run(&targets, &jobs, request.workers, &recorder)? {
            let (file, mutant) = jobs[index];
            results[file][mutant] = Some(verdict);
        }
    }
    Ok(Tested { targets, results })
}

/// What a project that sets nextest up says of its tests, if nextest is there to run them. Such
/// tests may fail beside each other under `cargo test`, which has no such limits.
fn nextest_limits(
    workspace: &Workspace,
    build_root: &Path,
) -> Result<Option<limits::Settings>, String> {
    let path = workspace.root.join(nextest::CONFIG);
    if !path.is_file() || !nextest::is_wanted(workspace, build_root)? {
        return Ok(None);
    }
    assert!(
        path.starts_with(&workspace.root),
        "it is the workspace's own"
    );
    let shown = path.display();
    let text = std::fs::read_to_string(&path).map_err(|error| format!("{shown}: {error}"))?;
    let limits = limits::settings(&text).map_err(|error| format!("{shown}: {error}"))?;
    assert!(limits.rules.iter().all(|rule| !rule.filter.is_empty()));
    Ok(Some(limits))
}

/// The verdicts that earlier runs left, where they still hold.
fn reused(saved: &Saved, recorder: &Recorder<'_>, targets: &[Target]) -> Results {
    let mut results: Results = Vec::with_capacity(targets.len());
    for target in targets {
        let known = |mutant: &Mutant| {
            let verdict = saved.get(&target.path, mutant)?;
            recorder.reused(target, mutant, &verdict);
            Some(verdict)
        };
        results.push(target.mutants.iter().map(known).collect());
    }
    assert_eq!(results.len(), targets.len());
    let pairs = || results.iter().zip(targets);
    assert!(pairs().all(|(found, target)| found.len() == target.mutants.len()));
    results
}

/// The package that each target is in. One whose file no test of the workspace can notice,
/// such as another build's, loses its mutants, and gets an empty name.
fn owners(workspace: &Workspace, build_root: &Path, targets: &mut [Target]) -> Vec<String> {
    let mut packages = Vec::with_capacity(targets.len());
    for target in targets.iter_mut() {
        let path = build_root.join(&target.path);
        match owner(workspace, &path) {
            Ok(package) => packages.push(package.name.clone()),
            Err(reason) => {
                if !target.mutants.is_empty() {
                    eprintln!("guardian: {} is {reason}, so it isn't mutated", target.path);
                }
                target.mutants.clear();
                packages.push(String::new());
            }
        }
    }
    assert_eq!(packages.len(), targets.len());
    let mut pairs = packages.iter().zip(targets.iter());
    assert!(pairs.all(|(name, target)| !name.is_empty() || target.mutants.is_empty()));
    packages
}

/// The package whose tests can notice a change to the file at `path`, or what it is instead.
fn owner<'a>(workspace: &'a Workspace, path: &Path) -> Result<&'a Package, &'static str> {
    let package = workspace
        .owner(path)
        .ok_or("in no package of this workspace")?;
    let manifest = workspace.root.join(&package.manifest);
    let folder = manifest.parent().unwrap_or(&workspace.root);
    assert!(
        path.starts_with(folder),
        "a package's folder holds its files"
    );
    let inside = crate::read::inside(path, folder);
    if inside == Path::new("build.rs") {
        return Err("a build script");
    }
    if inside.starts_with("examples") || inside.starts_with("benches") {
        return Err("an example or a benchmark");
    }
    Ok(package)
}

/// Takes the mutants from the files that only tests compile: a change there tests the tests.
fn leave_out_test_support(build_root: &Path, targets: &mut [Target]) -> Result<(), String> {
    let project = Project::containing(build_root);
    assert!(build_root.starts_with(&project.root));
    let prefix = project
        .relative(build_root)
        .unwrap_or_else(|| ".".to_owned());
    let mut support = BTreeSet::new();
    for path in project.sources(&[prefix])? {
        let path = project.root.join(path);
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        for module in mutants::test_modules(&text) {
            support.extend(module_files(&path, &module));
        }
    }
    assert!(support.iter().all(|path| path.is_absolute()));
    for target in targets.iter_mut() {
        let path = build_root.join(&target.path);
        let is_support = path.ancestors().any(|part| support.contains(part));
        if is_support && !target.mutants.is_empty() {
            eprintln!(
                "guardian: only tests use {}, so it isn't mutated",
                target.path
            );
            target.mutants.clear();
        }
    }
    Ok(())
}

/// Where the module `name` that the file at `path` declares can be: its file, or the folder
/// with it and its own modules.
fn module_files(path: &Path, name: &str) -> Vec<PathBuf> {
    assert!(!name.is_empty(), "a module has a name");
    assert!(path.file_stem().is_some(), "{}", path.display());
    let folder = path.parent().unwrap_or(path);
    if Path::new(name).extension().is_some() {
        return vec![folder.join(name)]; // Named by `#[path]`.
    }
    let stem = path.file_stem().unwrap_or_default();
    let is_root = ["lib", "main", "mod"].iter().any(|root| stem == *root);
    let folder = if is_root {
        folder.to_path_buf()
    } else {
        folder.join(stem)
    };
    vec![folder.join(format!("{name}.rs")), folder.join(name)]
}

/// What each kept result goes by: its package's hash, since only that package's tests run, or
/// the whole workspace's when the project's own command can run any.
fn depends(
    workspace: &Workspace,
    targets: &[Target],
    packages: &[String],
    is_configured: bool,
) -> Depends {
    assert_eq!(targets.len(), packages.len());
    let inputs = match inputs::read(workspace) {
        Ok(inputs) => inputs,
        Err(reason) => {
            eprintln!("guardian: {reason}, so no result is kept");
            return Depends::Files(BTreeMap::new());
        }
    };
    if is_configured {
        return Depends::Everything(inputs.whole);
    }
    let pairs = targets.iter().zip(packages);
    let by_file = pairs.filter_map(|(target, package)| {
        let hash = inputs.packages.get(package)?;
        Some((target.path.clone(), hash.clone()))
    });
    let by_file: BTreeMap<String, String> = by_file.collect();
    assert!(by_file.len() <= targets.len());
    Depends::Files(by_file)
}

/// Removes the cache that another compiler built.
fn keep_cache_of(home: &Path, compiler: &str) {
    let path = home.join(CACHE_COMPILER);
    assert!(!path.starts_with(home.join(CACHE)), "the cache goes");
    if std::fs::read_to_string(&path).is_ok_and(|built| built == compiler) {
        return;
    }
    remove_directory(&home.join(CACHE));
    if let Err(error) = replace(&path, compiler) {
        eprintln!("guardian: {}: {error}", path.display());
    }
}

/// How one package's mutants are tested.
#[derive(Debug, Clone)]
struct Tests {
    /// Compiles the tests. None for a command of the project's own, which does both.
    build: Option<Vec<String>>,
    run: Vec<String>,
    /// How long `run` may take.
    limit: Duration,
    /// There is no test in it, so no mutant of the package can be caught.
    is_empty: bool,
}

struct Engine<'a> {
    build_root: &'a Path,
    /// Whose `.guardian` holds the cache and the copies.
    home: PathBuf,
    /// The build root, from the workspace's root.
    inner: &'a Path,
    workspace: &'a Workspace,
    /// The package of each target.
    packages: &'a [String],
    configured: Option<Vec<String>>,
    /// What `.config/nextest.toml` says, where nextest runs the tests.
    limits: Option<limits::Settings>,
    /// Held while tests with such limits run in a copy, as nextest knows of its own run only.
    alone: Mutex<()>,
    /// `[mutate] recheck = "all"`: a mutant the combined build missed is built by itself too.
    rechecks_all: bool,
}

impl Engine<'_> {
    /// Tests each job by itself, each worker in its own copy. Returns each job's place in
    /// `jobs` with its verdict.
    fn run(
        &self,
        targets: &[Target],
        jobs: &[(usize, usize)],
        workers: usize,
        recorder: &Recorder<'_>,
    ) -> Result<Vec<(usize, Verdict)>, String> {
        assert_ne!(jobs, []);
        assert_eq!(targets.len(), self.packages.len());
        let workers = workers.clamp(1, jobs.len());
        progress::phase("running the unchanged tests in a copy", 0.0);
        let cache = self.home.join(CACHE);
        let first = self.copies(0..1)?;
        let mut tests: BTreeMap<&str, Tests> = BTreeMap::new();
        for &(file, _) in jobs {
            let package = self.packages[file].as_str();
            if !tests.contains_key(package) {
                tests.insert(package, self.baseline(&first[0], &cache, package)?);
            }
        }
        // Only now does the first copy get its own build: the cache holds no mutant's.
        clone_cache(&cache, &languages::copy_cache(LANGUAGE, &first[0]));
        let is_tested = |place: &usize| !tests[self.packages[jobs[*place].0].as_str()].is_empty;
        let (tested, untested): (Vec<usize>, Vec<usize>) = (0..jobs.len()).partition(is_tested);
        if tested.is_empty() {
            return Err(super::NO_TESTS.to_owned());
        }
        let left: Vec<(usize, usize)> = tested.iter().map(|&place| jobs[place]).collect();
        let found = self.run_tested(targets, &left, &tests, first, workers, recorder)?;
        let found = found.into_iter().map(|(at, verdict)| (tested[at], verdict));
        let mut verdicts: Vec<(usize, Verdict)> = found.collect();
        for place in untested {
            let (file, mutant) = jobs[place];
            let verdict = Verdict::of(Outcome::NoCoverage);
            recorder.found(&targets[file], &targets[file].mutants[mutant], &verdict);
            verdicts.push((place, verdict));
        }
        assert_eq!(verdicts.len(), jobs.len());
        Ok(verdicts)
    }

    /// Tests each job of a package that has tests. The `first` copy has its own build.
    fn run_tested(
        &self,
        targets: &[Target],
        jobs: &[(usize, usize)],
        tests: &BTreeMap<&str, Tests>,
        first: Vec<PathBuf>,
        workers: usize,
        recorder: &Recorder<'_>,
    ) -> Result<Vec<(usize, Verdict)>, String> {
        assert_ne!(jobs, []);
        let workers = workers.clamp(1, jobs.len());
        let decided = combined::run(self, targets, jobs, tests, workers, recorder);
        assert_eq!(decided.len(), jobs.len());
        // Each job left to build by itself, by its place in `jobs`.
        let places: Vec<usize> = (0..jobs.len())
            .filter(|&at| decided[at].is_none())
            .collect();
        let left: Vec<(usize, usize)> = places.iter().map(|&at| jobs[at]).collect();
        let mut verdicts: Vec<(usize, Verdict)> = decided
            .into_iter()
            .enumerate()
            .filter_map(|(index, verdict)| Some((index, verdict?)))
            .collect();
        if left.is_empty() {
            return Ok(verdicts);
        }
        let workers = workers.clamp(1, left.len());
        let mut copies = first;
        if workers > copies.len() {
            progress::phase("copying the build for each worker", 0.0);
        }
        copies.extend(self.copies(1..workers)?);
        self.share_lock_file(&copies)?;
        assert_eq!(copies.len(), workers);
        let alone = self.test_each(targets, &left, tests, &copies, recorder);
        verdicts.extend(
            alone
                .into_iter()
                .map(|(index, verdict)| (places[index], verdict)),
        );
        assert_eq!(verdicts.len(), jobs.len());
        Ok(verdicts)
    }

    /// Takes each job to the next worker that is free, one worker in each copy.
    fn test_each(
        &self,
        targets: &[Target],
        jobs: &[(usize, usize)],
        tests: &BTreeMap<&str, Tests>,
        copies: &[PathBuf],
        recorder: &Recorder<'_>,
    ) -> Vec<(usize, Verdict)> {
        assert!((1..=jobs.len()).contains(&copies.len()));
        assert!(jobs.iter().all(|&(file, _)| file < targets.len()));
        eprintln!(
            "guardian: {} mutant(s) one by one, {} worker(s). Each is a build of its package \
             and a run of its tests, so this can take a while",
            jobs.len(),
            copies.len()
        );
        let work = u32::try_from(jobs.len()).map_or(f64::MAX, f64::from);
        progress::phase("building and testing each mutant", work);
        progress::at_once(u32::try_from(copies.len()).map_or(0.0, f64::from));
        let next = AtomicUsize::new(0);
        let worker = |copy: &Path| {
            let mut finished: Vec<(usize, Verdict)> = Vec::new();
            for _ in 0..jobs.len() {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(&(file, mutant)) = jobs.get(index) else {
                    break;
                };
                let (target, tests) = (&targets[file], &tests[self.packages[file].as_str()]);
                let mutant = &target.mutants[mutant];
                let verdict = Verdict::of(self.test(copy, target, mutant, tests));
                recorder.found(target, mutant, &verdict);
                progress::worked(1.0);
                finished.push((index, verdict));
            }
            finished
        };
        std::thread::scope(|scope| {
            let handles: Vec<_> = copies
                .iter()
                .map(|copy| scope.spawn(|| worker(copy)))
                .collect();
            let finished = handles.into_iter();
            finished
                .flat_map(|handle| handle.join().expect("a mutation worker doesn't panic"))
                .collect()
        })
    }

    /// Copies of the workspace, named by these numbers. The first has no build yet, as the
    /// unchanged tests run in it and build in the cache.
    fn copies(&self, numbers: std::ops::Range<usize>) -> Result<Vec<PathBuf>, String> {
        let is_first = numbers.start == 0;
        let names: Vec<String> = numbers.map(|number| number.to_string()).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        self.copies_named(&names, !is_first)
    }

    /// Copies of the workspace with these names, each with a clone of the cache if `cached`.
    fn copies_named(&self, names: &[&str], cached: bool) -> Result<Vec<PathBuf>, String> {
        let cache = self.home.join(CACHE);
        let source = CopySource {
            root: &self.workspace.root,
            work: &self.home.join(super::WORK_ROOT),
            cache: cached.then_some(cache.as_path()),
            skipped: std::slice::from_ref(&self.workspace.target_directory),
        };
        let copies = copies_from(LANGUAGE, &source, names)?;
        assert_eq!(copies.len(), names.len());
        for copy in &copies {
            assert!(copy.starts_with(source.work));
            self.name_outside_paths(copy)?;
        }
        Ok(copies)
    }

    /// A path in a manifest that leaves the workspace, such as `../lib`, leads elsewhere from
    /// a copy, so it is written out in full there.
    fn name_outside_paths(&self, copy: &Path) -> Result<(), String> {
        let root = &self.workspace.root;
        let manifests = self.workspace.packages.iter();
        let mut manifests: BTreeSet<&Path> = manifests.map(|p| p.manifest.as_path()).collect();
        manifests.insert(Path::new(BUILD_FILE));
        assert!(copy.starts_with(&self.home), "only copies are changed");
        assert_ne!(copy, root, "only copies are changed");
        for manifest in manifests {
            let (from, to) = (root.join(manifest), copy.join(manifest));
            let text = std::fs::read_to_string(&from)
                .map_err(|error| format!("{}: {error}", from.display()))?;
            let named = with_outside_paths(&text, from.parent().unwrap_or(root), root);
            if named != text {
                std::fs::write(&to, named).map_err(|error| format!("{}: {error}", to.display()))?;
                keep_time(&from, &to);
            }
        }
        Ok(())
    }

    /// A project with no `Cargo.lock` gets one in the first copy, so that every copy has the
    /// same dependencies.
    fn share_lock_file(&self, copies: &[PathBuf]) -> Result<(), String> {
        let [first, others @ ..] = copies else {
            return Ok(());
        };
        if self.workspace.has_lock {
            return Ok(());
        }
        let lock = first.join(LOCK_FILE);
        assert!(!others.contains(first), "each worker has a copy of its own");
        for other in others {
            std::fs::copy(&lock, other.join(LOCK_FILE))
                .map_err(|error| format!("{}: {error}", lock.display()))?;
        }
        Ok(())
    }

    fn tests_of(&self, package: &str) -> Tests {
        assert!(!package.is_empty(), "only a package's files have mutants");
        if let Some(command) = &self.configured {
            assert!(!command.is_empty(), "the settings refuse an empty command");
            return Tests {
                build: None,
                run: command.clone(),
                limit: COMMAND_MIN,
                is_empty: false,
            };
        }
        let locking = self.workspace.locking();
        let with_flags = |words: &[&str]| -> Vec<String> {
            let words = words.iter().chain(locking);
            words.map(|&word| word.to_owned()).collect()
        };
        let build = with_flags(&["cargo", "test", "-p", package, "--no-run"]);
        let run = if self.limits.is_some() {
            with_flags(&[
                "cargo",
                "nextest",
                "run",
                "--no-tests",
                "pass",
                "-p",
                package,
            ])
        } else {
            with_flags(&["cargo", "test", "-p", package])
        };
        Tests {
            build: Some(build),
            run,
            limit: TESTS_MIN,
            is_empty: false,
        }
    }

    /// Runs a package's unchanged tests in `copy`, building in the cache, and works out how
    /// long they may take.
    fn baseline(&self, copy: &Path, cache: &Path, package: &str) -> Result<Tests, String> {
        let members: Vec<&str> = self
            .workspace
            .packages
            .iter()
            .map(|member| member.name.as_str())
            .collect();
        assert!(members.contains(&package), "{package} is a member");
        programs::seed(&self.workspace.target_directory, cache, &members)?;
        let mut tests = self.tests_of(package);
        if let Some(build) = &tests.build {
            self.unchanged(copy, cache, build)?;
        }
        let took = self.unchanged(copy, cache, &tests.run)?;
        tests.limit = if tests.build.is_some() {
            (took * TESTS_FACTOR).max(TESTS_MIN)
        } else {
            (took * COMMAND_FACTOR).max(COMMAND_MIN)
        };
        if tests.build.is_some() {
            let output = std::fs::read_to_string(self.build_root.join(BASELINE_LOG));
            tests.is_empty = output.is_ok_and(|output| nextest::ran_nothing(&output));
        }
        assert!(tests.limit >= TESTS_MIN);
        Ok(tests)
    }

    /// A command in a copy. One of guardian's own is cargo's, and is told to build in `target`;
    /// the project's own is told by variables, as it can be anything.
    fn command(&self, copy: &Path, target: &Path, argv: &[String]) -> Command {
        assert_ne!(argv.len(), 0, "a command names a program");
        assert!(target.starts_with(&self.home));
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]).current_dir(copy.join(self.inner));
        if self.configured.is_none() {
            command.args(cargo::building_in(target));
        }
        command
    }

    /// Runs a command that must pass before anything is changed, and returns its time.
    fn unchanged(&self, copy: &Path, cache: &Path, argv: &[String]) -> Result<Duration, String> {
        assert_ne!(argv.len(), 0, "a command names a program");
        assert_ne!(copy, self.workspace.root, "the project isn't built in");
        let log = self.build_root.join(BASELINE_LOG);
        let mut command = self.command(copy, cache, argv);
        if self.configured.is_some() {
            command.envs(languages::cache_environment(LANGUAGE, cache));
        }
        let started = Instant::now();
        let ended = crate::process::run_logged(&mut command, &log, crate::process::idle_limit());
        let took = started.elapsed();
        let (what, silent) = match ended {
            Ended::Exited(status) if status.success() => return Ok(took),
            Ended::Exited(_) => ("fail", None),
            Ended::Silent(quiet) => ("hang", Some(quiet)),
            Ended::NotRun(error) => return Err(format!("{}: {error}", argv[0])),
        };
        Err(format!(
            "the tests {what} before any change, in a copy of the project without `.git` (`{}`); \
             fix them first.\n{}",
            argv.join(" "),
            crate::check::failure_detail(LANGUAGE, &log, silent)
        ))
    }

    /// Writes one mutant into the worker's copy, tests it there, and puts the file back.
    fn test(&self, copy: &Path, target: &Target, mutant: &Mutant, tests: &Tests) -> Outcome {
        let path = copy.join(self.inner).join(&target.path);
        let mutated = format!(
            "{}{}{}",
            &target.text[..mutant.start],
            mutant.replacement,
            &target.text[mutant.end..]
        );
        assert!(path.starts_with(copy), "the project isn't changed");
        assert_ne!(mutated, target.text, "a mutant changes something");
        if let Err(error) = std::fs::write(&path, mutated) {
            eprintln!("guardian: {}: {error}", path.display());
            return Outcome::NoCompile;
        }
        let outcome = self.build_and_run(copy, tests);
        if let Err(error) = std::fs::write(&path, &target.text) {
            eprintln!("guardian: couldn't restore {}: {error}", path.display());
        }
        outcome
    }

    fn build_and_run(&self, copy: &Path, tests: &Tests) -> Outcome {
        assert_ne!(tests.run.len(), 0, "a command names a program");
        assert!(tests.limit >= TESTS_MIN);
        let errors = copy.with_extension("stderr");
        let target = languages::copy_cache(LANGUAGE, copy);
        let Some(compile) = &tests.build else {
            let mut command = self.command(copy, &target, &tests.run);
            return run_command(LANGUAGE, copy, &mut command, tests.limit, &errors).0;
        };
        let run = |argv: &[String], limit: Duration| {
            run_timed(
                LANGUAGE,
                &mut self.command(copy, &target, argv),
                limit,
                &errors,
            )
        };
        let (built, output) = run(compile, crate::process::idle_limit());
        if built != Outcome::Survived {
            if built != Outcome::NoCompile {
                let last = output.lines().last().unwrap_or("it ran out of time");
                eprintln!("guardian: cargo couldn't build a mutant: {last}");
            }
            return Outcome::NoCompile;
        }
        let is_limited = self
            .limits
            .as_ref()
            .is_some_and(|limits| !limits.rules.is_empty());
        let _alone = is_limited.then(|| self.alone.lock().unwrap_or_else(PoisonError::into_inner));
        let (outcome, _) = run(&tests.run, tests.limit);
        // It compiled, so what the tests print about compiling is their own.
        if outcome == Outcome::NoCompile {
            return Outcome::Caught;
        }
        outcome
    }
}

/// A manifest with each quoted path that leads from `folder` out of `root`, to something that
/// is there, in full.
fn with_outside_paths(text: &str, folder: &Path, root: &Path) -> String {
    const START: &str = "\"..";
    assert!(folder.starts_with(root));
    let mut named = String::with_capacity(text.len());
    let mut copied = 0;
    for (at, _) in text.match_indices(START) {
        let start = at + 1;
        let Some(length) = text[start..].find('"') else {
            break;
        };
        let end = start + length;
        let Ok(path) = folder.join(&text[start..end]).canonicalize() else {
            continue; // Not a path, or the build fails the same way in the project.
        };
        assert!(
            start > copied,
            "a match begins after the last path's closing quote"
        );
        if !path.starts_with(root) {
            named.push_str(&text[copied..start]);
            named.push_str(&path.to_string_lossy());
            copied = end;
        }
    }
    named.push_str(&text[copied..]);
    assert!(copied <= text.len());
    named
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A workspace in `dir` with one package, `app`, in a folder of that name.
    fn workspace(dir: &crate::testing::TempDir) -> Workspace {
        dir.write("app/Cargo.toml", "[package]\nname = \"app\"\n");
        Workspace {
            root: dir.path().to_path_buf(),
            packages: vec![Package {
                name: "app".to_owned(),
                manifest: PathBuf::from("app/Cargo.toml"),
                has_own_lints: false,
                has_own_harness: false,
                needs: Vec::new(),
                targets: Vec::new(),
            }],
            is_workspace: true,
            has_release_safe: false,
            has_lock: true,
            target_directory: dir.path().join("target"),
            outside: Vec::new(),
        }
    }

    /// The tests notice a change to a package's own code, but not to what they don't build.
    #[test]
    fn only_code_the_tests_build_has_an_owner() {
        let dir = crate::testing::TempDir::new("mutate-owner");
        let workspace = workspace(&dir);
        let of = |path: &str| owner(&workspace, &dir.path().join(path)).map(|one| &*one.name);
        assert_eq!(of("app/src/lib.rs"), Ok("app"));
        assert_eq!(of("app/src/build.rs"), Ok("app"));
        assert_eq!(of("app/build.rs"), Err("a build script"));
        assert_eq!(of("app/examples/a.rs"), Err("an example or a benchmark"));
        assert_eq!(of("app/benches/a.rs"), Err("an example or a benchmark"));
        assert!(of("other/src/lib.rs").is_err());
    }

    /// A result in a package goes by that package's files, and one under the project's own command
    /// by everything.
    #[test]
    fn results_depend_on_their_own_package() {
        let dir = crate::testing::TempDir::new("mutate-depends");
        dir.git(&["init", "-q"]);
        let mut workspace = workspace(&dir);
        let mut other = workspace.packages[0].clone();
        other.name = "other".to_owned();
        other.manifest = PathBuf::from("other/Cargo.toml");
        workspace.packages.push(other);
        let target = |path: &str| Target {
            path: path.to_owned(),
            text: String::new(),
            mutants: Vec::new(),
        };
        let targets = [target("app/src/lib.rs"), target("other/src/lib.rs")];
        let packages = ["app".to_owned(), "other".to_owned()];
        let hashes = |is_configured| match depends(&workspace, &targets, &packages, is_configured) {
            Depends::Files(by_file) => by_file.into_values().collect::<Vec<String>>(),
            Depends::Everything(hash) => vec![hash],
            Depends::On { .. } => Vec::new(),
        };
        let (each, whole) = (hashes(false), hashes(true));
        assert_eq!((each.len(), whole.len()), (2, 1));
        dir.write("other/src/lib.rs", "// new");
        let after = hashes(false);
        assert_eq!(after[0], each[0]);
        assert_ne!(after[1], each[1]);
        assert_ne!(hashes(true), whole);
    }

    /// A cache another compiler built goes; one of this compiler's stays.
    #[test]
    fn the_cache_is_kept_for_its_compiler() {
        let dir = crate::testing::TempDir::new("mutate-cache");
        let built = dir.path().join(CACHE).join("built");
        dir.write(&format!("{CACHE}/built"), "");
        keep_cache_of(dir.path(), "rustc 1");
        assert!(!built.exists(), "nothing says which compiler built it");
        dir.write(&format!("{CACHE}/built"), "");
        keep_cache_of(dir.path(), "rustc 1");
        assert!(built.exists());
        keep_cache_of(dir.path(), "rustc 2");
        assert!(!built.exists());
    }

    /// The mutants of a module that only tests compile go, and no others.
    #[test]
    fn test_support_is_left_out() {
        let dir = crate::testing::TempDir::new("mutate-support");
        dir.git(&["init", "-q"]);
        dir.write("guardian.toml", "languages = [\"rust\"]\n");
        dir.write("src/lib.rs", "#[cfg(test)]\nmod testing;\n");
        let text = "fn f(a: u8) -> u8 { a + 2 }\n";
        dir.write("src/testing.rs", text);
        dir.write("notes.zig", "#[cfg(test)]\nmod lib;\n");
        let target = |path: &str| Target {
            path: path.to_owned(),
            text: text.to_owned(),
            mutants: mutants::mutants(path, text),
        };
        let mut targets = [target("src/lib.rs"), target("src/testing.rs")];
        leave_out_test_support(dir.path(), &mut targets).expect("the sources are listed");
        assert_eq!(targets[0].mutants.len(), 1);
        assert_eq!(targets[1].mutants, []);
    }

    /// Only a path that leaves the workspace is written out; one that stays inside leads to
    /// the copy's own file.
    #[test]
    fn outside_paths_are_written_out() {
        let dir = crate::testing::TempDir::new("outside-paths");
        dir.write("lib/Cargo.toml", "");
        dir.write("app/b/Cargo.toml", "");
        dir.write("app/a/Cargo.toml", "");
        let root = dir.path().join("app");
        let text = "b = { path = \"../b\" }\nlib = { path = \"../../lib\" }\nx = \"../../none\"\n";
        let named = with_outside_paths(text, &root.join("a"), &root);
        let lib = dir.path().join("lib");
        assert_eq!(
            named,
            text.replace("../../lib", &lib.to_string_lossy()),
            "only `lib` is outside"
        );
        assert_eq!(with_outside_paths("a = \"..", &root, &root), "a = \"..");
    }

    /// A module is beside the crate's root, and in a folder named after any other file.
    #[test]
    fn test_modules_are_looked_for_where_rustc_does() {
        let files = |path: &str, name: &str| module_files(Path::new(path), name);
        let both = |file: &str, folder: &str| vec![PathBuf::from(file), PathBuf::from(folder)];
        assert_eq!(files("src/lib.rs", "t"), both("src/t.rs", "src/t"));
        assert_eq!(files("src/a/mod.rs", "t"), both("src/a/t.rs", "src/a/t"));
        assert_eq!(files("src/a.rs", "t"), both("src/a/t.rs", "src/a/t"));
        assert_eq!(files("src/a.rs", "x/y.rs"), [PathBuf::from("src/x/y.rs")]);
    }
}
