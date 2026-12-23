//! Git: what changed since a revision, line by line, and a fingerprint of the working tree.
//!
//! R3 exception: guardian is a short-lived tool. It allocates what each file and command
//! needs, and the operating system takes it all back when it exits.

use crate::finding::Finding;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

/// Git's hash for a tree with no files: the base before the first commit.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The most files a hash covers; a search for more of them stops.
pub const FILES_MAX: usize = 20_000;

/// The lines of one file that changed. Line numbers are 1-based and ranges inclusive.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChangedLines {
    /// Untracked, or added since the base: every line counts as changed.
    pub new_file: bool,
    pub ranges: Vec<(usize, usize)>,
}

/// Has git leave out what is in `folder/.guardian`, in a project whose own `.gitignore` doesn't.
/// Only what is directly in that folder is named: with `*`, a tool that reads `.gitignore` files
/// would pass over every file of the copies in it.
pub fn ignore_own_folder(folder: &Path) {
    assert!(folder.is_absolute(), "threads don't choose the folder");
    let own = folder.join(".guardian");
    let path = own.join(".gitignore");
    if path.exists() {
        return;
    }
    let written = std::fs::create_dir_all(&own).and_then(|()| std::fs::write(&path, "/*\n"));
    if let Err(error) = written {
        eprintln!("guardian: {}: {error}", path.display()); // It is only untidy without.
    }
}

/// Runs git in `root` and returns its standard output.
pub fn run(root: &Path, arguments: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(arguments)
        .output()
        .map_err(|error| format!("git: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {}: {}", arguments.join(" "), stderr.trim()));
    }
    String::from_utf8(output.stdout).map_err(|error| format!("git output: {error}"))
}

/// The commit at HEAD, or None before the first commit.
pub fn head(root: &Path) -> Option<String> {
    let output = run(root, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).ok()?;
    Some(output.trim().to_owned())
}

/// `base` as a revision git can compare against. Before the first commit there is no
/// `HEAD`, so compare against the empty tree: every file is then new.
pub fn resolve_base(root: &Path, base: &str) -> Result<String, String> {
    assert_ne!(base, "");
    // The empty tree isn't a commit, but it is what a repository with none compares against.
    if base == EMPTY_TREE {
        return Ok(base.to_owned());
    }
    let commit = format!("{base}^{{commit}}");
    if run(root, &["rev-parse", "--verify", "--quiet", &commit]).is_ok() {
        return Ok(base.to_owned());
    }
    if base == "HEAD" {
        return Ok(EMPTY_TREE.to_owned());
    }
    Err(format!("{base} is not a commit in this repository"))
}

/// Every file changed since `base` under the pathspecs, with its changed lines. Untracked
/// files count as entirely new; deleted files are left out.
pub fn changed(
    root: &Path,
    base: &str,
    pathspecs: &[String],
) -> Result<BTreeMap<String, ChangedLines>, String> {
    let base = resolve_base(root, base)?;
    let mut arguments = vec!["diff", "-U0", "--no-color", "--no-ext-diff", "--no-prefix"];
    arguments.extend(["--no-renames", &base, "--"]);
    arguments.extend(pathspecs.iter().map(String::as_str));
    let mut changed = parse_diff(&run(root, &arguments)?)?;

    let mut untracked = vec!["ls-files", "-z", "--others", "--exclude-standard", "--"];
    untracked.extend(pathspecs.iter().map(String::as_str));
    for path in run(root, &untracked)?
        .split('\0')
        .filter(|path| !path.is_empty())
    {
        changed.insert(
            path.to_owned(),
            ChangedLines {
                new_file: true,
                ranges: Vec::new(),
            },
        );
    }
    Ok(changed)
}

/// Reads `git diff -U0 --no-prefix`: `+++ path` names a file, and each hunk header
/// `@@ -a,b +c,d @@` changes lines c to c + d - 1. A file that was `/dev/null` is new.
pub fn parse_diff(diff: &str) -> Result<BTreeMap<String, ChangedLines>, String> {
    let mut changed: BTreeMap<String, ChangedLines> = BTreeMap::new();
    let mut current: Option<String> = None;
    let mut was_absent = false;
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("--- ") {
            was_absent = path == "/dev/null";
        } else if let Some(path) = line.strip_prefix("+++ ") {
            current = (path != "/dev/null").then(|| path.to_owned());
            if let Some(name) = &current {
                changed.entry(name.clone()).or_default().new_file = was_absent;
            }
        } else if line.starts_with("@@ ") {
            let Some(path) = &current else {
                continue;
            };
            match parse_hunk(line).ok_or_else(|| format!("bad diff hunk: {line}"))? {
                Hunk::Lines(first, last) => {
                    changed
                        .entry(path.clone())
                        .or_default()
                        .ranges
                        .push((first, last));
                }
                Hunk::Deletion => {}
            }
        }
    }
    Ok(changed)
}

/// What a hunk did to the new side of the diff.
#[derive(Debug, PartialEq, Eq)]
enum Hunk {
    /// Lines first to last, inclusive, are new or changed.
    Lines(usize, usize),
    /// Lines were only removed.
    Deletion,
}

/// The new-side line range of a hunk header.
fn parse_hunk(header: &str) -> Option<Hunk> {
    let new_side = header
        .split(' ')
        .find_map(|field| field.strip_prefix('+'))?;
    let (start, count) = match new_side.split_once(',') {
        Some((start, count)) => (start.parse::<usize>().ok()?, count.parse::<usize>().ok()?),
        None => (new_side.parse::<usize>().ok()?, 1),
    };
    if count == 0 {
        return Some(Hunk::Deletion);
    }
    // Lines are 1-based, so a hunk with lines in it can't start at 0; and a range past the
    // end of memory isn't a range. Both are a bad hunk, not a panic.
    if start == 0 {
        return None;
    }
    Some(Hunk::Lines(start, start.checked_add(count - 1)?))
}

/// The findings that touch a changed line. A finding about a whole file counts only for a
/// new file: an old file's average isn't the fault of the lines that changed.
pub fn keep_changed(findings: Vec<Finding>, lines: &ChangedLines) -> Vec<Finding> {
    if lines.new_file {
        return findings;
    }
    findings
        .into_iter()
        .filter(|finding| !finding.whole_file)
        .filter(|finding| {
            lines
                .ranges
                .iter()
                .any(|&(first, last)| finding.line <= last && first <= finding.line_last)
        })
        .collect()
}

/// A stable 64-bit FNV-1a hash, for fingerprints that must match across guardian builds.
#[derive(Debug, Clone)]
pub struct Fingerprint(u64);

impl Default for Fingerprint {
    fn default() -> Fingerprint {
        Fingerprint::new()
    }
}

impl Fingerprint {
    pub fn new() -> Fingerprint {
        Fingerprint(0xcbf2_9ce4_8422_2325)
    }

    pub fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
        // A separator, so ("ab", "c") and ("a", "bc") differ.
        self.0 = self.0.wrapping_mul(0x0100_0000_01b3) ^ 0xff;
    }

    /// Every file under `root` but build outputs and caches, by name and contents.
    pub fn folder(&mut self, root: &Path) {
        let mut files = BTreeSet::new();
        collect_files(root, root, &mut files);
        assert!(files.len() <= FILES_MAX);
        for file in files {
            self.update(file.as_bytes());
            self.update(&crate::read::to_hash(&root.join(&file)));
        }
    }

    pub fn hex(&self) -> String {
        format!("{:016x}", self.0)
    }
}

/// A hash of each file's contents, read on every core. None for one that isn't there. A folder,
/// which is how git lists a submodule, counts by all that is in it.
pub fn hash_files(root: &Path, paths: &[String]) -> Vec<Option<String>> {
    assert!(root.is_absolute(), "threads don't choose the folder");
    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let share = paths.len().div_ceil(threads).max(1);
    let hashes: Vec<Option<String>> = std::thread::scope(|scope| {
        let hash = |chunk: &[String]| -> Vec<Option<String>> {
            chunk
                .iter()
                .map(|path| hash_file(&root.join(path)))
                .collect()
        };
        let handles: Vec<_> = paths
            .chunks(share)
            .map(|chunk| scope.spawn(move || hash(chunk)))
            .collect();
        let handles = handles.into_iter();
        handles
            .flat_map(|handle| handle.join().expect("reading files doesn't panic"))
            .collect()
    });
    assert_eq!(hashes.len(), paths.len());
    hashes
}

fn hash_file(path: &Path) -> Option<String> {
    let mut fingerprint = Fingerprint::new();
    match std::fs::read(path) {
        Ok(contents) => fingerprint.update(&contents),
        Err(_) if path.is_dir() => fingerprint.folder(path),
        Err(_) => return None,
    }
    let hash = fingerprint.hex();
    assert_eq!(hash.len(), 16, "64 bits in hex");
    Some(hash)
}

/// Adds the files under `folder`, but for build outputs and caches: relative to `root` where
/// they are inside it.
pub fn collect_files(root: &Path, folder: &Path, files: &mut BTreeSet<String>) {
    let mut pending = vec![folder.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).into_iter().flatten().flatten() {
            let is_output = crate::languages::is_build_output(&next, &entry.file_name());
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && !is_output {
                pending.push(entry.path());
            } else if kind.is_file() && files.len() < FILES_MAX {
                let path = entry.path();
                let shown = crate::read::inside(&path, root);
                files.insert(shown.to_string_lossy().into_owned());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder's hash covers each file's name and contents, but not what a build writes.
    #[test]
    fn a_folder_hash_covers_its_files() {
        let dir = crate::testing::TempDir::new("folder-hash");
        dir.write("a/b.zig", "1");
        dir.write(".git/HEAD", "x");
        let mut files = BTreeSet::new();
        collect_files(dir.path(), &dir.path().join("a"), &mut files);
        assert_eq!(files, BTreeSet::from(["a/b.zig".to_owned()]));
        let hash = || {
            let mut fingerprint = Fingerprint::new();
            fingerprint.folder(dir.path());
            fingerprint.hex()
        };
        let first = hash();
        dir.write(".git/HEAD", "y");
        assert_eq!(hash(), first);
        dir.write("a/b.zig", "2");
        assert_ne!(hash(), first);
    }

    /// Each hash goes with its own file, however many threads read them.
    #[test]
    fn files_are_hashed_in_their_order() {
        let dir = crate::testing::TempDir::new("hash-files");
        let paths: Vec<String> = (0..50).map(|number| format!("{number}.zig")).collect();
        for path in &paths[1..] {
            dir.write(path, path);
        }
        let hashes = hash_files(dir.path(), &paths);
        assert_eq!(hashes[0], None, "it was never written");
        for (path, hash) in paths.iter().zip(&hashes).skip(1) {
            assert_eq!(*hash, hash_file(&dir.path().join(path)), "{path}");
        }
        let distinct: BTreeSet<&Option<String>> = hashes.iter().collect();
        assert_eq!(distinct.len(), paths.len());
        assert_eq!(hash_files(dir.path(), &[]), Vec::<Option<String>>::new());
    }

    /// Seeded random edits of a real diff: nothing panics, and every range is 1-based and in
    /// order.
    #[test]
    fn fuzz_parse_diff() {
        use crate::testing::{check, ensure};
        const SEED: &str = "--- a.zig\n+++ a.zig\n@@ -1,0 +2,3 @@\n@@ -9 +11,0 @@\n--- \
         /dev/null\n+++ b.zig\n@@ -0,0 +1,2 @@\n";
        const PIECES: [&str; 8] = [
            "@@ ",
            "+",
            "-",
            ",",
            "0",
            "18446744073709551615",
            "+++ ",
            "\n",
        ];
        check("diff parser", |generator| {
            let text = generator.mutate(SEED, &PIECES)?;
            let Ok(changed) = parse_diff(&text) else {
                return Ok(());
            };
            for lines in changed.values() {
                for &(first, last) in &lines.ranges {
                    ensure(1 <= first && first <= last, || {
                        format!("{first}..{last} from {text:?}")
                    })?;
                }
            }
            Ok(())
        });
    }

    /// Every set of up to two changed ranges and two findings on a five-line file: a finding
    /// is kept exactly when a line it covers changed. The oracle checks line by line.
    #[test]
    fn keep_changed_matches_line_by_line_for_every_small_case() {
        use crate::testing::{Gen, Stop, ensure, exhaustive};
        const LINES: usize = 5;
        fn span(generator: &mut Gen) -> Result<(usize, usize), Stop> {
            let first = generator.below(LINES)? + 1;
            let last = first + generator.below(LINES + 1 - first)?;
            Ok((first, last))
        }
        let (_, is_all) = exhaustive("keep_changed", 12, 2_000_000, |generator| {
            let new_file = generator.below(2)? == 1;
            let mut ranges = Vec::new();
            for _ in 0..generator.below(3)? {
                ranges.push(span(generator)?);
            }
            let mut findings = Vec::new();
            for _ in 0..generator.below(3)? {
                let (line, line_last) = span(generator)?;
                let mut finding = Finding::at("R4", line, 1, String::new());
                finding.line_last = line_last;
                finding.whole_file = generator.below(2)? == 1;
                findings.push(finding);
            }
            let changed = |line: usize| ranges.iter().any(|&(a, b)| (a..=b).contains(&line));
            let expected: Vec<Finding> = findings
                .iter()
                .filter(|finding| {
                    new_file
                        || !finding.whole_file && (finding.line..=finding.line_last).any(changed)
                })
                .cloned()
                .collect();
            let lines = ChangedLines {
                new_file,
                ranges: ranges.clone(),
            };
            let kept = keep_changed(findings, &lines);
            ensure(kept == expected, || format!("{ranges:?}: {kept:?}"))
        });
        assert!(is_all, "the bound covers every case");
    }

    #[test]
    fn hunks_give_new_side_ranges() {
        assert_eq!(parse_hunk("@@ -3,2 +5,4 @@ fn f"), Some(Hunk::Lines(5, 8)));
        assert_eq!(parse_hunk("@@ -3 +7 @@"), Some(Hunk::Lines(7, 7)));
        assert_eq!(parse_hunk("@@ -3,2 +4,0 @@"), Some(Hunk::Deletion));
        assert_eq!(parse_hunk("@@ nonsense @@"), None);
        // Found by the git_diff fuzz target: a 0 start with lines in it, and an overflow.
        assert_eq!(parse_hunk("@@ -1 +0,2 @@"), None);
        assert_eq!(parse_hunk(&format!("@@ -1 +{},2 @@", usize::MAX)), None);
    }

    /// A diff names each file's changed lines; deletions and removed files add nothing, and a
    /// file that didn't exist at the base is new.
    #[test]
    fn diffs_parse_into_changed_lines() {
        let diff = "\
diff --git a.zig a.zig
--- a.zig
+++ a.zig
@@ -1,0 +2,3 @@
@@ -9 +11,0 @@
diff --git gone.zig gone.zig
--- gone.zig
+++ /dev/null
@@ -1,4 +0,0 @@
diff --git fresh.zig fresh.zig
--- /dev/null
+++ fresh.zig
@@ -0,0 +1,2 @@
";
        let changed = parse_diff(diff).expect("the diff parses");
        assert_eq!(
            changed["a.zig"],
            ChangedLines {
                new_file: false,
                ranges: vec![(2, 4)]
            }
        );
        assert!(!changed.contains_key("gone.zig"));
        assert!(changed["fresh.zig"].new_file);
    }

    /// Only findings that overlap a changed range survive, and whole-file findings only in a
    /// new file.
    #[test]
    fn keep_changed_filters_by_range() {
        let mut function = Finding::at("R4", 10, 1, "long".to_owned());
        function.line_last = 80;
        let mut average = Finding::at("R5", 1, 1, "average".to_owned());
        average.whole_file = true;
        let outside = Finding::at("R11", 3, 101, "long line".to_owned());
        let findings = vec![function.clone(), average.clone(), outside];
        let lines = ChangedLines {
            new_file: false,
            ranges: vec![(50, 50)],
        };
        assert_eq!(keep_changed(findings.clone(), &lines), vec![function]);
        let new_file = ChangedLines {
            new_file: true,
            ranges: Vec::new(),
        };
        assert_eq!(keep_changed(findings, &new_file).len(), 3);
    }

    #[test]
    fn fingerprints_separate_their_parts() {
        let print = |parts: &[&str]| {
            let mut fingerprint = Fingerprint::new();
            for part in parts {
                fingerprint.update(part.as_bytes());
            }
            fingerprint.hex()
        };
        let first = print(&["ab", "c"]);
        assert_eq!(first, print(&["ab", "c"]), "the same parts print the same");
        assert_ne!(print(&["ab", "c"]), print(&["a", "bc"]));
    }
}
