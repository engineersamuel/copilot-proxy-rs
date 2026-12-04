use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// Instruction files kept by the 2026-12-04 ablation, with measured byte budgets.
/// Larger instruction sets did not improve task scores, so growth must be deliberate.
const BUDGET: &[(&str, u64)] = &[("AGENTS.md", 2_120)];

// Existing entry points removed in the follow-up pruning layer.
const LEGACY_ENTRY_PREFIXES: &[&str] = &[
    ".agents/skills/",
    ".claude/agents/",
    ".claude/commands/",
    ".claude/skills/",
    ".github/instructions/",
];

const ENTRY_FILE_NAMES: &[&str] = &[
    "agents.md",
    "claude.md",
    "claude.local.md",
    "gemini.md",
    ".cursorrules",
    "copilot-instructions.md",
];

const ENTRY_DIRECTORIES: &[&str] = &[
    ".agents/",
    ".cursor/rules/",
    ".github/agents/",
    ".github/instructions/",
    ".github/prompts/",
    ".github/skills/",
    ".claude/agents/",
    ".claude/commands/",
    ".claude/rules/",
    ".claude/skills/",
];

fn is_entry_point(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    let name = path.rsplit('/').next().unwrap_or(&path);
    ENTRY_FILE_NAMES.contains(&name)
        || ENTRY_DIRECTORIES
            .iter()
            .any(|dir| path.starts_with(dir) || path.contains(&format!("/{dir}")))
}

fn audit(paths: &BTreeSet<String>, size_of: impl Fn(&str) -> Option<u64>) -> Vec<String> {
    let mut violations: Vec<String> = paths
        .iter()
        .filter(|path| {
            is_entry_point(path)
                && !BUDGET.iter().any(|(kept, _)| kept == path)
                && !LEGACY_ENTRY_PREFIXES
                    .iter()
                    .any(|prefix| path.starts_with(prefix))
        })
        .map(|path| format!("unapproved agent instruction entry point: {path}"))
        .collect();
    for (path, max) in BUDGET {
        match size_of(path) {
            None => violations.push(format!("retained instruction file is missing: {path}")),
            Some(bytes) if bytes > *max => {
                violations.push(format!("{path} is {bytes} bytes; budget is {max}"))
            }
            Some(_) => {}
        }
    }
    violations
}

/// Tracked and untracked, non-ignored paths that still exist in the working tree.
fn visible_paths(root: &Path) -> BTreeSet<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .split('\0')
        .filter(|path| !path.is_empty() && root.join(path).symlink_metadata().is_ok())
        .map(str::to_string)
        .collect()
}

fn paths(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| item.to_string()).collect()
}

#[test]
fn repository_agent_context_matches_measured_budget() {
    let root = Path::new(ROOT);
    let violations = audit(&visible_paths(root), |path| {
        fs::metadata(root.join(path)).ok().map(|meta| meta.len())
    });
    assert!(violations.is_empty(), "{violations:#?}");
}

#[test]
fn audit_rejects_new_entry_points_but_not_human_docs() {
    let candidates = paths(&[
        "AGENTS.md",
        "src/http/AGENTS.md",
        "CLAUDE.md",
        ".cursor/rules/rust.mdc",
        ".github/copilot-instructions.md",
        ".github/instructions/rust.instructions.md",
        ".claude/commands/check.md",
        ".agents/skills/rust/SKILL.md",
        "README.md",
        "docs/performance.md",
        ".github/workflows/ci.yml",
        ".claude/settings.json",
    ]);
    let violations = audit(&candidates, |_| Some(1));
    assert_eq!(
        violations,
        [
            ".cursor/rules/rust.mdc",
            ".github/copilot-instructions.md",
            "CLAUDE.md",
            "src/http/AGENTS.md",
        ]
        .map(|path| format!("unapproved agent instruction entry point: {path}"))
    );
}

#[test]
fn audit_reports_missing_or_oversized_retained_files() {
    let candidates = paths(&["AGENTS.md"]);
    assert_eq!(
        audit(&candidates, |_| None),
        ["retained instruction file is missing: AGENTS.md"]
    );
    assert_eq!(
        audit(&candidates, |_| Some(2_121)),
        ["AGENTS.md is 2121 bytes; budget is 2120"]
    );
}

#[test]
fn visible_paths_include_untracked_files_and_skip_ignored_or_deleted_ones() {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "--quiet"]);
    fs::write(root.join(".gitignore"), "ignored.md\n").unwrap();
    for file in ["CLAUDE.md", "ignored.md", ".cursorrules"] {
        fs::write(root.join(file), "x").unwrap();
    }
    git(&["add", ".gitignore", "CLAUDE.md"]);
    fs::remove_file(root.join("CLAUDE.md")).unwrap();

    assert_eq!(visible_paths(root), paths(&[".cursorrules", ".gitignore"]));
}
