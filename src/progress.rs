//! What a long command is doing, for whoever waits for it: each step's name and time, a line
//! every ten seconds while mutants run, one for each step every thirty with the last line of
//! its output and how long it has been quiet, and the same in `.guardian/progress.txt` for another
//! process to read. It also sees to an orderly end when guardian is asked to stop.
//!
//! S13 exception: progress goes to standard error, which isn't buffered, so it shows at once
//! in a file or a pipe too.
//!
//! R3 exception: guardian is a short-lived tool. It allocates what each file and command
//! needs, and the operating system takes it all back when it exits.

use crate::report::append;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub const FILE: &str = ".guardian/progress.txt";
/// The status of a run that was stopped before its end.
const STOPPED: &str = "INCOMPLETE";
/// How often a line is printed while mutants run.
const LINE_INTERVAL: Duration = Duration::from_secs(10);
/// How often each step under way gets a line.
const STEPS_INTERVAL: Duration = Duration::from_secs(30);
/// A step that has printed nothing for this long is said to be quiet.
const QUIET_MIN: Duration = Duration::from_secs(30);
/// How often the file is written.
const FILE_INTERVAL: Duration = Duration::from_secs(2);
/// How often a signal is looked for.
const SIGNAL_INTERVAL: Duration = Duration::from_millis(50);

/// What became of a mutant, for the count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Caught,
    TimedOut,
    NoCompile,
    Survived,
}

/// Mutation testing under way.
#[derive(Debug)]
struct Mutation {
    started: Instant,
    phase: String,
    phase_started: Instant,
    /// The phase's work, in seconds of testing or in mutants; 0 when it can't be told.
    work: f64,
    work_done: f64,
    /// When the last of it was done, from the start of the phase.
    worked_after: Duration,
    /// How much must be done before the time left can be told.
    work_known: f64,
    /// A guess at the seconds that later phases take.
    later: f64,
    total: usize,
    reused: usize,
    caught: usize,
    timed_out: usize,
    no_compile: usize,
    survivors: Vec<String>,
    /// Those with no result yet.
    untried: Vec<String>,
    /// The tests or other pieces of this phase that are done, of how many. None when they
    /// aren't counted.
    pieces: Option<(usize, usize)>,
    /// Those under way, by name.
    under_way: Vec<(String, Instant)>,
}

/// A command under way whose output goes to a log.
#[derive(Debug)]
struct Logged {
    log: PathBuf,
    /// When it last printed something.
    printed: Instant,
}

/// The project a partial report is for, and what its first lines say.
#[derive(Debug, Clone)]
pub struct Partial {
    pub path: PathBuf,
    pub header: String,
    /// The steps that have finished, as the whole report would have them, in its order. Four
    /// lines of steps go on beside each other.
    pub steps: [String; 4],
}

#[derive(Debug)]
struct State {
    /// Where `.guardian` is. None when nothing long is running.
    root: Option<PathBuf>,
    started: Instant,
    /// Those under way: fuzzing goes on beside the others.
    steps: Vec<(String, Instant)>,
    /// The commands of those steps.
    commands: Vec<Logged>,
    mutation: Option<Mutation>,
    partial: Option<Partial>,
    /// Folders to remove when stopped.
    copies: Option<PathBuf>,
    last_line: Instant,
    last_steps: Instant,
}

// R6 exception: a signal can stop guardian at any point, and needs what to report and clean up.
static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Changes the state, when a command that keeps one is running.
fn change(with: impl FnOnce(&mut State)) {
    if let Some(state) = state().as_mut() {
        with(state);
    }
}

/// One long command, until it is dropped.
#[derive(Debug)]
pub struct Watch {
    root: PathBuf,
    _run: crate::process::Run,
}

impl Watch {
    /// Starts watching: signals are caught from here on, and what a killed run left is stopped.
    pub fn begin(root: &Path) -> Result<Watch, String> {
        let run = crate::process::Run::begin(root)?;
        crate::git::ignore_own_folder(root);
        let now = Instant::now();
        *state() = Some(State {
            root: Some(root.to_path_buf()),
            started: now,
            steps: Vec::new(),
            commands: Vec::new(),
            mutation: None,
            partial: None,
            copies: None,
            last_line: now,
            last_steps: now,
        });
        crate::process::catch_signals();
        std::thread::spawn(watch);
        Ok(Watch {
            root: root.to_path_buf(),
            _run: run,
        })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let last = state().take().map(|mut state| {
            state.steps.clear();
            state.text("finished")
        });
        if let Some(text) = last {
            write(&self.root, &text);
        }
    }
}

/// Looks for signals, and reports, until the command is over.
fn watch() {
    let mut last_file: Option<Instant> = None;
    // R2 exception: ends when the command does, which takes the state away.
    loop {
        if let Some(signal) = crate::process::signal() {
            interrupted(signal);
        }
        {
            let mut held = state();
            let Some(state) = held.as_mut() else {
                return;
            };
            if state.mutation.is_some() && state.last_line.elapsed() >= LINE_INTERVAL {
                state.print_line();
            }
            if state.last_steps.elapsed() >= STEPS_INTERVAL {
                state.print_steps();
            }
            if last_file.is_none_or(|last| last.elapsed() >= FILE_INTERVAL) {
                last_file = Some(Instant::now());
                state.write("running");
            }
        }
        std::thread::sleep(SIGNAL_INTERVAL);
    }
}

/// Stops everything, says how far it got, and ends guardian as the signal would have.
fn interrupted(signal: i32) -> ! {
    crate::process::stop_all();
    if let Some(state) = state().as_ref() {
        eprintln!("guardian: stopped by signal {signal}; INCOMPLETE");
        if let Some(mutation) = &state.mutation {
            eprintln!("guardian: {}", mutation.line());
            if !mutation.untried.is_empty() {
                let count = mutation.untried.len();
                eprintln!("guardian: {count} mutant(s) not tried; {FILE} lists them");
            }
        }
        state.write(STOPPED);
        if let Some(partial) = &state.partial {
            let text = state.partial_report(partial);
            if let Err(error) = crate::mutate::replace(&partial.path, &text) {
                eprintln!("guardian: {}: {error}", partial.path.display());
            }
        }
        if let Some(copies) = &state.copies {
            crate::mutate::remove_directory(copies);
        }
        if let Some(root) = &state.root {
            crate::process::forget_run(root);
        }
    }
    std::process::exit(128 + signal);
}

impl State {
    fn text(&self, status: &str) -> String {
        let mut text = format!(
            "status: {status}\nprocess: {}\nelapsed: {}\n",
            std::process::id(),
            shown(self.started.elapsed())
        );
        for (name, started) in &self.steps {
            let step = self.step_line(name, *started);
            append(&mut text, format_args!("step: {step}\n"));
        }
        if let Some(mutation) = &self.mutation {
            append(&mut text, format_args!("{}\n", mutation.line()));
            for survivor in &mutation.survivors {
                append(&mut text, format_args!("survived: {survivor}\n"));
            }
            if status == STOPPED {
                for mutant in &mutation.untried {
                    append(&mut text, format_args!("not tried: {mutant}\n"));
                }
            }
        }
        text
    }

    fn write(&self, status: &str) {
        if let Some(root) = &self.root {
            write(root, &self.text(status));
        }
    }

    fn print_line(&mut self) {
        self.last_line = Instant::now();
        if let Some(mutation) = &self.mutation {
            eprintln!("guardian: {}", mutation.line());
        }
    }

    /// A line for each step under way. Mutation testing has its own, unless a command of its
    /// own is running.
    fn print_steps(&mut self) {
        self.last_steps = Instant::now();
        for (name, started) in &self.steps {
            let has_line = name == "mutate" && self.mutation.is_some();
            if !has_line || self.command_of(name).is_some() {
                eprintln!("guardian: {}", self.step_line(name, *started));
            }
        }
    }

    /// The command that a step is running: its log is named after the step.
    fn command_of(&self, step: &str) -> Option<&Logged> {
        let name = step.split(" (`").next().unwrap_or(step);
        let log = crate::check::log_name(name);
        assert!(!log.is_empty(), "every step has a name");
        self.commands.iter().find(|command| {
            let file = command.log.file_name().unwrap_or_default();
            file.to_string_lossy().starts_with(&log)
        })
    }

    /// A step's name and time, the last line it printed, and what it is at if it is quiet.
    fn step_line(&self, step: &str, started: Instant) -> String {
        let name = step.split(" (`").next().unwrap_or(step);
        let mut line = format!("{name}, {}", shown(started.elapsed()));
        let Some(command) = self.command_of(step) else {
            return line;
        };
        let tail = crate::stall::tail(&command.log);
        if let Some(last) = crate::stall::last_line(&tail) {
            append(&mut line, format_args!(": {last}"));
        }
        let quiet = command.printed.elapsed();
        if quiet >= QUIET_MIN {
            let doing = crate::stall::doing(&tail).words().0;
            append(
                &mut line,
                format_args!(" (quiet for {}: {doing})", shown(quiet)),
            );
        }
        assert!(!line.contains('\n'), "{line}");
        line
    }

    /// The report of a run that was stopped. Only `result: pass` is a pass.
    fn partial_report(&self, partial: &Partial) -> String {
        let mut text = format!(
            "{}result: INCOMPLETE\n{}",
            partial.header,
            partial.steps.concat()
        );
        for (name, _) in &self.steps {
            append(
                &mut text,
                format_args!("{name}: INCOMPLETE: stopped before it ended\n"),
            );
        }
        if let Some(mutation) = &self.mutation {
            append(&mut text, format_args!("  {}\n", mutation.line()));
            for survivor in &mutation.survivors {
                append(&mut text, format_args!("  survived so far: {survivor}\n"));
            }
        }
        text
    }
}

fn write(root: &Path, text: &str) {
    let path = root.join(FILE);
    if let Err(error) = crate::mutate::replace(&path, text) {
        eprintln!("guardian: {}: {error}", path.display());
    }
}

impl Mutation {
    fn done(&self) -> usize {
        self.caught + self.timed_out + self.no_compile + self.survivors.len()
    }

    fn line(&self) -> String {
        let mut line = format!(
            "mutate: {} / {} done, {} caught, {} survived, {} timed out",
            self.done(),
            self.total,
            self.caught + self.timed_out,
            self.survivors.len(),
            self.timed_out,
        );
        if self.no_compile > 0 {
            append(
                &mut line,
                format_args!(", {} did not compile", self.no_compile),
            );
        }
        if self.reused > 0 {
            append(
                &mut line,
                format_args!(", {} kept from before", self.reused),
            );
        }
        append(
            &mut line,
            format_args!(
                "; {} elapsed; {}",
                shown(self.started.elapsed()),
                self.phase
            ),
        );
        if let Some((done, total)) = self.pieces {
            append(&mut line, format_args!(", {done} of {total}"));
        }
        if let Some((name, started)) = self.under_way.first() {
            // They are in the order they started, so this one has taken the longest.
            append(
                &mut line,
                format_args!(", on `{name}` for {}", shown(started.elapsed())),
            );
        }
        if let Some(left) = self.left() {
            append(&mut line, format_args!(", about {} left", shown(left)));
        }
        line
    }

    /// The time still needed, if the rest of this phase goes as fast as what is done. It is
    /// worked out when some work ends, and counts down until more does. None before enough is
    /// done to tell, and once that time is over.
    fn left(&self) -> Option<Duration> {
        if self.work <= 0.0 || self.work_done <= 0.0 || self.work_done < self.work_known {
            return None;
        }
        let rest = (self.work - self.work_done).max(0.0) / self.work_done;
        let later = Duration::from_secs_f64(self.later);
        let left = self.worked_after.mul_f64(rest) + later;
        let since = self.phase_started.elapsed();
        let since = since.saturating_sub(self.worked_after);
        left.checked_sub(since).filter(|left| !left.is_zero())
    }
}

/// `1m05s`, or `3.2s` below ten seconds.
pub fn shown(time: Duration) -> String {
    let seconds = time.as_secs();
    if seconds < 10 {
        return format!("{:.1}s", time.as_secs_f64());
    }
    if seconds < 60 {
        return format!("{seconds}s");
    }
    format!("{}m{:02}s", seconds / 60, seconds % 60)
}

/// A step under way: it says when it starts, and when it ends and how long it took.
#[derive(Debug)]
pub struct Step {
    name: String,
    started: Instant,
}

impl Step {
    pub fn start(name: &str) -> Step {
        eprintln!("guardian: {name} started");
        let started = Instant::now();
        change(|state| {
            state.steps.push((name.to_owned(), started));
            state.write("running");
        });
        Step {
            name: name.to_owned(),
            started,
        }
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        eprintln!(
            "guardian: {} took {}",
            self.name,
            shown(self.started.elapsed())
        );
        change(|state| {
            let ended = state.steps.iter().position(|(name, _)| *name == self.name);
            if let Some(at) = ended {
                state.steps.remove(at);
            }
            if self.name == "mutate" {
                state.mutation = None;
            }
        });
    }
}

/// Where the report of a stopped run goes, and its first lines.
pub fn report_to(path: &Path, header: String) {
    change(|state| {
        state.partial = Some(Partial {
            path: path.to_path_buf(),
            header,
            steps: std::array::from_fn(|_| String::new()),
        });
    });
}

/// The steps of this line finished so far, for the report of a stopped run.
pub fn finished(line: usize, steps: &str) {
    change(|state| {
        if let Some(partial) = &mut state.partial {
            steps.clone_into(&mut partial.steps[line]);
        }
    });
}

/// The folder to remove if guardian is stopped now.
pub fn copies_in(folder: Option<PathBuf>) {
    change(|state| state.copies = folder);
}

/// Mutation testing starts, with these mutants, as [`result`] names each.
pub fn mutation(mutants: Vec<String>) {
    let now = Instant::now();
    change(|state| {
        state.last_line = now;
        state.mutation = Some(Mutation {
            started: now,
            phase: "starting".to_owned(),
            phase_started: now,
            work: 0.0,
            work_done: 0.0,
            worked_after: Duration::ZERO,
            work_known: 0.0,
            later: 0.0,
            total: mutants.len(),
            reused: 0,
            caught: 0,
            timed_out: 0,
            no_compile: 0,
            survivors: Vec::new(),
            untried: mutants,
            pieces: None,
            under_way: Vec::new(),
        });
    });
}

/// The next part of mutation testing, and how much work it is, if that is known.
pub fn phase(name: &str, work: f64) {
    change(|state| {
        if let Some(mutation) = &mut state.mutation {
            name.clone_into(&mut mutation.phase);
            mutation.phase_started = Instant::now();
            mutation.work = work;
            mutation.work_done = 0.0;
            mutation.worked_after = Duration::ZERO;
            mutation.work_known = 0.0;
            mutation.pieces = None;
            mutation.under_way.clear();
        }
        state.print_line();
    });
}

/// How much of this phase's work goes on at once. Until that much is done, the first to end say
/// nothing of how long the others beside them take.
pub fn at_once(work: f64) {
    assert!(work.is_finite(), "{work}");
    change(|state| {
        if let Some(mutation) = &mut state.mutation {
            mutation.work_known = work;
        }
    });
}

/// The pieces of this phase, to be counted as each one ends.
pub fn pieces(total: usize) {
    change(|state| {
        if let Some(mutation) = &mut state.mutation {
            mutation.pieces = Some((0, total));
        }
    });
}

/// One piece of a phase, by name, until it is dropped.
#[derive(Debug)]
pub struct Piece(String);

/// Starts a piece of this phase.
pub fn piece(name: &str) -> Piece {
    assert!(!name.is_empty(), "a line names it");
    change(|state| {
        if let Some(mutation) = &mut state.mutation {
            mutation.under_way.push((name.to_owned(), Instant::now()));
        }
    });
    Piece(name.to_owned())
}

impl Drop for Piece {
    fn drop(&mut self) {
        change(|state| {
            let Some(mutation) = &mut state.mutation else {
                return;
            };
            let mut under_way = mutation.under_way.iter();
            if let Some(at) = under_way.position(|(name, _)| *name == self.0) {
                mutation.under_way.remove(at);
            }
            if let Some((done, _)) = &mut mutation.pieces {
                *done += 1;
            }
        });
    }
}

/// A command whose output goes to `log`, until it is dropped.
#[derive(Debug)]
pub struct Shown(PathBuf);

/// Has the lines about a step repeat what its command prints.
pub fn logged(log: &Path) -> Shown {
    assert!(log.file_name().is_some(), "a log is a file");
    change(|state| {
        state.commands.push(Logged {
            log: log.to_path_buf(),
            printed: Instant::now(),
        });
    });
    Shown(log.to_path_buf())
}

impl Drop for Shown {
    fn drop(&mut self) {
        change(|state| state.commands.retain(|command| command.log != self.0));
    }
}

/// The command with this log has printed something.
pub fn grew(log: &Path) {
    change(|state| {
        let mut commands = state.commands.iter_mut();
        if let Some(command) = commands.find(|command| command.log == log) {
            command.printed = Instant::now();
        }
    });
}

/// A guess at the seconds that the phases after this one take.
pub fn later(seconds: f64) {
    assert!(seconds.is_finite(), "{seconds}");
    assert!(seconds >= 0.0, "{seconds}");
    change(|state| {
        if let Some(mutation) = &mut state.mutation {
            mutation.later = seconds;
        }
    });
}

pub fn worked(work: f64) {
    change(|state| {
        if let Some(mutation) = &mut state.mutation {
            mutation.work_done += work;
            mutation.worked_after = mutation.phase_started.elapsed();
        }
    });
}

/// A mutant's final result. A survivor is printed at once.
pub fn result(kind: Kind, shown: &str, is_reused: bool) {
    if kind == Kind::Survived {
        let from = if is_reused { " (kept from before)" } else { "" };
        eprintln!("guardian: SURVIVED {shown}{from}");
    }
    change(|state| {
        let Some(mutation) = &mut state.mutation else {
            return;
        };
        mutation.reused += usize::from(is_reused);
        if let Some(at) = mutation.untried.iter().position(|mutant| mutant == shown) {
            mutation.untried.remove(at);
        }
        match kind {
            Kind::Caught => mutation.caught += 1,
            Kind::TimedOut => mutation.timed_out += 1,
            Kind::NoCompile => mutation.no_compile += 1,
            Kind::Survived => mutation.survivors.push(shown.to_owned()),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mutation_of(total: usize) -> Mutation {
        let now = Instant::now();
        Mutation {
            started: now,
            phase: "running".to_owned(),
            phase_started: now.checked_sub(Duration::from_secs(60)).unwrap_or(now),
            work: 100.0,
            work_done: 25.0,
            worked_after: Duration::from_secs(60),
            work_known: 0.0,
            later: 0.0,
            total,
            reused: 2,
            caught: 5,
            timed_out: 1,
            no_compile: 1,
            survivors: vec!["a.zig:1: `<` -> `<=`".to_owned()],
            untried: vec!["a.zig:2: `+` -> `-`".to_owned()],
            pieces: None,
            under_way: Vec::new(),
        }
    }

    fn state_of(steps: &[&str], mutation: Option<Mutation>) -> State {
        let now = Instant::now();
        State {
            root: None,
            started: now,
            steps: steps.iter().map(|&name| (name.to_owned(), now)).collect(),
            commands: Vec::new(),
            mutation,
            partial: None,
            copies: None,
            last_line: now,
            last_steps: now,
        }
    }

    /// A step's line has the last thing its command printed, and says when it has gone quiet
    /// and at what.
    #[test]
    fn a_step_says_what_it_is_at() {
        let dir = crate::testing::TempDir::new("progress-step");
        dir.write("rust-test-dev.log", "   Compiling a v0.1.0\n");
        let mut state = state_of(&["rust-test-dev (`cargo test`)", "callgraph"], None);
        let now = Instant::now();
        let long_ago = now.checked_sub(Duration::from_secs(90)).unwrap_or(now);
        state.commands.push(Logged {
            log: dir.path().join("rust-test-dev.log"),
            printed: now,
        });
        let text = state.text("running");
        assert!(text.contains(": Compiling a v0.1.0\n"), "{text}");
        assert!(text.contains("step: callgraph, 0.0s\n"), "{text}");
        state.commands[0].printed = long_ago;
        let quiet = state.text("running");
        assert!(quiet.contains("(quiet for 1m30s: compiling)"), "{quiet}");
    }

    /// A phase with pieces counts them, and names the one that has taken the longest.
    #[test]
    fn pieces_are_counted_and_named() {
        let mut mutation = mutation_of(20);
        mutation.pieces = Some((3, 40));
        let now = Instant::now();
        mutation.under_way = vec![("tests::slow".to_owned(), now), ("b".to_owned(), now)];
        let line = mutation.line();
        assert!(line.contains("3 of 40, on `tests::slow` for "), "{line}");
        assert!(!line.contains("`b`"), "{line}");
    }

    /// The line has every count, and the time left follows from the work done.
    #[test]
    fn the_line_counts_every_result() {
        let mutation = mutation_of(20);
        let line = mutation.line();
        assert!(
            line.starts_with("mutate: 8 / 20 done, 6 caught, 1 survived, 1 timed out"),
            "{line}"
        );
        let left = mutation.left().expect("some work is done").as_secs();
        assert!((175..=185).contains(&left), "{left}");
    }

    /// The time left goes down between two results, is said only once every worker has had its
    /// first, and isn't said when it is over.
    #[test]
    fn the_time_left_only_goes_down_until_the_next_result() {
        let mut mutation = mutation_of(29);
        let now = Instant::now();
        let ago = |seconds| now.checked_sub(Duration::from_secs(seconds)).unwrap_or(now);
        (mutation.work, mutation.work_known) = (29.0, 8.0);
        (mutation.work_done, mutation.worked_after) = (1.0, Duration::from_secs(10));
        mutation.phase_started = ago(80);
        assert_eq!(mutation.left(), None, "seven workers are at their first");
        (mutation.work_done, mutation.worked_after) = (8.0, Duration::from_secs(80));
        let left = mutation.left().expect("each has done one").as_secs();
        assert!(
            (205..=210).contains(&left),
            "{left}: 21 more, 10 seconds each"
        );
        mutation.phase_started = ago(140);
        let later = mutation.left().expect("some of it is left").as_secs();
        assert!((145..=150).contains(&later), "{later}: a minute less");
        mutation.phase_started = ago(400);
        assert_eq!(mutation.left(), None, "it took longer than that");
        (mutation.work_done, mutation.worked_after) = (29.0, Duration::from_secs(400));
        assert_eq!(mutation.left(), None, "nothing is left");
    }

    /// What a stopped run didn't try is listed; one that goes on hasn't left anything out.
    #[test]
    fn a_stopped_run_lists_what_it_did_not_try() {
        let state = state_of(&["mutate"], Some(mutation_of(20)));
        let line = "not tried: a.zig:2: `+` -> `-`\n";
        assert!(state.text(STOPPED).contains(line));
        assert!(!state.text("running").contains("not tried"));
    }

    /// A stopped run's report says so, and is never read as a pass.
    #[test]
    fn a_partial_report_is_no_pass() {
        let state = state_of(&["mutate"], Some(mutation_of(20)));
        let text = state.partial_report(&Partial {
            path: PathBuf::new(),
            header: "commit: a\nfingerprint: b\nbase: c\n".to_owned(),
            steps: [
                "test-debug: pass\n".to_owned(),
                String::new(),
                String::new(),
                String::new(),
            ],
        });
        assert!(text.contains("result: INCOMPLETE\n"), "{text}");
        assert!(text.contains("survived so far: a.zig:1"), "{text}");
        assert!(!text.lines().any(|line| line == "result: pass"), "{text}");
    }

    #[test]
    fn times_are_short() {
        assert_eq!(shown(Duration::from_millis(3210)), "3.2s");
        assert_eq!(shown(Duration::from_secs(42)), "42s");
        assert_eq!(shown(Duration::from_secs(65)), "1m05s");
    }
}
