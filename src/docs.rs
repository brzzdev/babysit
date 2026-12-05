//! Checks that the Markdown docs agree with the code and reach what they link to.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub const README: &str = include_str!("../README.md");
pub const SKILL: &str = include_str!("../skills/babysit/SKILL.md");
pub const USAGE: &str = include_str!("../docs/usage.md");

const DOC_DIRS: [&str; 2] = ["docs", "skills"];
const FENCE: &str = "```";
const REPO_BLOB: &str = "https://github.com/brzzdev/babysit/blob/main/";

/// The block after `<!-- checked: <name> -->` in the usage reference: a fenced block through its
/// closing fence, or else everything up to a blank line.
pub fn checked_in_usage(name: &str) -> &'static str {
    let marker = format!("<!-- checked: {name} -->\n");
    let (_, block) = USAGE.split_once(&marker).expect(name);
    if let Some(fenced) = block.strip_prefix(FENCE) {
        let closing = fenced.find(&format!("\n{FENCE}")).expect(name);
        return &block[..FENCE.len() + closing + 1 + FENCE.len()];
    }
    block.split("\n\n").next().unwrap()
}

/// `written` as the usage reference shows an envelope.
pub fn json_block(written: &[u8]) -> String {
    format!("```json\n{}```", String::from_utf8_lossy(written))
}

/// The rows of the one table in `doc` whose header starts with `header`, each as trimmed cells.
pub fn table<'a>(doc: &'a str, header: &[&str]) -> Vec<Vec<&'a str>> {
    let mut matching = Vec::new();
    let mut lines = doc.lines();
    while let Some(line) = lines.next() {
        if !cells(line).starts_with(header) {
            continue;
        }
        let rows = lines
            .by_ref()
            .skip(1)
            .take_while(|line| line.starts_with('|'))
            .map(cells)
            .collect();
        matching.push(rows);
    }
    assert_eq!(matching.len(), 1, "one table headed {header:?}");
    matching.pop().unwrap()
}

/// The first cell of each row of `table`, without its backticks, sorted.
pub fn keys<'a>(table: &[Vec<&'a str>]) -> BTreeSet<&'a str> {
    table.iter().map(|row| row[0].trim_matches('`')).collect()
}

/// The names in a table of known words.
pub fn names<T>(known: &[(&'static str, T)]) -> BTreeSet<&'static str> {
    known.iter().map(|(name, _)| *name).collect()
}

/// The backticked words in `cell`, sorted.
pub fn quoted(cell: &str) -> BTreeSet<&str> {
    cell.split('`').skip(1).step_by(2).collect()
}

fn cells(line: &str) -> Vec<&str> {
    let Some(inner) = line.trim().strip_prefix('|') else {
        return Vec::new();
    };
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    inner.split('|').map(str::trim).collect()
}

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// The Markdown files at the repo root and anywhere under its doc directories, symlinks unfollowed.
fn markdown_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending: Vec<_> = DOC_DIRS.iter().map(|dir| repo_root().join(dir)).collect();
    let mut scan = |dir: &Path, pending: &mut Vec<PathBuf>, descend: bool| {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                if descend {
                    pending.push(path);
                }
            } else if path.extension().is_some_and(|extension| extension == "md") {
                files.push(path);
            }
        }
    };
    scan(repo_root(), &mut pending, false);
    while let Some(dir) = pending.pop() {
        scan(&dir, &mut pending, true);
    }
    files
}

/// The lines of `text` outside fenced code blocks.
fn prose(text: &str) -> impl Iterator<Item = &str> {
    let mut fenced = false;
    text.lines().filter(move |line| {
        if line.trim_start().starts_with(FENCE) {
            fenced = !fenced;
            return false;
        }
        !fenced
    })
}

/// The anchor GitHub gives each heading of `text`, numbering a repeated one `-1`, `-2`, and on.
fn anchors(text: &str) -> BTreeSet<String> {
    let mut anchors = BTreeSet::new();
    for heading in prose(text).filter_map(|line| line.strip_prefix('#')) {
        let slug: String = heading
            .trim_start_matches('#')
            .trim()
            .to_lowercase()
            .chars()
            .filter(|char| char.is_alphanumeric() || *char == ' ' || *char == '-' || *char == '_')
            .map(|char| if char == ' ' { '-' } else { char })
            .collect();
        let mut anchor = slug.clone();
        for repeat in 1.. {
            if !anchors.contains(&anchor) {
                break;
            }
            anchor = format!("{slug}-{repeat}");
        }
        anchors.insert(anchor);
    }
    anchors
}

/// The destination of each inline link outside fenced code, title dropped.
fn link_destinations(text: &str) -> Vec<&str> {
    prose(text)
        .flat_map(|line| line.split("](").skip(1))
        .filter_map(|rest| rest.find(')').map(|end| &rest[..end]))
        .map(|raw| raw.split_whitespace().next().unwrap_or(raw))
        .collect()
}

/// Why `destination`, linked from `file`, reaches nothing, when it is a repo path or anchor.
fn broken(file: &Path, destination: &str) -> Option<String> {
    let local = match destination.strip_prefix(REPO_BLOB) {
        Some(from_root) => repo_root().join(from_root),
        None if destination.contains(':') => return None,
        None => file.parent().unwrap().join(destination),
    };
    let local = local.to_str().unwrap();
    let (path, anchor) = local.split_once('#').unwrap_or((local, ""));
    let path = if destination.starts_with('#') {
        file
    } else {
        Path::new(path)
    };
    if !path.exists() {
        return Some(format!("{destination}: no such file"));
    }
    if anchor.is_empty() {
        return None;
    }
    let text = fs::read_to_string(path).unwrap();
    (!anchors(&text).contains(anchor)).then(|| format!("{destination}: no such heading"))
}

#[test]
fn every_link_to_this_repo_reaches_a_file_and_heading() {
    let mut found = Vec::new();
    for file in markdown_files() {
        let text = fs::read_to_string(&file).unwrap();
        for destination in link_destinations(&text) {
            if let Some(why) = broken(&file, destination) {
                found.push(format!("{}: {why}", file.display()));
            }
        }
    }
    assert!(found.is_empty(), "broken links:\n{}", found.join("\n"));
}

#[test]
fn every_checked_block_in_the_usage_reference_is_one_a_test_checks() {
    let marked: Vec<_> = USAGE
        .split("<!-- checked: ")
        .skip(1)
        .map(|rest| rest.split_once(" -->").unwrap().0)
        .collect();

    assert_eq!(
        marked,
        [
            "help",
            "woke-thread",
            "woke-red",
            "timed-out",
            "met",
            "met-job",
            "error",
            "worked-loop",
        ],
    );
}

#[test]
fn the_skill_names_the_version_it_was_checked_against() {
    let version = env!("CARGO_PKG_VERSION");

    assert!(
        SKILL.contains(&format!("Checked against babysit {version}.")),
        "check skills/babysit/SKILL.md against babysit {version}, then name it as checked",
    );
}

#[test]
fn the_readme_names_the_minimum_rust_version() {
    let rust_version = env!("CARGO_PKG_RUST_VERSION");

    assert!(README.contains(&format!("With Rust {rust_version} or newer")));
}
