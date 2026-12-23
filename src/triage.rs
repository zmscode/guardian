//! `guardian report`: everything guardian knows about a project, ranked as a plan of work.
//!
//! It runs no slow step. The rules are linted fresh, over the whole project; the build, the
//! tests, the call graph, mutation testing and fuzzing come from the last `guardian check`,
//! labelled with how current they are. Findings with one cause become one item: the same ID
//! from the same step, with the same message once names, quoted text and numbers are taken
//! out. Items are ordered by tier (what leaving them costs), then rules before suggestions,
//! then effort (what fixing them takes), then size.
//!
//! It informs and never fails: `check` is the gate.
//!
//! R3 exception: guardian is a short-lived tool. It allocates what each file and command
//! needs, and the operating system takes it all back when it exits.

use crate::audit;
use crate::check;
use crate::finding::Finding;
use crate::git;
use crate::history;
use crate::languages;
use crate::lint;
use crate::project::Project;
use crate::registry::{Effort, Kind, Language, Registry, Tier};
use crate::report::FileFindings;
use crate::worth::{self, Worth};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::process::ExitCode;

/// The full report, beside `check`'s.
pub const REPORT: &str = ".guardian/report.md";
/// Items the terminal summary lists; the rest are in `REPORT`.
const SUMMARY_ITEMS_MAX: usize = 8;
/// Files and sites each item lists in `REPORT`.
const FILES_SHOWN_MAX: usize = 10;
const SITES_SHOWN_MAX: usize = 5;
/// The header fields of `check`'s report, which aren't steps.
const HEADER_FIELDS: [&str; 5] = ["commit", "fingerprint", "base", "last pass", "result"];
/// `check`'s step for changed lines: the fresh lint covers every line.
const LINT_CHANGED_STEP: &str = "lint-changed";
const LINT_SOURCE: &str = "lint";
/// The steps that run a formatter.
const FORMAT_STEPS: [&str; 2] = ["zig-fmt", "rust-fmt"];
/// How the name of the step that runs Clippy starts, for any build.
const CLIPPY_STEP: &str = "rust-clippy";
/// A mutant no test noticed.
const SURVIVOR: &str = "S15";
/// Hotspots the report lists, and the summary.
const HOTSPOTS_MAX: usize = 10;
const HOTSPOTS_SHOWN: usize = 3;
/// Causes each list of changes shows.
const CHANGES_SHOWN_MAX: usize = 20;
/// Weak or stale exceptions the report lists.
const EXCEPTIONS_SHOWN_MAX: usize = 50;
/// The start of a survivor's cause, before its function's name.
const SURVIVED_IN: &str = "changes no test notices, in";
/// The cause of every finding the formatter fixes itself.
const FORMATTER_LAYOUT: &str = "layout the formatter fixes";
/// The words a step's line starts its result with.
const STATUSES: [&str; 6] = ["pass", "fail", "skipped", "none", "nothing", "INCOMPLETE"];

/// One place a finding was made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Site {
    path: String,
    line: usize,
    column: usize,
    message: String,
}

/// Findings with one cause.
#[derive(Debug, Serialize)]
struct Item {
    id: &'static str,
    tier: Tier,
    kind: Kind,
    effort: Effort,
    /// The step that found it, or `lint`.
    source: String,
    /// The message with names, quoted text and numbers taken out.
    pattern: String,
    sites: Vec<Site>,
}

/// One step of the last check: its name, its result word, and its line as written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Step {
    name: String,
    status: String,
    line: String,
    findings: Vec<(&'static str, Site)>,
}

/// What the last `check` recorded.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
struct Checked {
    commit: String,
    fingerprint: String,
    result: String,
    steps: Vec<Step>,
}

pub fn command(registry: &Registry, arguments: &[String]) -> Result<ExitCode, String> {
    let mut refresh = false;
    let mut json = false;
    for argument in arguments {
        match argument.as_str() {
            "--refresh" => refresh = true,
            "--json" => json = true,
            _ => return Err("usage: guardian report [--refresh] [--json]".to_owned()),
        }
    }
    if refresh {
        // Its result is in its report, read below; a failing check is what report is for.
        let _checked: ExitCode = check::command(registry, &[])?;
    }
    let cwd = std::env::current_dir().and_then(|cwd| cwd.canonicalize());
    let cwd = cwd.map_err(|error| format!("working directory: {error}"))?;
    let project = Project::containing(&cwd);
    let mut report = gather_report(registry, &project)?;
    crate::git::ignore_own_folder(&project.root);
    report.since = history::record(&project.root, &snapshot(&project, &report.items))?;
    let path = project.root.join(REPORT);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    let full = render_markdown(registry, &report);
    std::fs::write(&path, full).map_err(|error| format!("{}: {error}", path.display()))?;
    if json {
        let text = serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?;
        println!("{text}");
    } else {
        print!("{}", render_summary(&report));
    }
    Ok(ExitCode::SUCCESS)
}

/// Lints the whole project, reads the last check, and ranks what they found.
fn gather_report(registry: &Registry, project: &Project) -> Result<Report, String> {
    let (linted, exceptions) = lint_project(registry, project)?;
    let lint = lint_counts(project, &linted)?;
    let text = std::fs::read_to_string(project.root.join(check::REPORT)).ok();
    let checked = text.as_deref().map(parse_check);
    let fresh: Vec<(&'static str, Site)> = linted
        .iter()
        .flat_map(|file| {
            file.findings
                .iter()
                .map(|finding| (finding.id, site(&file.path, finding)))
        })
        .collect();
    let functions = audit::functions_at(&project.root, &survivor_places(checked.as_ref()));
    let items = triage(registry, &fresh, checked.as_ref(), &functions);
    let weighed: Vec<(String, Tier)> = items
        .iter()
        .filter(|item| item.effort != Effort::Auto)
        .flat_map(|item| item.sites.iter().map(|at| (at.path.clone(), item.tier)))
        .collect();
    Ok(Report {
        status: check_status(project, checked.as_ref()),
        checked,
        items,
        lint,
        hotspots: audit::hotspots(&weighed, &audit::churn(&project.root)?, HOTSPOTS_MAX),
        exceptions,
        worth_adding: worth::adding(project)?,
        since: None,
    })
}

/// Every source file's findings, and its exception comments, in one read of each file.
fn lint_project(
    registry: &Registry,
    project: &Project,
) -> Result<(Vec<FileFindings>, Vec<audit::Exception>), String> {
    let whole = project
        .relative(&project.root)
        .unwrap_or_else(|| ".".to_owned());
    let paths = project.sources(&[whole])?;
    let approved = crate::approved::Approved::load(&project.root)?;
    let audited = lint::map_files(&paths, |path| {
        audit::audit_file(registry, &project.root, path, approved.as_ref())
    });
    let mut linted = Vec::with_capacity(audited.len());
    let mut exceptions = Vec::new();
    for file in audited {
        linted.push(file.file);
        exceptions.extend(file.exceptions);
    }
    crate::reach::check(project, &mut linted)?;
    Ok((linted, exceptions))
}

/// The lint's counts against the project's baseline, if it has one.
fn lint_counts(project: &Project, linted: &[FileFindings]) -> Result<Lint, String> {
    let found: usize = linted.iter().map(|file| file.findings.len()).sum();
    if !project.root.join(crate::baseline::FILE_NAME).is_file() {
        return Ok(Lint {
            found,
            over: None,
            progress: None,
        });
    }
    let recorded = crate::baseline::read(&project.root)?;
    let (over_baseline, _improved) = lint::with_baseline(project, linted.to_vec())?;
    Ok(Lint {
        found,
        over: Some(over_baseline.iter().map(|file| file.findings.len()).sum()),
        progress: Some(audit::baseline_progress(&recorded, linted)),
    })
}

/// Everything the report shows.
#[derive(Debug, Serialize)]
struct Report {
    checked: Option<Checked>,
    /// How current the check is, as one phrase.
    status: String,
    items: Vec<Item>,
    lint: Lint,
    hotspots: Vec<audit::Hotspot>,
    exceptions: Vec<audit::Exception>,
    /// Tests and clean-ups that no finding asks for.
    worth_adding: Vec<Worth>,
    /// What changed since the last report that found something different.
    since: Option<history::Since>,
}

/// The items' causes and counts, to keep and compare with the next report.
fn snapshot(project: &Project, items: &[Item]) -> history::Snapshot {
    let entries = items
        .iter()
        .map(|item| history::Entry {
            id: item.id.to_owned(),
            source: item.source.clone(),
            pattern: item.pattern.clone(),
            tier: item.tier,
            effort: item.effort,
            count: item.sites.len().max(1),
        })
        .collect();
    history::Snapshot::new(history::now(), git::head(&project.root), entries)
}

/// Lint findings in all; how many are over the project's baseline, if it has one; and how
/// far the baseline has come down.
#[derive(Debug, Clone, Copy, Serialize)]
struct Lint {
    found: usize,
    over: Option<usize>,
    progress: Option<audit::BaselineProgress>,
}

impl Lint {
    fn describe(self) -> String {
        let Some(over) = self.over else {
            return format!("{} finding(s), no baseline", self.found);
        };
        let progress = self.progress.unwrap_or_default();
        let mut text = format!(
            "{} finding(s), {over} over the baseline; the baseline records {}",
            self.found, progress.recorded
        );
        if progress.fixed > 0 {
            crate::report::append(
                &mut text,
                format_args!(
                    ", {} of them fixed: lower it with `guardian baseline`",
                    progress.fixed
                ),
            );
        }
        text
    }
}

/// Where each surviving mutant of the last check is, to name its function.
fn survivor_places(checked: Option<&Checked>) -> Vec<(String, usize, usize)> {
    let steps = checked.map_or(&[][..], |checked| checked.steps.as_slice());
    steps
        .iter()
        .flat_map(|step| &step.findings)
        .filter(|(id, _)| *id == SURVIVOR)
        .map(|(_, found)| (found.path.clone(), found.line, found.column))
        .collect()
}

fn site(path: &str, finding: &Finding) -> Site {
    Site {
        path: path.to_owned(),
        line: finding.line,
        column: finding.column,
        message: finding.message.clone(),
    }
}

/// Reads `check`'s report: its header, then each step's line and the findings under it.
fn parse_check(text: &str) -> Checked {
    let mut checked = Checked::default();
    for line in text.lines() {
        if line.starts_with(char::is_whitespace) || line.starts_with('#') {
            continue;
        }
        if let Some((id, found)) = parse_finding(line) {
            if let Some(step) = checked.steps.last_mut() {
                step.findings.push((id, found));
            }
            continue;
        }
        let Some((name, rest)) = line.split_once(": ") else {
            continue;
        };
        let is_name = !name.is_empty()
            && name
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || " -".contains(character));
        if !is_name {
            continue;
        }
        match name {
            "commit" => rest.clone_into(&mut checked.commit),
            "fingerprint" => rest.clone_into(&mut checked.fingerprint),
            "result" => rest.clone_into(&mut checked.result),
            _ if HEADER_FIELDS.contains(&name) => {}
            _ => {
                let status = rest
                    .split(|character: char| character == ':' || character.is_whitespace())
                    .next()
                    .unwrap_or("");
                // A detail line such as `stack depth is unbounded: …` isn't a step.
                if !STATUSES.contains(&status) {
                    continue;
                }
                checked.steps.push(Step {
                    name: name.to_owned(),
                    status: status.to_owned(),
                    line: line.to_owned(),
                    findings: Vec::new(),
                });
            }
        }
    }
    checked
}

/// `path:line:column: ID message`, as guardian writes a finding.
fn parse_finding(line: &str) -> Option<(&'static str, Site)> {
    let (head, rest) = line.split_once(": ")?;
    let mut parts = head.rsplitn(3, ':');
    let column = parts.next()?.parse::<usize>().ok()?;
    let line_number = parts.next()?.parse::<usize>().ok()?;
    let path = parts.next().filter(|path| !path.is_empty())?;
    let (id, message) = rest.split_once(' ').unwrap_or((rest, ""));
    let id = crate::registry::interned(id)?;
    let found = Site {
        path: path.to_owned(),
        line: line_number,
        column,
        message: message.to_owned(),
    };
    Some((id, found))
}

/// The message with what varies between sites taken out: text in backticks or quotes
/// becomes `…`, and each run of digits `#`.
fn pattern(message: &str) -> String {
    let characters: Vec<char> = message.chars().collect();
    let mut out = String::with_capacity(message.len());
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        let opens = matches!(character, '`' | '\'' | '"')
            && index
                .checked_sub(1)
                .and_then(|before| characters.get(before))
                .is_none_or(|before| !before.is_alphanumeric());
        let closing = opens.then(|| {
            (index + 1..characters.len()).find(|&at| {
                characters[at] == character
                    && characters
                        .get(at + 1)
                        .is_none_or(|after| !after.is_alphanumeric())
            })
        });
        if let Some(Some(end)) = closing {
            out.push(character);
            out.push('…');
            out.push(character);
            index = end + 1;
        } else if character.is_ascii_digit() && out.ends_with("(E") {
            out.push(character); // The compiler's code for an error, such as `(E0554)`.
            index += 1;
            while let Some(digit) = characters.get(index).filter(|next| next.is_ascii_digit()) {
                out.push(*digit);
                index += 1;
            }
        } else if character.is_ascii_digit() {
            out.push('#');
            while characters.get(index).is_some_and(char::is_ascii_digit) {
                index += 1;
            }
        } else {
            out.push(character);
            index += 1;
        }
    }
    out
}

/// Whether this is a lint of Clippy's or rustc's that no rule covers (R10): `message (its_name)`.
/// It asks for a small edit, where the compiler's own errors, `message (E0554)`, mean that
/// nothing was built.
fn is_plain_lint(id: &str, source: &str, message: &str) -> bool {
    let name = message
        .strip_suffix(')')
        .and_then(|text| text.rsplit_once('('));
    let name = name.map_or("", |(_, name)| name);
    assert!(!name.contains('('), "it was split at the last one");
    let is_lint = name.starts_with(|first: char| first.is_ascii_lowercase());
    id == "R10" && source.starts_with(CLIPPY_STEP) && is_lint && !name.contains(' ')
}

/// What fixing a finding takes: the formatter's layout findings (R11) are automatic, and
/// the rest of its findings mechanical; otherwise the language's word for the ID, else the
/// registry entry's.
fn effort_of(registry: &Registry, id: &str, source: &str, found: &Site) -> Effort {
    if FORMAT_STEPS.contains(&source) {
        return if id == "R11" {
            Effort::Auto
        } else {
            Effort::Mechanical
        };
    }
    if is_plain_lint(id, source, &found.message) {
        return Effort::Mechanical;
    }
    let language = languages::detect(&found.path).map(|language| registry.language(language));
    let own = language.and_then(|language| language.effort.get(id).copied());
    let entry = registry.find(id).map(|entry| entry.effort);
    own.or(entry).unwrap_or_default()
}

/// What leaving a finding costs: the registry entry's tier, except that a lint, a formatter's or
/// Clippy's, that guardian maps to no rule (R10) is style.
fn tier_of(registry: &Registry, id: &str, source: &str, message: &str) -> Tier {
    let is_layout = id == "R10" && FORMAT_STEPS.contains(&source);
    if is_layout || is_plain_lint(id, source, message) {
        return Tier::Style;
    }
    registry
        .find(id)
        .map_or(Tier::Structure, |entry| entry.tier)
}

/// Every finding, with the step that found it, and the steps that failed with none. The
/// fresh lint stands in for `check`'s changed lines.
fn gather<'a>(
    fresh: &[(&'static str, Site)],
    checked: Option<&'a Checked>,
) -> (Vec<(&'static str, String, Site)>, Vec<&'a Step>) {
    let mut all: Vec<(&'static str, String, Site)> = fresh
        .iter()
        .map(|(id, found)| (*id, LINT_SOURCE.to_owned(), found.clone()))
        .collect();
    let seen: HashSet<(&str, &str, usize)> = fresh
        .iter()
        .map(|(id, found)| (*id, found.path.as_str(), found.line))
        .collect();
    let mut failed_steps: Vec<&Step> = Vec::new();
    for step in checked.map_or(&[][..], |checked| checked.steps.as_slice()) {
        if step.name == LINT_CHANGED_STEP {
            continue;
        }
        if step.status == "fail" && step.findings.is_empty() {
            failed_steps.push(step);
        }
        for (id, found) in &step.findings {
            if !seen.contains(&(*id, found.path.as_str(), found.line)) {
                all.push((id, step.name.clone(), found.clone()));
            }
        }
    }
    (all, failed_steps)
}

/// The functions surviving mutants are in, by `(path, line, column)`.
type Functions = HashMap<(String, usize, usize), String>;

/// Groups the fresh lint findings and the last check's into items, in work order. A check
/// finding at a place and ID the fresh lint also has is the same finding, found twice.
fn triage(
    registry: &Registry,
    fresh: &[(&'static str, Site)],
    checked: Option<&Checked>,
    functions: &Functions,
) -> Vec<Item> {
    let (all, failed_steps) = gather(fresh, checked);
    let mut groups: HashMap<(&'static str, String, String, Effort), Vec<Site>> = HashMap::new();
    for (id, source, found) in all {
        let effort = effort_of(registry, id, &source, &found);
        // One command fixes every layout finding, so they are one item.
        let function = (id == SURVIVOR)
            .then(|| functions.get(&(found.path.clone(), found.line, found.column)))
            .flatten();
        let cause = match function {
            // Survivors in one function share a cause: no test pins it down.
            Some(name) => format!("{SURVIVED_IN} `{name}`"),
            None if effort == Effort::Auto => FORMATTER_LAYOUT.to_owned(),
            None => pattern(&found.message),
        };
        let key = (id, source, cause, effort);
        groups.entry(key).or_default().push(found);
    }
    let mut items: Vec<Item> = merge_one_word_apart(groups)
        .into_iter()
        .map(|((id, source, pattern, effort), sites)| {
            let entry = registry.find(id);
            let message = sites.first().map_or("", |found| found.message.as_str());
            Item {
                id,
                tier: tier_of(registry, id, &source, message),
                kind: entry.map_or(Kind::Rule, |entry| entry.kind),
                effort,
                source,
                pattern,
                sites,
            }
        })
        .collect();
    items.extend(
        failed_steps
            .into_iter()
            .map(|step| failed_item(registry, step)),
    );
    sort_items(&mut items);
    items
}

/// A step that failed with nothing to show (tests, fuzzing, a tool that didn't run). A
/// formatter that failed (`zig fmt --check`) is fixed by running it.
fn failed_item(registry: &Registry, step: &Step) -> Item {
    Item {
        id: "R10",
        tier: tier_of(registry, "R10", &step.name, ""),
        kind: Kind::Rule,
        effort: if FORMAT_STEPS.contains(&step.name.as_str()) {
            Effort::Auto
        } else {
            Effort::Design
        },
        source: step.name.clone(),
        pattern: format!("`{}`; its output is in `.guardian/steps/`", step.line),
        sites: Vec::new(),
    }
}

/// Work order, and each item's sites in file order.
fn sort_items(items: &mut [Item]) {
    for item in items.iter_mut() {
        item.sites
            .sort_by(|a, b| (&a.path, a.line, a.column).cmp(&(&b.path, b.line, b.column)));
    }
    items.sort_by(|a, b| {
        let key = |item: &Item| {
            (
                item.tier,
                item.kind == Kind::Suggestion,
                item.effort,
                std::cmp::Reverse(item.sites.len()),
            )
        };
        key(a)
            .cmp(&key(b))
            .then_with(|| (a.id, &a.pattern).cmp(&(b.id, &b.pattern)))
    });
}

/// Merges causes that differ in one word only, which is a name the message didn't quote:
/// `fn push takes an Allocator` and `fn build takes an Allocator` are one cause, `fn …`.
/// Only causes with the same ID, source and effort merge.
fn merge_one_word_apart(
    groups: HashMap<(&'static str, String, String, Effort), Vec<Site>>,
) -> HashMap<(&'static str, String, String, Effort), Vec<Site>> {
    type Key = (&'static str, String, String, Effort);
    let keys: Vec<Key> = groups.keys().cloned().collect();
    // Each cause with one word blanked, and the causes that blank to it.
    let mut blanked: HashMap<(&'static str, String, String, Effort), Vec<usize>> = HashMap::new();
    for (index, (id, source, cause, effort)) in keys.iter().enumerate() {
        // Survivors are grouped by function on purpose.
        if cause.starts_with(SURVIVED_IN) {
            continue;
        }
        let words: Vec<&str> = cause.split(' ').collect();
        for position in 0..words.len() {
            let mut shown = words.clone();
            shown[position] = "…";
            let key = (*id, source.clone(), shown.join(" "), *effort);
            blanked.entry(key).or_default().push(index);
        }
    }
    // The first blanked form shared by two or more causes names them all; a cause merges
    // once.
    let mut target: Vec<Option<Key>> = vec![None; keys.len()];
    let mut shared: Vec<(Key, Vec<usize>)> = blanked
        .into_iter()
        .filter(|(_, members)| members.len() > 1)
        .collect();
    shared.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.2.cmp(&b.0.2)));
    for (key, members) in shared {
        let free: Vec<usize> = members
            .into_iter()
            .filter(|&member| target[member].is_none())
            .collect();
        if free.len() > 1 {
            for member in free {
                target[member] = Some(key.clone());
            }
        }
    }
    let mut groups = groups;
    let mut merged: HashMap<Key, Vec<Site>> = HashMap::new();
    for (index, key) in keys.into_iter().enumerate() {
        let sites = groups.remove(&key).unwrap_or_default();
        let into = target[index].clone().unwrap_or(key);
        merged.entry(into).or_default().extend(sites);
    }
    merged
}

/// How current the last check is, as one phrase.
fn check_status(project: &Project, checked: Option<&Checked>) -> String {
    let Some(checked) = checked else {
        return "none yet: run `guardian check` for the build, tests, mutants and fuzzing"
            .to_owned();
    };
    let short: String = checked.commit.chars().take(7).collect();
    let now = project
        .languages()
        .and_then(|wanted| check::fingerprint(&project.root, &wanted));
    let is_current = now.is_ok_and(|now| checked.fingerprint == now);
    if is_current {
        return format!("{}, from {short}, current", checked.result);
    }
    let behind = git::run(
        &project.root,
        &["rev-list", "--count", &format!("{}..HEAD", checked.commit)],
    )
    .ok()
    .and_then(|count| count.trim().parse::<usize>().ok());
    let since = match behind {
        Some(0) => "uncommitted changes since".to_owned(),
        Some(count) => format!("{count} commit(s) since"),
        None => "changes since".to_owned(),
    };
    format!(
        "{}, from {short}, with {since}: rerun `guardian check` to refresh",
        checked.result
    )
}

fn files_of(item: &Item) -> Vec<(&str, usize)> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for found in &item.sites {
        *counts.entry(found.path.as_str()).or_default() += 1;
    }
    let mut files: Vec<(&str, usize)> = counts.into_iter().collect();
    files.sort_by_key(|&(path, count)| (std::cmp::Reverse(count), path));
    files
}

fn tier_name(tier: Tier) -> &'static str {
    match tier {
        Tier::Breaks => "breaks",
        Tier::Structure => "structure",
        Tier::Style => "style",
    }
}

fn effort_name(effort: Effort) -> &'static str {
    match effort {
        Effort::Auto => "auto",
        Effort::Mechanical => "mechanical",
        Effort::Design => "design",
    }
}

/// `69 in 12 files`, or the step's own line for a failed step.
fn size(item: &Item) -> String {
    if item.sites.is_empty() {
        return "failed".to_owned();
    }
    let files = files_of(item).len();
    format!("{} in {files} file(s)", item.sites.len())
}

/// Counts per tier: items and findings. A step that failed with none is an item alone.
fn tiers(items: &[Item]) -> Vec<(Tier, usize, usize)> {
    [Tier::Breaks, Tier::Structure, Tier::Style]
        .into_iter()
        .map(|tier| {
            let of_tier = items.iter().filter(|item| item.tier == tier);
            let groups = of_tier.clone().count();
            let found = of_tier.map(|item| item.sites.len()).sum();
            (tier, groups, found)
        })
        .collect()
}

fn steps_line(checked: &Checked) -> String {
    let parts: Vec<String> = checked
        .steps
        .iter()
        .map(|step| format!("{} {}", step.name, step.status))
        .collect();
    parts.join(" · ")
}

fn render_summary(report: &Report) -> String {
    let (items, checked, status) = (&report.items, report.checked.as_ref(), &report.status);
    let mut text = String::new();
    let found: usize = items.iter().map(|item| item.sites.len()).sum();
    line(
        &mut text,
        format_args!(
            "guardian report: {found} finding(s) in {} item(s); the plan is in {REPORT}",
            items.len()
        ),
    );
    line(&mut text, format_args!("check: {status}"));
    if let Some(checked) = checked {
        line(&mut text, format_args!("  {}", steps_line(checked)));
    }
    line(&mut text, format_args!("lint: {}", report.lint.describe()));
    summarize_audits(&mut text, report);
    if let Some(since) = &report.since {
        summarize_since(&mut text, since);
    }
    for (tier, groups, count) in tiers(items) {
        line(
            &mut text,
            format_args!(
                "{:<10} {groups:>3} item(s) {count:>6} finding(s)",
                tier_name(tier)
            ),
        );
    }
    if !items.is_empty() {
        line(&mut text, format_args!("first:"));
    }
    for (index, item) in items.iter().take(SUMMARY_ITEMS_MAX).enumerate() {
        line(
            &mut text,
            format_args!(
                "  {}. {} · {} · {} {}: {}",
                index + 1,
                tier_name(item.tier),
                effort_name(item.effort),
                item.id,
                item.source,
                shorten(&item.pattern),
            ),
        );
        line(&mut text, format_args!("     {}", size(item)));
    }
    text
}

/// The section on what is worth adding, if anything is.
fn render_worth(text: &mut String, suggestions: &[Worth]) {
    if suggestions.is_empty() {
        return;
    }
    text.push_str("\n## Worth adding\n\nGuesses from the text, which nothing above counts.\n\n");
    for Worth { what, places } in suggestions {
        assert!(!places.is_empty(), "each says where");
        line(text, format_args!("- {what}: {}.", places.join("; ")));
    }
    assert!(text.ends_with('\n'));
}

/// The summary's lines on hotspots and exceptions.
fn summarize_audits(text: &mut String, report: &Report) {
    let hot: Vec<String> = report
        .hotspots
        .iter()
        .take(HOTSPOTS_SHOWN)
        .map(|hotspot| format!("{} ({})", hotspot.path, hotspot.commits))
        .collect();
    if !hot.is_empty() {
        line(
            text,
            format_args!("hotspots (commits in 90 days): {}", hot.join(", ")),
        );
    }
    line(
        text,
        format_args!("exceptions: {}", exception_counts(&report.exceptions)),
    );
    if !report.worth_adding.is_empty() {
        let count = report.worth_adding.len();
        line(
            text,
            format_args!("worth adding: {count} suggestion(s), at the end of the plan"),
        );
    }
}

/// A pattern cut to fit a terminal line.
fn shorten(pattern: &str) -> String {
    const SHOWN_CHARACTERS_MAX: usize = 90;
    if pattern.chars().count() <= SHOWN_CHARACTERS_MAX {
        return pattern.to_owned();
    }
    let cut: String = pattern.chars().take(SHOWN_CHARACTERS_MAX - 1).collect();
    format!("{cut}…")
}

/// What to do about an item: the formatter's command, or the registry's hint.
fn fix(registry: &Registry, item: &Item) -> String {
    let of_site = item.sites.first();
    let of_site = of_site.and_then(|found| languages::detect(&found.path));
    // A formatter that failed has no sites, but its step is named for its language.
    let of_step = || item.source.split_once("-fmt").map(|(name, _)| name);
    let language = of_site.or_else(|| of_step().and_then(Language::from_name));
    if item.effort == Effort::Auto
        && let Some(language) = language
    {
        return format!("run `{}`.", registry.language(language).commands.format);
    }
    let message = item
        .sites
        .first()
        .map_or("", |found| found.message.as_str());
    if is_plain_lint(item.id, &item.source, message) {
        return "do what the message says; `cargo clippy --fix` can make some of these edits."
            .to_owned();
    }
    let entry = registry.find(item.id);
    entry.map_or_else(String::new, |entry| entry.hint_for(language).to_owned())
}

fn render_markdown(registry: &Registry, report: &Report) -> String {
    let (items, checked, status) = (&report.items, report.checked.as_ref(), &report.status);
    let mut text = String::from(
        "# guardian report\n\nWhat guardian found, as a plan of work. Regenerate with \
         `guardian report`.\n\n",
    );
    line(&mut text, format_args!("- **Check:** {status}."));
    if let Some(checked) = checked {
        line(
            &mut text,
            format_args!("- **Steps:** {}.", steps_line(checked)),
        );
    }
    line(
        &mut text,
        format_args!(
            "- **Lint:** {}, across the project.",
            report.lint.describe()
        ),
    );
    for (tier, groups, count) in tiers(items) {
        line(
            &mut text,
            format_args!(
                "- **{}:** {groups} item(s), {count} finding(s).",
                tier_name(tier)
            ),
        );
    }
    text.push_str(
        "\n## Work plan\n\nWhat breaks the program first, then structure, then style; rules \
         before suggestions; within each, the cheapest fixes first (auto, mechanical, design), \
         then the largest.\n",
    );
    render_hotspots(&mut text, &report.hotspots);
    for (index, item) in items.iter().enumerate() {
        render_item(registry, &mut text, index + 1, item);
    }
    render_exceptions(&mut text, &report.exceptions);
    render_worth(&mut text, &report.worth_adding);
    if let Some(since) = &report.since {
        render_since(&mut text, since);
    }
    text
}

/// `2 hours ago, at 1a2b3c4`.
fn when(since: &history::Since) -> String {
    let ago = history::ago(since.time, history::now());
    match &since.commit {
        Some(commit) => format!("{ago}, at {}", commit.chars().take(7).collect::<String>()),
        None => ago,
    }
}

/// `breaks 6 → 4 · structure 55 · style 185 → 190`.
fn tier_moves(since: &history::Since) -> String {
    let parts: Vec<String> = since
        .tiers
        .iter()
        .map(|&(tier, before, after)| {
            if before == after {
                format!("{} {after}", tier_name(tier))
            } else {
                format!("{} {before} → {after}", tier_name(tier))
            }
        })
        .collect();
    parts.join(" · ")
}

fn summarize_since(text: &mut String, since: &history::Since) {
    line(
        text,
        format_args!(
            "since the last report ({}): {}; {} new cause(s), {} fixed",
            when(since),
            tier_moves(since),
            since.new_causes().count(),
            since.fixed_causes().count()
        ),
    );
    if since.trend.len() > 2 {
        let totals: Vec<String> = since.trend.iter().map(usize::to_string).collect();
        line(
            text,
            format_args!(
                "trend (findings, last {} reports): {}",
                totals.len(),
                totals.join(" ")
            ),
        );
    }
}

/// What changed since the last report: the tiers, then each cause that is fixed, new,
/// better or worse.
fn render_since(text: &mut String, since: &history::Since) {
    line(
        text,
        format_args!(
            "\n## Since the last report\n\nThe last report that found something different ran \
             {}. {}.",
            when(since),
            tier_moves(since)
        ),
    );
    if since.trend.len() > 2 {
        let totals: Vec<String> = since.trend.iter().map(usize::to_string).collect();
        line(
            text,
            format_args!(
                "\nFindings over the last {} reports: {}.",
                totals.len(),
                totals.join(", ")
            ),
        );
    }
    let better: Vec<&history::Change> = since
        .moved_causes()
        .filter(|change| change.after < change.before)
        .collect();
    let worse: Vec<&history::Change> = since
        .moved_causes()
        .filter(|change| change.after > change.before)
        .collect();
    let groups: [(&str, Vec<&history::Change>); 4] = [
        ("Fixed", since.fixed_causes().collect()),
        ("Better", better),
        ("New", since.new_causes().collect()),
        ("Worse", worse),
    ];
    for (heading, changes) in groups {
        render_changes(text, heading, &changes);
    }
}

fn render_changes(text: &mut String, heading: &str, changes: &[&history::Change]) {
    if changes.is_empty() {
        return;
    }
    line(text, format_args!("\n### {heading}\n"));
    for change in changes.iter().take(CHANGES_SHOWN_MAX) {
        let entry = &change.entry;
        line(
            text,
            format_args!(
                "- {} {}: {} ({} → {}, {})",
                entry.id,
                entry.source,
                entry.pattern,
                change.before,
                change.after,
                tier_name(entry.tier)
            ),
        );
    }
    if changes.len() > CHANGES_SHOWN_MAX {
        line(
            text,
            format_args!("- and {} more", changes.len() - CHANGES_SHOWN_MAX),
        );
    }
}

/// `12, 3 weak, 1 stale`.
fn exception_counts(exceptions: &[audit::Exception]) -> String {
    let weak = exceptions.iter().filter(|found| found.is_weak()).count();
    let stale = exceptions.iter().filter(|found| found.is_stale()).count();
    format!(
        "{}, {weak} with a weak reason, {stale} stale",
        exceptions.len()
    )
}

fn render_hotspots(text: &mut String, hotspots: &[audit::Hotspot]) {
    if hotspots.is_empty() {
        return;
    }
    text.push_str(
        "\n## Hotspots\n\nFiles where findings and recent change meet: findings weighted by \
         tier (breaks 3, structure 2, style 1), times commits in the last 90 days. A fix here \
         pays back on every later change.\n\n",
    );
    for hotspot in hotspots {
        line(
            text,
            format_args!(
                "- `{}`: {} finding(s), {} commit(s)",
                hotspot.path, hotspot.findings, hotspot.commits
            ),
        );
    }
}

/// The exceptions by ID, then each weak or stale one.
fn render_exceptions(text: &mut String, exceptions: &[audit::Exception]) {
    if exceptions.is_empty() {
        return;
    }
    let mut by_id: BTreeMap<&str, usize> = BTreeMap::new();
    for found in exceptions {
        *by_id.entry(found.id).or_default() += 1;
    }
    let mut counts: Vec<(&str, usize)> = by_id.into_iter().collect();
    counts.sort_by_key(|&(id, count)| (std::cmp::Reverse(count), id));
    let listed: Vec<String> = counts
        .iter()
        .map(|(id, count)| format!("{id} ({count})"))
        .collect();
    line(
        text,
        format_args!(
            "\n## Exceptions\n\n{}: {}.",
            exception_counts(exceptions),
            listed.join(", ")
        ),
    );
    let flagged = exceptions
        .iter()
        .filter(|found| found.is_weak() || found.is_stale());
    let mut any = false;
    for found in flagged.take(EXCEPTIONS_SHOWN_MAX) {
        if !any {
            text.push_str(
                "\nA reason says why the rule can't hold here, in a sentence. A stale exception \
                 waives nothing the rules find now: delete it.\n\n",
            );
            any = true;
        }
        let what = match (found.is_weak(), found.is_stale()) {
            (true, true) => "weak and stale",
            (false, true) => "stale",
            _ => "weak",
        };
        line(
            text,
            format_args!(
                "- `{}:{}` {} ({what}): {}",
                found.path, found.line, found.id, found.reason
            ),
        );
    }
}

/// One item of the work plan: its cause, size and fix, its files, and its first sites.
fn render_item(registry: &Registry, text: &mut String, number: usize, item: &Item) {
    let title = registry
        .find(item.id)
        .map_or_else(String::new, |entry| entry.title.clone());
    crate::report::append(
        text,
        format_args!(
            "\n### {}. {} {}: {}\n\n{} · {} · {}, from `{}`.\n\n**Fix:** {}\n",
            number,
            item.id,
            title,
            item.pattern,
            tier_name(item.tier),
            effort_name(item.effort),
            size(item),
            item.source,
            fix(registry, item),
        ),
    );
    let files = files_of(item);
    if files.len() > 1 {
        let shown: Vec<String> = files
            .iter()
            .take(FILES_SHOWN_MAX)
            .map(|(path, count)| format!("`{path}` ({count})"))
            .collect();
        let more = files.len().saturating_sub(FILES_SHOWN_MAX);
        let tail = if more > 0 {
            format!(", and {more} more")
        } else {
            String::new()
        };
        line(
            text,
            format_args!("\n**Files:** {}{tail}.", shown.join(", ")),
        );
    }
    if !item.sites.is_empty() {
        text.push('\n');
    }
    for found in item.sites.iter().take(SITES_SHOWN_MAX) {
        line(
            text,
            format_args!(
                "- `{}:{}:{}` {}",
                found.path, found.line, found.column, found.message
            ),
        );
    }
    let more = item.sites.len().saturating_sub(SITES_SHOWN_MAX);
    if more > 0 {
        line(text, format_args!("- and {more} more"));
    }
}

/// Appends `arguments` as a line.
fn line(text: &mut String, arguments: std::fmt::Arguments<'_>) {
    crate::report::append(text, arguments);
    text.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT_TEXT: &str = "\
# guardian check: what ran, and what it found. Regenerate with `guardian check`.
commit: 2e250e081f6a28efe35cac1641bb79f768192244
fingerprint: 3c9e270a8d15b1b1
base: 2e250e081f6a28efe35cac1641bb79f768192244
result: fail
zig-fmt: fail (1 rule violation(s))
src/a.zig:4:1: R11 line is 107 columns; the limit is 100
  R11 Lines are 100 columns or fewer: Wrap with a trailing comma, or name a long expression.
test-debug: fail
    1/3 a.test.even...FAIL (TestUnexpectedResult)
lint-changed: fail (1 rule violation(s))
src/a.zig:9:1: R6 a global `var` is state anything can change; pass it in
callgraph: pass (0 rule violation(s))
deepest chain outside the tests, about 96 bytes in debug frames:
  a.b (96 bytes)
mutate: nothing changed to mutate
fuzz 100000 runs: pass
";

    #[test]
    fn check_reports_are_read_back() {
        let checked = parse_check(REPORT_TEXT);
        assert_eq!(checked.result, "fail");
        assert_eq!(checked.fingerprint, "3c9e270a8d15b1b1");
        let steps: Vec<(&str, &str, usize)> = checked
            .steps
            .iter()
            .map(|step| {
                (
                    step.name.as_str(),
                    step.status.as_str(),
                    step.findings.len(),
                )
            })
            .collect();
        assert_eq!(
            steps,
            [
                ("zig-fmt", "fail", 1),
                ("test-debug", "fail", 0),
                ("lint-changed", "fail", 1),
                ("callgraph", "pass", 0),
                ("mutate", "nothing", 0),
                ("fuzz 100000 runs", "pass", 0),
            ]
        );
        let (id, first) = &checked.steps[0].findings[0];
        assert_eq!((*id, first.line, first.column), ("R11", 4, 1));
        assert_eq!(first.path, "src/a.zig");
    }

    #[test]
    fn patterns_take_out_what_varies() {
        assert_eq!(
            pattern("call to main actor-isolated instance method 'orderOut' in a context"),
            "call to main actor-isolated instance method '…' in a context"
        );
        assert_eq!(
            pattern("may not be used here (E0554) in 2 places"),
            "may not be used here (E0554) in # places"
        );
        assert_eq!(
            pattern("function is 66 lines; the limit is 60"),
            "function is # lines; the limit is #"
        );
        assert_eq!(
            pattern("`RiftLayout.row` calls itself; doesn't stop"),
            "`…` calls itself; doesn't stop"
        );
        assert_eq!(pattern("an \"open\" quote"), "an \"…\" quote");
        assert_eq!(pattern("it's 'unclosed"), "it's 'unclosed");
    }

    #[test]
    fn causes_one_word_apart_merge() {
        let mut groups = HashMap::new();
        let site = |line: usize| Site {
            path: "a.zig".to_owned(),
            line,
            column: 1,
            message: String::new(),
        };
        for (line, cause) in [
            (1, "fn push takes an Allocator"),
            (2, "fn build takes an Allocator"),
            (3, "fn pop takes an Allocator"),
            (4, "a different cause entirely"),
        ] {
            let key = ("R3", "lint".to_owned(), cause.to_owned(), Effort::Design);
            groups.insert(key, vec![site(line)]);
        }
        let merged = merge_one_word_apart(groups);
        let mut causes: Vec<(String, usize)> = merged
            .into_iter()
            .map(|((_, _, cause, _), sites)| (cause, sites.len()))
            .collect();
        causes.sort();
        assert_eq!(
            causes,
            [
                ("a different cause entirely".to_owned(), 1),
                ("fn … takes an Allocator".to_owned(), 3),
            ]
        );
    }

    #[test]
    fn findings_group_by_cause_in_work_order() {
        let registry = crate::registry::load().expect("the shipped registry is valid");
        let checked = parse_check(REPORT_TEXT);
        let fresh = vec![
            (
                "R6",
                Site {
                    path: "src/a.zig".to_owned(),
                    line: 9,
                    column: 1,
                    message: "a global `var` is state anything can change; pass it in".to_owned(),
                },
            ),
            (
                "R4",
                Site {
                    path: "src/b.zig".to_owned(),
                    line: 1,
                    column: 1,
                    message: "function is 61 lines; the limit is 60".to_owned(),
                },
            ),
        ];
        let items = triage(&registry, &fresh, Some(&checked), &Functions::new());
        let order: Vec<(&str, &str, Effort, usize)> = items
            .iter()
            .map(|item| (item.id, item.source.as_str(), item.effort, item.sites.len()))
            .collect();
        assert_eq!(
            order,
            [
                ("R10", "test-debug", Effort::Design, 0),
                ("R4", "lint", Effort::Design, 1),
                ("R6", "lint", Effort::Design, 1),
                ("R11", "zig-fmt", Effort::Auto, 1),
            ],
            "the lint-changed R6 is the fresh lint's, found twice"
        );
        assert_eq!(items[0].tier, Tier::Breaks);
        assert!(fix(&registry, &items[3]).contains("zig fmt"));
        let step = parse_check("rust-fmt: fail\n").steps.remove(0);
        let unformatted = failed_item(&registry, &step);
        assert_eq!(fix(&registry, &unformatted), "run `cargo fmt`.");
    }

    /// A lint that no rule covers is a small edit; an error of the compiler's breaks the build.
    #[test]
    fn plain_lints_are_told_from_compile_errors() {
        let registry = crate::registry::load().expect("the shipped registry is valid");
        let text = "rust-clippy: fail (2 rule violation(s); guardian's levels)\n\
                    src/a.rs:3:1: R10 type does not implement `Debug` (missing_debug)\n\
                    src/a.rs:1:1: R10 may not be used here (E0554)\n";
        let checked = parse_check(text);
        let items = triage(&registry, &[], Some(&checked), &Functions::new());
        let found: Vec<(Tier, Effort)> = items.iter().map(|i| (i.tier, i.effort)).collect();
        assert_eq!(
            found,
            [
                (Tier::Breaks, Effort::Design),
                (Tier::Style, Effort::Mechanical)
            ]
        );
        assert!(items[0].pattern.contains("(E0554)"));
        assert!(fix(&registry, &items[1]).contains("cargo clippy --fix"));
        let counted: usize = tiers(&items).iter().map(|(_, _, count)| count).sum();
        assert_eq!(counted, 2);
    }

    /// Random edits of a report never panic the reader, and every finding it keeps has a
    /// place.
    #[test]
    fn fuzz_check_report_reader() {
        use crate::testing::{check, ensure};
        const PIECES: [&str; 8] = [": ", ":1:2: ", "R11 ", "fail", "\n", "  ", "result: ", "#"];
        check("check report reader", |generator| {
            let text = generator.mutate(REPORT_TEXT, &PIECES)?;
            let checked = parse_check(&text);
            for step in &checked.steps {
                ensure(!step.name.is_empty(), || {
                    format!("a step with no name in {text:?}")
                })?;
                for (_, found) in &step.findings {
                    ensure(!found.path.is_empty(), || format!("no path in {text:?}"))?;
                }
            }
            ensure(!pattern(&text).is_empty() || text.is_empty(), || {
                format!("no pattern for {text:?}")
            })
        });
    }
}
