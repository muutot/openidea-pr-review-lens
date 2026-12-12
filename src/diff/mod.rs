use std::collections::{BTreeMap, HashSet};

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
pub fn parse_unified_diff(diff: &str) -> BTreeMap<String, Vec<u32>> {
    let mut files: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    let mut seen: HashSet<(String, u32)> = HashSet::new();
    let mut path: Option<String> = None;
    let mut new_line: Option<u32> = None;
    for raw in diff.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("+++ ") {
            let name = rest.split('\t').next().unwrap_or(rest).trim();
            let name = name.strip_prefix("b/").unwrap_or(name);
            path = (name != "/dev/null").then(|| name.trim_matches('"').to_owned());
            new_line = None;
            continue;
        }
        if line.starts_with("@@") {
            if let Some(hunk) = line.split("@@").nth(1) {
                let parts: Vec<&str> = hunk.trim().split_whitespace().collect();
                new_line = parts
                    .get(1)
                    .and_then(|s| s.strip_prefix('+'))
                    .and_then(|s| s.split(',').next())
                    .and_then(|s| s.parse::<u32>().ok());
            }
            continue;
        }
        if !line.starts_with([' ', '+', '-']) || new_line.is_none() {
            continue;
        }
        let Some(n) = new_line.as_mut() else { continue };
        match line.as_bytes().first() {
            Some(b'+') => {
                if let Some(p) = &path {
                    if seen.insert((p.clone(), *n)) {
                        files.entry(p.clone()).or_default().push(*n);
                    }
                }
                *n += 1;
            }
            Some(b'-') => {}
            _ => *n += 1,
        }
    }
    files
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

