use std::collections::BTreeMap;

use crate::model::Host;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiffCache {
    pub host: Host,
    pub repo: String,
    pub pr: u32,
    pub head_sha: String,
    pub files: Vec<ChangedFile>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChangedFile {
    pub path: String,
    /// 1-based line numbers on the new (PR head) side.
    pub lines: Vec<u32>,
}

/// Collect added lines from a unified diff, keyed by the new-side path.
///
/// File headers are recognised only outside a hunk: inside a hunk a line
/// starting with `+++ ` is an added line whose content starts with `++ `
/// (and `--- ` is a removed line), so the hunk line counts decide when the
/// hunk ends. Quoted paths (`+++ "b/name with spaces.txt"`) are unquoted
/// before the `b/` prefix is stripped.
pub fn parse_unified_diff(diff: &str) -> BTreeMap<String, Vec<u32>> {
    let mut files: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    let mut path: Option<String> = None;
    let mut old_left = 0u32;
    let mut new_left = 0u32;
    let mut new_line: Option<u32> = None;
    for raw in diff.lines() {
        let line = raw.trim_end_matches('\r');
        if line.starts_with("diff --git ") {
            // Unambiguous file boundary: hunk content never starts this way.
            path = None;
            old_left = 0;
            new_left = 0;
            new_line = None;
            continue;
        }
        if let Some(hunk) = line.strip_prefix("@@") {
            let (old, new, start) = parse_hunk_header(hunk);
            old_left = old;
            new_left = new;
            new_line = start;
            continue;
        }
        if old_left > 0 || new_left > 0 {
            match line.as_bytes().first() {
                Some(b'+') => {
                    if let (Some(p), Some(n)) = (&path, new_line) {
                        files.entry(p.clone()).or_default().push(n);
                    }
                    new_line = new_line.map(|n| n + 1);
                    new_left = new_left.saturating_sub(1);
                }
                Some(b'-') => old_left = old_left.saturating_sub(1),
                Some(b'\\') => {} // "\ No newline at end of file"
                _ => {
                    // Context line (` ` prefix), or an empty line whose
                    // trailing space was stripped by a tool.
                    new_line = new_line.map(|n| n + 1);
                    old_left = old_left.saturating_sub(1);
                    new_left = new_left.saturating_sub(1);
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            path = diff_path(rest);
            new_line = None;
        }
    }
    for lines in files.values_mut() {
        lines.sort_unstable();
        lines.dedup();
    }
    files
}

/// Parse `@@ -old_start[,old_count] +new_start[,new_count] @@ ...` into the
/// remaining old/new line counts and the first new-side line number.
fn parse_hunk_header(hunk: &str) -> (u32, u32, Option<u32>) {
    let mut old = 0u32;
    let mut new = 0u32;
    let mut start = None;
    for part in hunk.split_whitespace() {
        if part.starts_with("@@") {
            break;
        }
        if let Some(range) = part.strip_prefix('-') {
            old = range_count(range);
        } else if let Some(range) = part.strip_prefix('+') {
            let mut it = range.split(',');
            start = it.next().and_then(|v| v.parse::<u32>().ok());
            new = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(if start.is_some() { 1 } else { 0 });
        }
    }
    (old, new, start)
}

fn range_count(range: &str) -> u32 {
    let mut it = range.split(',');
    let start = it.next().and_then(|v| v.parse::<u32>().ok());
    it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(if start.is_some() { 1 } else { 0 })
}

fn diff_path(rest: &str) -> Option<String> {
    let name = rest.split('\t').next().unwrap_or(rest).trim();
    if name == "/dev/null" {
        return None;
    }
    // Git quotes paths with spaces/special characters: `+++ "b/foo bar.txt"`.
    // Unquote first so the `b/` prefix is still stripped.
    let name = name.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(name);
    let name = name.strip_prefix("b/").unwrap_or(name);
    (!name.is_empty()).then(|| name.to_owned())
}

/// GitCode's PR files endpoint returns per-file `patch` objects with `diff`
/// and `new_path` fields.
pub fn parse_gitcode_files(json: &str) -> BTreeMap<String, Vec<u32>> {
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
        return BTreeMap::new();
    };
    let mut files = BTreeMap::new();
    for item in items {
        let Some(patch) = item.get("patch") else { continue };
        let Some(diff) = patch.get("diff").and_then(|d| d.as_str()) else { continue };
        if patch.get("deleted_file").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let path = patch
            .get("new_path")
            .or_else(|| item.get("filename"))
            .and_then(|p| p.as_str())
            .unwrap_or_default();
        if path.is_empty() {
            continue;
        }
        let parsed = parse_unified_diff(&format!("+++ b/{path}\n{diff}"));
        let lines: Vec<u32> = parsed.into_values().flatten().collect();
        files.entry(path.to_owned()).or_insert_with(Vec::new).extend(lines);
    }
    files
}

