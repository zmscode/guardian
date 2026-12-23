//! Many mutants in one build, for Rust's mutation testing: each file is written with every
//! mutant it can hold behind a switch, `crate::guardian_mutant::on(N)`, which is true only for
//! the mutant that `VARIABLE` names. So one build tests them all, each by a run of the tests.
//!
//! Each mutant has a site of one of these shapes, and each operand is evaluated once and in its
//! order:
//!
//! - a comparison: `a < b` becomes `(if on(N) { (a) <= b } else { (a) < b })`. Both are written
//!   whole, because the compiler converts an operand to the type of the other only where it
//!   stands beside the operator: `bytes.get(..2) == Some(b"II")` compiles, and doesn't once
//!   either side has a name. Only one of the two runs. The first holds no other switch, as no
//!   other mutant is chosen when it runs, so nested sites don't double the text each time. What
//!   it gives is a `bool`, so nothing needs the operands' temporaries after it.
//! - `+` and `-`: `a + b` becomes `(match ((a), (b)) { (l, r) => if on(N) { l - r } else
//!   { l + r } })`. A `match` keeps the operands' temporaries alive for the whole expression, as
//!   the operator did; a `let` wouldn't.
//! - `&&` and `||`, which keep `b` lazy: `(match ((a), on(N)) { (l, s) => if l == s { s } else
//!   { (b) } })` is `a && b` when `s` is false and `a || b` when it is true.
//! - a literal: `0` becomes `(if on(N) { 1 } else { 0 })`.
//! - a function's body: `if on(N) { return true; }` goes first in it.
//!
//! Some places can't hold a switch, and their mutants are built one at a time: what the compiler
//! works out (`const fn`, constants, statics, array lengths, enum values, const generics),
//! patterns, and an `&&` or `||` with a `let` in it.
//!
//! With `REACH` set to a file, each switch writes its number there when it is first reached, and
//! again with the count each time that doubles, so the tests that reach each mutant can be told
//! from those that don't. With `TURNS` set, the chosen mutant's switch ends the process once it
//! is reached more often than that: a loop that goes on for ever is found in a moment, however
//! busy the machine is, and only one that passes no switch is left to a time limit.
//!
//! Where each mutant can sit is `mutants::sites`, found on syn's tree. The expansion is a list
//! of edits, each an insertion or a replacement at one place in the file, applied in one pass:
//! sites nest, but no walk of the nesting is needed.
//!
//! R3 exception: guardian is a short-lived tool. It allocates what each file and command
//! needs, and the operating system takes it all back when it exits.

pub use super::mutants::Site;
use crate::mutate::{Kind, Mutant};
use std::collections::BTreeMap;

/// The variable that chooses the mutant. Zero, or none, chooses none.
pub const VARIABLE: &str = "GUARDIAN_RUST_MUTANT";
/// The variable that names the file where the switches reached are written.
pub const REACH: &str = "GUARDIAN_RUST_REACH";
/// The variable that says how often the chosen mutant's switch may be reached.
pub const TURNS: &str = "GUARDIAN_RUST_TURNS";
/// What a process that went past `TURNS` prints as it ends.
pub const ENDLESS: &str = "guardian: this mutant's switch was reached too often";
/// The module that holds the switch, at each crate's root.
const MODULE: &str = "guardian_mutant";

/// One mutant to compile in: its number, what it changes, and where it sits.
#[derive(Debug, Clone)]
pub struct Choice<'a> {
    pub number: u32,
    pub mutant: &'a Mutant,
    pub site: Site,
}

/// A file with its mutants behind switches, and where each mutant's text is in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expanded {
    pub text: String,
    /// Each mutant's number, with the byte range of its site in `text`.
    pub ranges: Vec<(u32, usize, usize)>,
}

impl Expanded {
    /// The mutant whose site holds the byte at `at`: the innermost, as an error there is most
    /// likely its own.
    pub fn blame(&self, at: usize) -> Option<u32> {
        let holding = self.ranges.iter();
        let holding = holding.filter(|&&(_, start, end)| start <= at && at < end);
        let &(number, start, end) = holding.min_by_key(|&&(_, start, end)| end - start)?;
        assert!(start <= at, "the site starts at or before the byte");
        assert!(at < end, "and ends after it");
        Some(number)
    }
}

/// What an edit does at its place.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    /// Writes text, and marks where a site starts in the result.
    Open(String, u32),
    /// Writes text, and marks where a site ends.
    Close(String, u32),
    /// Writes text in place of the original's up to `end`.
    Replace(String, usize),
}

/// An edit at a place in the original text. At one place, the sites that end there close
/// first, innermost first; then those that start there open, outermost first; then the token
/// there is replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Edit {
    at: usize,
    /// Orders the edits at one place.
    order: (u8, i64),
    action: Action,
}

/// The text with each chosen mutant behind its switch.
pub fn expand(text: &str, chosen: &[Choice<'_>]) -> Expanded {
    let edits = chosen.iter().flat_map(|choice| edits_of(text, choice));
    let mut edits: Vec<Edit> = edits.collect();
    edits.sort_by_key(|edit| (edit.at, edit.order));
    let mut out = String::with_capacity(text.len() * 2);
    let mut starts: BTreeMap<u32, usize> = BTreeMap::new();
    let mut ranges = Vec::with_capacity(chosen.len());
    let mut copied = 0;
    for edit in edits {
        assert!(
            edit.at >= copied,
            "replacements don't overlap the edits after them"
        );
        out.push_str(&text[copied..edit.at]);
        copied = edit.at;
        match edit.action {
            Action::Open(inserted, number) => {
                starts.insert(number, out.len());
                out.push_str(&inserted);
            }
            Action::Close(inserted, number) => {
                out.push_str(&inserted);
                let start = starts.get(&number).copied().unwrap_or(0);
                ranges.push((number, start, out.len()));
            }
            Action::Replace(inserted, end) => {
                out.push_str(&inserted);
                copied = end;
            }
        }
    }
    out.push_str(&text[copied..]);
    assert_eq!(ranges.len(), chosen.len(), "each site closes");
    assert!(out.len() >= text.len(), "every edit adds to the text");
    Expanded { text: out, ranges }
}

/// The call that is true for this mutant.
fn switch(number: u32) -> String {
    format!("crate::{MODULE}::on({number})")
}

/// The edits that put one mutant behind its switch.
fn edits_of(text: &str, choice: &Choice<'_>) -> Vec<Edit> {
    let (mutant, number) = (choice.mutant, choice.number);
    let (start, end) = (mutant.start, mutant.end);
    assert!(start < end, "a mutant changes some text");
    assert!(end <= text.len(), "in this file");
    let on = switch(number);
    let size = i64::try_from(end - start).expect("a file is under 2^63 bytes");
    let open = |at: usize, inserted: String, width: i64| Edit {
        at,
        order: (1, -width),
        action: Action::Open(inserted, number),
    };
    let close = |at: usize, inserted: String, width: i64| Edit {
        at,
        order: (0, width),
        action: Action::Close(inserted, number),
    };
    let replace = |inserted: String| Edit {
        at: start,
        order: (2, 0),
        action: Action::Replace(inserted, end),
    };
    match choice.site {
        Site::Literal => {
            let (original, replacement) = (&mutant.original, &mutant.replacement);
            let inserted = format!("(if {on} {{ {replacement} }} else {{ {original} }})");
            vec![
                open(start, String::new(), size),
                replace(inserted),
                close(end, String::new(), size),
            ]
        }
        Site::Body => {
            let returned = match mutant.replacement.as_str() {
                "{ true }" => "return true;",
                "{ false }" => "return false;",
                _ => "return;",
            };
            let inserted = format!(" if {on} {{ {returned} }}");
            vec![
                open(start + 1, inserted, size),
                close(end, String::new(), size),
            ]
        }
        Site::Operator { whole, .. } => {
            assert!(whole.0 < start, "the left operand comes first");
            let width = i64::try_from(whole.1 - whole.0).expect("a file is under 2^63 bytes");
            let operands = (&text[whole.0..start], &text[end..whole.1]);
            let (before, between, after) = operator_pieces(mutant, &on, operands);
            vec![
                open(whole.0, before, width),
                replace(between),
                close(whole.1, after, width),
            ]
        }
    }
}

/// What goes before the left operand, between the operands in place of the operator, and
/// after the right operand. `operands` are the text on each side of the operator.
fn operator_pieces(mutant: &Mutant, on: &str, operands: (&str, &str)) -> (String, String, String) {
    let (original, replacement) = (mutant.original.as_str(), mutant.replacement.as_str());
    assert_ne!(original, replacement, "a mutant changes its operator");
    assert!(on.starts_with("crate::"), "the switch is the crate's own");
    let (l, r) = ("guardian_l", "guardian_r");
    match mutant.kind {
        Kind::Logic => {
            // `&&` when the switch's value is false, `||` when it is true.
            let switched = if original == "&&" {
                on.to_owned()
            } else {
                format!("!{on}")
            };
            let pick = format!("if {l} == guardian_s {{ guardian_s }} else {{ (");
            (
                "(match ((".to_owned(),
                format!("), {switched}) {{ ({l}, guardian_s) => {pick}"),
                ") } })".to_owned(),
            )
        }
        Kind::Arithmetic => {
            let chosen =
                format!("if {on} {{ {l} {replacement} {r} }} else {{ {l} {original} {r} }}");
            (
                "(match ((".to_owned(),
                "), (".to_owned(),
                format!(")) {{ ({l}, {r}) => {chosen} }})"),
            )
        }
        // Comparisons. The rest are Zig's kinds, which have no site here.
        Kind::Comparison
        | Kind::Equality
        | Kind::Constant
        | Kind::Negation
        | Kind::Condition
        | Kind::Statement
        | Kind::DefaultReturn
        | Kind::Unreachable
        | Kind::Errdefer
        | Kind::Boundary
        | Kind::RangeEnd
        | Kind::Prong => {
            // The left operand is in brackets, as a block can't begin with `match a {} == b`. A
            // line comment at its end has its line break before the operator.
            let (left, right) = operands;
            (
                format!("(if {on} {{ ({left}) {replacement}{right} }} else {{ ("),
                format!(") {original}"),
                " })".to_owned(),
            )
        }
    }
}

/// The module that each crate root gets, with room to note the switches up to `highest` as
/// reached.
pub fn module(highest: u32) -> String {
    assert!(highest > 0, "a build with no mutant needs no switch");
    let slots = highest.checked_add(1).expect("fewer than 2^32 mutants");
    format!(
        "
#[doc(hidden)]
pub mod {MODULE} {{
    use std::io::Write as _;
    use std::sync::atomic::{{AtomicUsize, Ordering}};

    static SEEN: [AtomicUsize; {slots}] = [const {{ AtomicUsize::new(0) }}; {slots}];
    static TURNS: AtomicUsize = AtomicUsize::new(0);

    struct Chosen {{
        number: u32,
        reach: Option<std::path::PathBuf>,
        turns_max: usize,
    }}

    fn chosen() -> &'static Chosen {{
        static CHOSEN: std::sync::OnceLock<Chosen> = std::sync::OnceLock::new();
        CHOSEN.get_or_init(|| Chosen {{
            number: std::env::var(\"{VARIABLE}\")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0),
            reach: std::env::var_os(\"{REACH}\").map(std::path::PathBuf::from),
            turns_max: std::env::var(\"{TURNS}\")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(usize::MAX),
        }})
    }}

    pub fn on(number: u32) -> bool {{
        let chosen = chosen();
        if let Some(path) = &chosen.reach {{
            let seen = usize::try_from(number).ok().and_then(|index| SEEN.get(index));
            let count = seen.map_or(0, |seen| seen.fetch_add(1, Ordering::Relaxed) + 1);
            if count.is_power_of_two() {{
                let file = std::fs::OpenOptions::new().append(true).create(true).open(path);
                if let Ok(mut file) = file {{
                    let _ = writeln!(file, \"{{number}} {{count}}\");
                }}
            }}
        }}
        if chosen.number != number {{
            return false;
        }}
        if TURNS.fetch_add(1, Ordering::Relaxed) >= chosen.turns_max {{
            let _ = writeln!(std::io::stderr(), \"{ENDLESS}\");
            std::process::exit(1);
        }}
        true
    }}
}}
"
    )
}

/// The switches a run wrote to its `REACH` file, each with how often it was reached, to within
/// half.
pub fn reached(text: &str) -> BTreeMap<u32, u64> {
    let mut reached = BTreeMap::new();
    for line in text.lines() {
        let Some((number, count)) = line.split_once(' ') else {
            continue;
        };
        if let (Ok(number), Ok(count)) = (number.parse::<u32>(), count.parse::<u64>()) {
            let most = reached.entry(number).or_default();
            *most = count.max(*most);
        }
    }
    assert!(!reached.contains_key(&0), "no mutant is numbered 0");
    assert!(reached.len() <= text.lines().count());
    reached
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::rust::mutants;

    /// Each mutant of `text` that has a site, numbered from 1.
    fn chosen<'a>(text: &str, found: &'a [Mutant]) -> Vec<Choice<'a>> {
        let sites = mutants::sites(text).expect("the text parses");
        let with_sites = found
            .iter()
            .filter_map(|mutant| Some((mutant, *sites.get(&(mutant.start, mutant.end))?)));
        with_sites
            .zip(1..)
            .map(|((mutant, site), number)| Choice {
                number,
                mutant,
                site,
            })
            .collect()
    }

    /// Patterns, types, array lengths, constants, `const fn` and tests hold no switch; an
    /// expression, a body and a `let` chain's comparison do.
    #[test]
    fn only_runtime_code_has_sites() {
        let text = "\
fn f(a: u8, v: Option<u8>) -> bool {
    let x: [u8; 1] = [0; 1];
    if let Some(1) = v && a < 1 { return true; }
    matches!(a, 0) || a == 1
}
const N: u8 = 1 + 1;
const fn g(a: u8) -> u8 { a + 1 }
enum E { A = 0 }
#[cfg(test)]
mod tests { fn t() -> bool { 1 == 0 } }
";
        let found = mutants::sites(text).expect("the text parses");
        let mut shapes: Vec<&str> = found
            .iter()
            .map(|(&(start, end), _)| &text[start..end])
            .collect();
        shapes.sort_unstable();
        // The body, `[0; 1]`'s value, `<` and its `1`, `||`, `==` and its `1`.
        assert_eq!(found.len(), 7, "{shapes:?}");
        for shape in ["<", "||", "=="] {
            assert!(shapes.contains(&shape), "{shapes:?}");
        }
        assert!(!shapes.contains(&"&&"), "a `let` chain's `&&` can't move");
        assert!(
            !shapes.contains(&"+"),
            "constants and `const fn` are the compiler's"
        );
    }

    /// Every shape expands, each mutant's site is found again in the result, and nested sites
    /// close inside their parents.
    #[test]
    fn nested_sites_expand_in_one_pass() {
        let text = "fn f(a: u8, b: u8) -> bool { a + 1 < b && b == 0 }\n";
        let found = mutants::mutants("src/lib.rs", text);
        let chosen = chosen(text, &found);
        assert_eq!(chosen.len(), found.len(), "every mutant here has a site");
        let expanded = expand(text, &chosen);
        assert_eq!(expanded.ranges.len(), chosen.len());
        for choice in &chosen {
            assert!(
                expanded.text.contains(&switch(choice.number)),
                "{}",
                expanded.text
            );
        }
        let range = |number: u32| {
            let known = expanded.ranges.iter().find(|range| range.0 == number);
            known
                .map(|&(_, start, end)| (start, end))
                .expect("each mutant has a range")
        };
        let of = |original: &str| {
            let choice = chosen
                .iter()
                .find(|choice| choice.mutant.original == original);
            choice.expect("the mutant is there").number
        };
        let (plus, less, and) = (range(of("+")), range(of("<")), range(of("&&")));
        assert!(less.0 <= plus.0, "`+` is inside `<`");
        assert!(plus.1 <= less.1, "`+` is inside `<`");
        assert!(and.0 <= less.0, "`<` is inside `&&`");
        assert!(less.1 <= and.1, "`<` is inside `&&`");
        assert_eq!(expanded.blame(plus.0 + 1), Some(of("+")));
        assert!(syn::parse_file(&expanded.text).is_ok(), "{}", expanded.text);
    }

    /// Compiles `source` as a program in `dir`, and gives a way to run it as each mutant.
    fn compiled(dir: &crate::testing::TempDir, source: &str) -> impl Fn(u32) -> Option<i32> {
        dir.write("main.rs", source);
        let built = std::process::Command::new("rustc")
            .args(["--edition", "2024", "-o", "program", "main.rs"])
            .current_dir(dir.path())
            .output()
            .expect("rustc runs");
        let errors = String::from_utf8_lossy(&built.stderr);
        assert!(built.status.success(), "{errors}\n{source}");
        let folder = dir.path().to_path_buf();
        move |number: u32| {
            let mut command = std::process::Command::new(folder.join("program"));
            command.env(VARIABLE, number.to_string());
            command.env(REACH, folder.join("reach"));
            command.status().expect("it runs").code()
        }
    }

    /// The expanded file compiles and runs as the original with no mutant chosen, and as each
    /// mutant with its number.
    #[test]
    fn the_switch_chooses_each_mutant() {
        let text = "\
pub fn f(a: u64, s: &str) -> bool {
    let n: u8 = 2 + 2;
    let named = String::from(\"a\").as_str() == s;
    n > 0 && named || a < 10
}
pub fn check(a: u64) { if a == 7 { panic!() } }
fn main() {
    check(3);
    std::process::exit(i32::from(f(3, \"a\")));
}
";
        let found = mutants::mutants("src/lib.rs", text);
        let chosen = chosen(text, &found);
        let mut source = expand(text, &chosen).text;
        source.push_str(&module(u32::try_from(chosen.len()).expect("few mutants")));
        let dir = crate::testing::TempDir::new("combine");
        let run = compiled(&dir, &source);
        assert_eq!(run(0), Some(1), "unchanged, `f` is true");
        let reach = crate::read::log(&dir.path().join("reach"));
        assert!(
            !reached(&reach).is_empty(),
            "the unchanged run notes what it reached"
        );
        let replaced = |replacement: &str| {
            let choice = chosen
                .iter()
                .find(|choice| choice.mutant.replacement == replacement);
            choice.expect("the body's mutant is there").number
        };
        let numbered = |original: &str, replacement: &str| {
            let choice = chosen.iter().find(|choice| {
                choice.mutant.original == original && choice.mutant.replacement == replacement
            });
            choice.expect("the mutant is there").number
        };
        assert_eq!(run(numbered("==", "!=")), Some(1), "`a < 10` holds anyway");
        assert_eq!(
            run(numbered("<", "<=")),
            Some(1),
            "3 is below 10 either way"
        );
        assert_eq!(run(numbered("||", "&&")), Some(1), "both sides are true");
        assert_eq!(run(replaced("{ false }")), Some(0), "`f` returns false");
        let empty = chosen
            .iter()
            .find(|choice| choice.mutant.replacement == "{}");
        assert!(empty.is_some(), "`check`'s body can be emptied");
    }

    /// A comparison compiles behind its switch wherever it did before: where one side takes the
    /// other's type, moves a value, begins with a block or ends in a comment. What it does
    /// besides comparing happens once, whether its mutant is chosen or not.
    #[test]
    fn a_comparison_keeps_its_types_and_runs_once() {
        let text = "\
fn next(count: &mut i32) -> i32 { *count += 2; *count }
fn main() {
    let mut count = 0;
    let bytes: &[u8] = b\"II*\";
    let name = String::from(\"ab\");
    let bits = [
        bytes.get(..2) == Some(b\"II\"),
        next(&mut count) != 2,
        name.into_bytes().len() > 2,
        match count { 2 => 3, _ => 4 } <= 3,
        count // twice: { \"
            >= 2,
        (count < 2) == bytes.is_empty(),
    ];
    let bits = bits.iter().fold(count, |sum, &bit| sum * 2 + i32::from(bit));
    std::process::exit(bits);
}
";
        let found = mutants::mutants("src/main.rs", text);
        let chosen = chosen(text, &found);
        let mut source = expand(text, &chosen).text;
        source.push_str(&module(u32::try_from(chosen.len()).expect("few mutants")));
        let dir = crate::testing::TempDir::new("combine-types");
        let run = compiled(&dir, &source);
        // `count` is 2 once `next` has run once; then a bit for each comparison.
        let unchanged = 0b10_100_111;
        assert_eq!(run(0), Some(unchanged));
        let changed = |original: &str| {
            let choice = chosen.iter().find(|one| one.mutant.original == original);
            run(choice.expect("each comparison has a site").number)
        };
        assert_eq!(changed("=="), Some(unchanged ^ 0b100_000));
        assert_eq!(changed("!="), Some(unchanged ^ 0b010_000));
        assert_eq!(changed(">"), Some(unchanged ^ 0b001_000));
        assert_eq!(changed("<="), Some(unchanged ^ 0b000_100));
        assert_eq!(changed(">="), Some(unchanged ^ 0b000_010));
        assert_eq!(
            changed("<"),
            Some(unchanged ^ 0b000_001),
            "inside a comparison"
        );
        let last = chosen.iter().rfind(|one| one.mutant.original == "==");
        let last = last.expect("the outer one has a site").number;
        assert_eq!(run(last), Some(unchanged ^ 0b000_001));
    }

    /// A match arm's guard holds a switch, though what the arm matches can't.
    #[test]
    fn a_guard_sits_behind_a_switch() {
        let text = "\
fn f(name: Option<&str>, n: u8) -> i32 {
    match name {
        Some(it) if it == \"a\" && n < 5 => 3,
        Some(_) => 4,
        None if n == 1 => 5,
        None => 6,
    }
}
fn main() { std::process::exit(f(Some(\"a\"), 5) * 10 + f(None, 1)); }
";
        let found = mutants::mutants("src/main.rs", text);
        let chosen = chosen(text, &found);
        let mut source = expand(text, &chosen).text;
        source.push_str(&module(u32::try_from(chosen.len()).expect("few mutants")));
        let dir = crate::testing::TempDir::new("combine-guard");
        let run = compiled(&dir, &source);
        let code = |original: &str| {
            let choice = chosen.iter().find(|one| one.mutant.original == original);
            run(choice.expect("each operator has a site").number)
        };
        assert_eq!(run(0), Some(45), "5 isn't below 5");
        assert_eq!(code("<"), Some(35), "but it is at most 5");
        assert_eq!(code("&&"), Some(35), "either is enough");
        assert_eq!(code("=="), Some(45), "neither holds");
    }

    /// The unchanged run says how often it reached a switch, and the chosen mutant's ends the
    /// process once it is reached too often.
    #[test]
    fn a_switch_reached_too_often_ends_the_process() {
        let text = "\
fn main() {
    let mut at: i64 = 1;
    while at < 100 { at = at + 2; }
}
";
        let found = mutants::mutants("src/main.rs", text);
        let chosen = chosen(text, &found);
        let number = |original: &str| {
            let choice = chosen.iter().find(|one| one.mutant.original == original);
            choice.expect("it has a mutant").number
        };
        let mut source = expand(text, &chosen).text;
        source.push_str(&module(u32::try_from(chosen.len()).expect("few mutants")));
        let dir = crate::testing::TempDir::new("combine-turns");
        dir.write("a.rs", &source);
        let program = dir.path().join("a");
        let mut compiler = std::process::Command::new("rustc");
        compiler.args(["--edition", "2024", "-Adead_code", "-o"]);
        let built = compiler.arg(&program).arg(dir.path().join("a.rs")).status();
        assert!(built.is_ok_and(|status| status.success()));
        let run = |variables: &[(&str, &str)]| {
            let mut command = std::process::Command::new(&program);
            let output = command.envs(variables.iter().copied()).output();
            let output = output.expect("it was just built");
            let errors = String::from_utf8_lossy(&output.stderr).into_owned();
            (output.status.success(), errors.contains(ENDLESS))
        };
        let reach = dir.path().join("reach");
        assert_eq!(run(&[(REACH, &reach.to_string_lossy())]), (true, false));
        let counts = reached(&crate::read::log(&reach));
        assert_eq!(
            counts.get(&number("+")),
            Some(&32),
            "50 turns, as they double"
        );
        let backwards = number("+").to_string();
        let once_more = number("<").to_string();
        let with = |mutant| run(&[(VARIABLE, mutant), (TURNS, "1000")]);
        assert_eq!(with(&backwards), (false, true), "it never gets to 100");
        assert_eq!(with(&once_more), (true, false), "it ends as before");
    }
}
