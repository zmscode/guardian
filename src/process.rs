//! Running the project's own commands: each in a process group of its own, so stopping it
//! stops everything it started, with its output in a log file that stays after the run.
//!
//! A step that prints nothing for [`idle_limit`] is stopped: compilers and test runners print
//! as they go, so a long silence is a hung test, not slow work. Total time isn't limited, so
//! a large build that keeps printing is never cut short. A step that waits for cargo's lock is
//! given [`LOCK_FACTOR`] times as long, as the command that has it may be a long build. What a
//! step was doing is written down before it is stopped ([`crate::stall`]).
//!
//! Nothing guardian starts outlives it. Every group it starts is listed here until it ends, so
//! a signal that stops guardian stops them all first ([`stop_all`]). A run that is killed
//! outright can't do that, so each run also marks what it starts with a token of its own in the
//! environment (`GUARDIAN_RUN`), which children inherit, and keeps the token in a locked file.
//! The system lets go of the lock when the run dies; the next run then stops exactly the
//! processes that carry that token ([`Run::begin`]).
//!
//! R3 exception: guardian is a short-lived tool. It allocates what each file and command
//! needs, and the operating system takes it all back when it exits.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How often a running step is looked at, in milliseconds.
const WATCH_MILLIS: u64 = 250;
const WATCH_INTERVAL: Duration = Duration::from_millis(WATCH_MILLIS);
/// How long a step may stay silent by default.
const IDLE_MINUTES_DEFAULT: u64 = 15;
/// Overrides [`IDLE_MINUTES_DEFAULT`].
const IDLE_VARIABLE: &str = "GUARDIAN_IDLE_MINUTES";
/// How many times longer a step may wait in silence for cargo's lock.
const LOCK_FACTOR: u32 = 4;
/// The longest any step runs, so the watch loop has a bound: a week.
const RUN_SECONDS_MAX: u64 = 7 * 24 * 60 * 60;

/// How a watched step ended.
#[derive(Debug)]
pub enum Ended {
    Exited(ExitStatus),
    /// It printed nothing for this long, and was stopped.
    Silent(Duration),
    /// It couldn't be started, or its log couldn't be written.
    NotRun(String),
}

/// How long a step may print nothing: `GUARDIAN_IDLE_MINUTES`, else 15 minutes.
pub fn idle_limit() -> Duration {
    let minutes = std::env::var(IDLE_VARIABLE)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .filter(|&minutes| minutes > 0)
        .unwrap_or(IDLE_MINUTES_DEFAULT);
    assert!(minutes > 0);
    let limit = Duration::from_secs(minutes.saturating_mul(60));
    assert!(limit >= Duration::from_secs(60));
    limit
}

/// Runs `command` with its standard output and error in `log`, and stops it, and everything
/// it started, once the log has stopped growing for `idle`.
pub fn run_logged(command: &mut Command, log: &Path, idle: Duration) -> Ended {
    assert!(!idle.is_zero());
    assert!(!command.get_program().is_empty(), "a step names a program");
    if let Some(parent) = log.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return Ended::NotRun(format!("{}: {error}", parent.display()));
    }
    crate::stall::forget(log);
    let file = match std::fs::File::create(log) {
        Ok(file) => file,
        Err(error) => return Ended::NotRun(format!("{}: {error}", log.display())),
    };
    let stdout = match file.try_clone() {
        Ok(stdout) => stdout,
        Err(error) => return Ended::NotRun(format!("{}: {error}", log.display())),
    };
    command.stdout(stdout).stderr(file);
    let mut child = match spawn(command) {
        Ok(child) => child,
        Err(error) => return Ended::NotRun(error.to_string()),
    };
    let _shown = crate::progress::logged(log);
    watch(&mut child, log, idle)
}

/// Waits for `child`, stopping it when `log` stays the same size for `idle`.
fn watch(child: &mut Child, log: &Path, idle: Duration) -> Ended {
    assert!(!idle.is_zero());
    let polls = RUN_SECONDS_MAX * 1000 / WATCH_MILLIS;
    assert!(polls > 0);
    let mut length = 0;
    let mut quiet_since = Instant::now();
    for _ in 0..polls {
        match poll(child) {
            Ok(Some(status)) => return Ended::Exited(status),
            Ok(None) => {}
            Err(error) => {
                kill_group(child);
                return Ended::NotRun(error.to_string());
            }
        }
        let now = std::fs::metadata(log).map_or(length, |metadata| metadata.len());
        if now != length {
            length = now;
            quiet_since = Instant::now();
            crate::progress::grew(log);
        } else if quiet_since.elapsed() >= idle && !may_wait(log, quiet_since.elapsed(), idle) {
            crate::stall::record(child.id(), log);
            kill_group(child);
            return Ended::Silent(quiet_since.elapsed());
        }
        std::thread::sleep(WATCH_INTERVAL);
    }
    kill_group(child);
    Ended::Silent(idle)
}

/// Whether a step that has been quiet for this long is waiting for cargo's lock, and may go on.
fn may_wait(log: &Path, quiet: Duration, idle: Duration) -> bool {
    assert!(quiet >= idle, "it is quiet for too long otherwise");
    quiet < idle.saturating_mul(LOCK_FACTOR)
        && crate::stall::doing(&crate::stall::tail(log)) == crate::stall::Doing::Waiting
}

/// Marks every process a run starts, with the run's token.
const RUN_VARIABLE: &str = "GUARDIAN_RUN";
/// One locked file per run, named by its token, under the project.
const RUNS: &str = ".guardian/runs";
/// How often processes are looked for and stopped before giving up: a process that is
/// starting others can outrun one look.
const SWEEPS_MAX: usize = 5;
/// How often a short command is checked for having finished.
const OUTPUT_INTERVAL: Duration = Duration::from_millis(5);

/// What is running, and whose it is.
#[derive(Debug)]
struct Groups {
    /// The process groups started and not yet seen to end, by their leader.
    live: BTreeSet<u32>,
    /// Set once guardian is being stopped: nothing more starts, and no result counts.
    is_stopping: bool,
    token: Option<String>,
    /// The pipe with the jobs that cargo commands share ([`crate::jobs`]).
    jobs: Option<PathBuf>,
}

// R6 exception: a signal can come at any point, so the groups to stop are global.
static GROUPS: Mutex<Groups> = Mutex::new(Groups {
    live: BTreeSet::new(),
    is_stopping: false,
    token: None,
    jobs: None,
});

/// The groups, unless guardian is being stopped: then this never returns. What a command did
/// after it was killed says nothing, so nobody may see it; the process ends in a moment.
fn groups() -> MutexGuard<'static, Groups> {
    let groups = GROUPS.lock().unwrap_or_else(PoisonError::into_inner);
    if !groups.is_stopping {
        return groups;
    }
    drop(groups);
    // R2 exception: never ends, on purpose: `stop_all`'s caller exits the process.
    loop {
        std::thread::park(); // `stop_all`'s caller exits the process.
    }
}

/// Starts the command in a process group of its own, so [`kill_group`] reaches its children,
/// marked as this run's.
pub fn spawn(command: &mut Command) -> std::io::Result<Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut groups = groups();
    if let Some(token) = &groups.token {
        command.env(RUN_VARIABLE, token);
    }
    if let Some(jobs) = &groups.jobs
        && command.get_program() == "cargo"
    {
        command.env(crate::jobs::VARIABLE, crate::jobs::flags(jobs));
    }
    let child = command.spawn()?;
    groups.live.insert(child.id());
    Ok(child)
}

/// Has the cargo commands started from here on share these jobs, or none.
pub fn share_jobs(pipe: Option<PathBuf>) {
    assert!(pipe.as_ref().is_none_or(|pipe| pipe.is_absolute()));
    groups().jobs = pipe;
}

/// The status of a command from [`spawn`], if it has ended.
pub fn poll(child: &mut Child) -> std::io::Result<Option<ExitStatus>> {
    let mut groups = groups();
    let status = child.try_wait()?;
    if status.is_some() {
        groups.live.remove(&child.id());
    }
    Ok(status)
}

/// Runs a short command with `input` on its standard input, and gives how it ended. What it
/// prints is dropped.
pub fn status_with_input(command: &mut Command, input: &[u8]) -> std::io::Result<ExitStatus> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = spawn(command)?;
    if let Some(mut stdin) = child.stdin.take() {
        // A command that stops reading early has already decided, so a failed write is fine.
        if std::io::Write::write_all(&mut stdin, input).is_err() {
            drop(stdin);
        }
    }
    child.wait()?;
    poll(&mut child)?.ok_or_else(|| std::io::Error::other("the command didn't end"))
}

/// Runs a short command to its end, and gives its output, as [`Command::output`] does.
pub fn output(command: &mut Command) -> std::io::Result<Output> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = spawn(command.stdin(Stdio::null()))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (stdout, stderr) = std::thread::scope(|scope| {
        let errors = scope.spawn(|| read_all(stderr));
        let text = read_all(stdout);
        (text, errors.join().expect("reading a pipe doesn't panic"))
    });
    // R2 exception: ends when the child does. Only short commands run this way.
    loop {
        if let Some(status) = poll(&mut child)? {
            return Ok(Output {
                status,
                stdout,
                stderr,
            });
        }
        std::thread::sleep(OUTPUT_INTERVAL);
    }
}

fn read_all(stream: Option<impl std::io::Read>) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Some(mut stream) = stream
        && let Err(error) = stream.read_to_end(&mut bytes)
    {
        eprintln!("guardian: couldn't read a command's output: {error}");
    }
    bytes
}

/// Kills the command and everything it started: `zig build` runs the tests in
/// child processes, which outlive a kill of the parent alone.
pub fn kill_group(child: &mut Child) {
    assert!(child.id() > 0);
    // Its group is its own (`spawn`), never guardian's.
    assert_ne!(child.id(), std::process::id());
    let under = crate::stall::under(child.id());
    let mut groups = groups();
    if !system::kill_group(child.id())
        && let Err(error) = child.kill()
    {
        eprintln!("guardian: couldn't stop a hung command: {error}");
    }
    for process in under {
        system::kill(process);
    }
    reap(child);
    groups.live.remove(&child.id());
}

/// Kills what is left of a group whose leader has ended. Only for a group known to have
/// members still: the system then can't have given its number to another.
pub fn kill_rest(leader: u32) {
    let _groups = groups();
    system::kill_group(leader);
}

/// Kills everything this run started, for good: from here on nothing starts, and whoever waits
/// for a command waits until the process exits, which the caller must see to.
pub fn stop_all() {
    let mut groups = GROUPS.lock().unwrap_or_else(PoisonError::into_inner);
    groups.is_stopping = true;
    for &leader in &groups.live {
        system::kill_group(leader);
    }
    if let Some(token) = &groups.token {
        kill_marked(&mark_of(token));
    }
}

/// What marks a process of the run with this token: a word of its environment.
fn mark_of(token: &str) -> String {
    format!(" {RUN_VARIABLE}={token} ")
}

/// Kills every process whose environment has this text, and says how many there were. The text
/// has to be one that only guardian puts there.
pub fn kill_marked(mark: &str) -> usize {
    let mut killed = BTreeSet::new();
    let own = std::process::id();
    for _ in 0..SWEEPS_MAX {
        let found = marked(mark);
        if found.is_empty() {
            break;
        }
        for (process, group) in found {
            // `spawn` gives what it starts a group, which its children share: the rest of the
            // group is this run's too, also those whose environment the system hides.
            if group > 1 && group != own {
                system::kill_group(group);
            }
            system::kill(process);
            killed.insert(process);
        }
    }
    killed.len()
}

/// The processes whose environment has this text, each with its group. `ps` shows the
/// environment of the user's own processes only, and on macOS not that of the system's own
/// programs: one of those that is left alone in its group can't be proved to be guardian's.
fn marked(mark: &str) -> Vec<(u32, u32)> {
    assert!(
        mark.len() > 16,
        "a mark is long enough to be guardian's alone"
    );
    // `-E` on macOS and the BSDs, `e` on Linux: the environment, after the command.
    let arguments: &[&str] = if cfg!(target_os = "linux") {
        &["axwwe", "-o", "pid=,pgid=,command="]
    } else {
        &["-axwwE", "-o", "pid=,pgid=,command="]
    };
    let Ok(listed) = Command::new("ps").args(arguments).output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|line| format!("{line} ").contains(mark))
        .filter_map(|line| {
            let mut numbers = line.split_whitespace().map(str::parse);
            Some((numbers.next()?.ok()?, numbers.next()?.ok()?))
        })
        .filter(|&(process, _)| process != std::process::id())
        .collect()
}

/// One run of a command that starts others, from [`Run::begin`] to its end.
#[derive(Debug)]
pub struct Run {
    /// Locked for as long as guardian lives.
    _lock: std::fs::File,
    path: PathBuf,
    token: String,
}

impl Run {
    /// Records the run under `root`, after stopping what runs that were killed there left.
    pub fn begin(root: &Path) -> Result<Run, String> {
        stop_leftovers(root);
        // It only has to differ from other runs', so a clock set before 1970 does too.
        let since = std::time::UNIX_EPOCH.elapsed();
        let since = since.unwrap_or_else(|error| error.duration());
        let token = format!("{}-{}", std::process::id(), since.as_nanos());
        let path = root.join(RUNS).join(&token);
        let failed = |error: std::io::Error| format!("{}: {error}", path.display());
        std::fs::create_dir_all(root.join(RUNS)).map_err(failed)?;
        let file = std::fs::File::create(&path).map_err(failed)?;
        file.lock().map_err(failed)?;
        groups().token = Some(token.clone());
        Ok(Run {
            _lock: file,
            path,
            token,
        })
    }
}

impl Drop for Run {
    /// The run's end: nothing it started stays behind.
    fn drop(&mut self) {
        kill_marked(&mark_of(&self.token));
        groups().token = None;
        forget(&self.path);
    }
}

/// Removes the record of a run that is over, for [`stop_all`]'s caller.
pub fn forget_run(root: &Path) {
    let groups = GROUPS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(token) = &groups.token {
        forget(&root.join(RUNS).join(token));
    }
    if let Some(pipe) = &groups.jobs {
        crate::jobs::remove(pipe);
    }
}

fn forget(record: &Path) {
    match std::fs::remove_file(record) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            eprintln!("guardian: {}: {error}", record.display());
        }
        Ok(()) | Err(_) => {}
    }
}

/// Stops the processes of runs under `root` that were killed before they could. A record that
/// nobody locks is of a run that is dead, and only processes with its token are its own.
pub fn stop_leftovers(root: &Path) {
    for entry in std::fs::read_dir(root.join(RUNS))
        .into_iter()
        .flatten()
        .flatten()
    {
        let token = entry.file_name().to_string_lossy().into_owned();
        let Ok(file) = std::fs::File::open(entry.path()) else {
            continue;
        };
        if file.try_lock().is_err() || !is_token(&token) {
            continue; // Its run is alive, or it is no record.
        }
        let killed = kill_marked(&mark_of(&token));
        if killed > 0 {
            eprintln!("guardian: stopped {killed} process(es) that a killed run left behind");
        }
        forget(&entry.path());
    }
}

/// A process number, `-` and a time in nanoseconds, as [`Run::begin`] writes it.
fn is_token(text: &str) -> bool {
    text.split_once('-').is_some_and(|(process, time)| {
        process.parse::<u32>().is_ok() && time.len() > 9 && time.parse::<u128>().is_ok()
    })
}

/// Lets everything else on the machine go first, from here on, for guardian and what it starts.
/// Mutation testing keeps every core busy for minutes. It only asks: where the system refuses,
/// or guardian is already lower, nothing changes.
pub fn lower_priority() {
    system::lower_priority();
}

/// Makes SIGHUP, SIGINT and SIGTERM be noted for [`signal`], in place of ending guardian.
pub fn catch_signals() {
    system::catch_signals();
}

/// The last signal that asked guardian to stop, if any did.
pub fn signal() -> Option<i32> {
    match CAUGHT.load(Ordering::SeqCst) {
        0 => None,
        number => Some(number),
    }
}

// R6 exception: a signal handler can only reach a global, and only store a number.
static CAUGHT: AtomicI32 = AtomicI32::new(0);

/// The three system calls that Rust's standard library has no safe form of. They are declared
/// here rather than taken from a crate, since guardian agrees new dependencies first.
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "R9 exception: signal, kill and setpriority have no safe form in std, and need no \
     more than integers"
)]
mod system {
    use super::CAUGHT;
    use std::sync::atomic::Ordering;

    const SIGHUP: i32 = 1;
    const SIGINT: i32 = 2;
    const SIGKILL: i32 = 9;
    const SIGTERM: i32 = 15;
    /// `SIG_IGN`: the signal was already ignored, as under `nohup`.
    const IGNORED: usize = 1;
    /// `PRIO_PROCESS`: one process, and with 0 for its number, this one.
    const ONE_PROCESS: i32 = 0;
    /// As `nice` has it: 0 is what programs start with, and 19 gives way to all others.
    const NICENESS: i32 = 10;

    unsafe extern "C" {
        fn signal(number: i32, handler: usize) -> usize;
        #[link_name = "kill"]
        fn send(process: i32, number: i32) -> i32;
        fn getpriority(which: i32, who: u32) -> i32;
        fn setpriority(which: i32, who: u32, niceness: i32) -> i32;
    }

    pub fn lower_priority() {
        // SAFETY: takes two integers and touches no memory of ours.
        let current = unsafe { getpriority(ONE_PROCESS, 0) };
        if current < NICENESS {
            // SAFETY: takes three integers and touches no memory of ours.
            let status = unsafe { setpriority(ONE_PROCESS, 0, NICENESS) };
            assert!(status == 0 || status == -1, "it answers nothing else");
        }
    }

    /// Only stores a number: a signal handler may do little else.
    extern "C" fn note(number: i32) {
        CAUGHT.store(number, Ordering::SeqCst);
    }

    pub fn catch_signals() {
        #[expect(
            clippy::as_conversions,
            reason = "R16 exception: the only way to a handler's address"
        )]
        // R9 exception: `signal` takes the handler as an address, and this is how to get one.
        let handler = note as *const () as usize;
        for number in [SIGHUP, SIGINT, SIGTERM] {
            // SAFETY: `note` has the signature `signal` wants, lives as long as the program,
            // and only touches an atomic.
            let before = unsafe { signal(number, handler) };
            if before == IGNORED {
                // SAFETY: puts back what the system had.
                unsafe { signal(number, IGNORED) };
            }
        }
    }

    pub fn kill_group(leader: u32) -> bool {
        // 0 and 1 would reach guardian's own group, and everything.
        assert!(leader > 1);
        let group = i32::try_from(leader).expect("process numbers fit in an i32");
        // SAFETY: takes two integers and touches no memory of ours.
        unsafe { send(-group, SIGKILL) == 0 }
    }

    pub fn kill(process: u32) -> bool {
        assert!(process > 1);
        let process = i32::try_from(process).expect("process numbers fit in an i32");
        // SAFETY: takes two integers and touches no memory of ours.
        unsafe { send(process, SIGKILL) == 0 }
    }
}

#[cfg(not(unix))]
mod system {
    pub fn catch_signals() {}
    pub fn lower_priority() {}
    pub fn kill_group(_leader: u32) -> bool {
        false
    }
    pub fn kill(_process: u32) -> bool {
        false
    }
}

/// Waits for a killed child, so it doesn't linger as a zombie.
fn reap(child: &mut Child) {
    if let Err(error) = child.wait() {
        eprintln!("guardian: couldn't collect a stopped command: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is started after the priority is lowered has the lower one too, and asking again
    /// doesn't lower it further.
    #[cfg(unix)]
    #[test]
    fn commands_inherit_the_lower_priority() {
        let niceness = || {
            let mut command = Command::new("sh");
            command.args(["-c", "ps -o nice= -p $$"]);
            let output = output(&mut command).expect("ps runs");
            let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            text.parse::<i32>().expect("a niceness is a number")
        };
        lower_priority();
        let lowered = niceness();
        assert!(lowered >= 10, "{lowered}");
        lower_priority();
        assert_eq!(niceness(), lowered);
    }

    /// A command that finishes is reported with its status, and its output is in the log.
    #[test]
    fn a_finished_command_keeps_its_output() {
        let dir = crate::testing::TempDir::new("process-log");
        let log = dir.path().join("steps/echo.log");
        let mut command = Command::new("sh");
        command.args(["-c", "echo out; echo err >&2; exit 3"]);
        let ended = run_logged(&mut command, &log, Duration::from_secs(60));
        assert!(matches!(ended, Ended::Exited(status) if status.code() == Some(3)));
        let text = std::fs::read_to_string(&log).expect("the log is written");
        assert!(text.contains("out"), "{text}");
        assert!(text.contains("err"), "{text}");
    }

    /// A command that goes silent is stopped, with the processes it started.
    #[test]
    fn a_silent_command_is_stopped() {
        let dir = crate::testing::TempDir::new("process-silent");
        let log = dir.path().join("sleep.log");
        let mut command = Command::new("sh");
        command.args(["-c", "echo starting; sleep 60 & wait"]);
        let started = Instant::now();
        let ended = run_logged(&mut command, &log, Duration::from_secs(1));
        assert!(matches!(ended, Ended::Silent(_)), "{ended:?}");
        assert!(started.elapsed() < Duration::from_secs(50));
        // What it was at is written down first.
        let record = std::fs::read_to_string(dir.path().join("sleep.stuck.txt"));
        let record = record.expect("the processes are recorded");
        assert!(record.contains("sleep 60"), "{record}");
    }

    /// A command that waits for another cargo is given longer, and one that ends leaves no
    /// record of an earlier stop.
    #[test]
    fn a_wait_for_cargos_lock_is_no_hang() {
        let dir = crate::testing::TempDir::new("process-lock");
        dir.write("lock.stuck.txt", "old\n");
        let mut command = Command::new("sh");
        let waits = "echo '    Blocking waiting for file lock on build directory'; sleep 2";
        command.args(["-c", waits]);
        let log = dir.path().join("lock.log");
        let ended = run_logged(&mut command, &log, Duration::from_secs(1));
        assert!(matches!(ended, Ended::Exited(_)), "{ended:?}");
        assert!(!dir.path().join("lock.stuck.txt").exists());
    }

    /// A process that has left the group, as nextest's tests do, is stopped with the rest.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_stop_reaches_other_groups() {
        let dir = crate::testing::TempDir::new("process-groups");
        let mut command = Command::new("sh");
        // `set -m` gives each job in the background a group of its own.
        command.args(["-c", "set -m; sleep 47 & echo $!; wait"]);
        let log = dir.path().join("groups.log");
        let ended = run_logged(&mut command, &log, Duration::from_secs(1));
        assert!(matches!(ended, Ended::Silent(_)), "{ended:?}");
        let number = std::fs::read_to_string(&log).expect("the log is there");
        let listed = Command::new("ps").args(["-p", number.trim()]).output();
        assert!(!listed.expect("ps runs").status.success(), "{number}");
    }

    /// Something to stop, for the test below.
    #[test]
    #[ignore = "only a process for another test"]
    fn waits() {
        std::thread::sleep(Duration::from_secs(60));
    }

    /// What a killed run left is stopped by its token, and nothing else is.
    #[cfg(unix)]
    #[test]
    fn only_marked_processes_of_dead_runs_are_stopped() {
        let dir = crate::testing::TempDir::new("process-leftovers");
        let dead = format!("{}-1234567890123", std::process::id());
        let alive = format!("{}-1234567890124", std::process::id());
        // This program, not `sleep`: macOS hides the environment of its own programs.
        let start = |token: &str| {
            use std::os::unix::process::CommandExt;
            Command::new(std::env::current_exe().expect("it has a path"))
                .args(["--ignored", "--exact", "process::tests::waits"])
                .env(RUN_VARIABLE, token)
                .stdout(Stdio::null())
                .process_group(0)
                .spawn()
                .expect("it runs")
        };
        let mut left = start(&dead);
        let mut busy = start(&alive);
        let mut other = Command::new("sleep").arg("60").spawn().expect("sleep runs");
        dir.write(&format!("{RUNS}/{dead}"), "");
        dir.write(&format!("{RUNS}/{alive}"), "");
        let held = std::fs::File::open(dir.path().join(RUNS).join(&alive)).expect("written");
        held.lock().expect("nobody else holds it");
        stop_leftovers(dir.path());
        assert!(!left.wait().expect("it ends").success());
        assert!(busy.try_wait().expect("it can be asked").is_none());
        assert!(other.try_wait().expect("it can be asked").is_none());
        assert!(!dir.path().join(RUNS).join(&dead).exists());
        assert!(dir.path().join(RUNS).join(&alive).exists());
        for child in [&mut busy, &mut other] {
            child.kill().expect("it is ours");
            reap(child);
        }
    }

    /// The idle limit is never zero, whatever the environment says.
    #[test]
    fn the_idle_limit_is_positive() {
        assert!(idle_limit() >= Duration::from_secs(60));
    }
}
