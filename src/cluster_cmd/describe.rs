//! What a job was given and what it delivered, for `status` and the dashboard.
use std::collections::BTreeMap;

use crate::{
    cluster_cmd::{count, resource_summary},
    mailbox::{Mailbox, TaskResult, TaskSpec, inputs},
    output::{format_duration, plain},
};

/// The options of a job by name, leaving out what was not set.
pub(super) fn settings(spec: &TaskSpec, script: &str, inputs: &[(String, Option<u64>)]) -> Vec<(&'static str, String)> {
    let mut rows = vec![("Name", plain(&spec.name)), ("Command", command(&spec.script, script))];
    rows.push(("Reserved", resource_summary(&spec.resources)));
    rows.push(("Time limit", format_duration(spec.time_limit_sec)));
    let mut add = |name, values: Vec<String>| {
        if !values.is_empty() {
            rows.push((name, plain(values.join(", "))));
        }
    };
    add("Only on", spec.target_node.iter().cloned().collect());
    add("Needs tags", spec.resources.require_tags.clone());
    let files = inputs.iter().filter_map(|(_, bytes)| *bytes);
    let mut given: Vec<_> = inputs
        .iter()
        .filter(|(name, _)| !name.contains('/'))
        .map(|(name, bytes)| if bytes.is_some() { name.clone() } else { format!("{name}/") })
        .collect();
    if let Some(last) = given.last_mut() {
        *last = format!("{last} ({})", total(files.clone().count(), files.sum()));
    }
    add("Inputs", given);
    add("Shared data", spec.shared_data.clone());
    add("Must deliver", spec.outputs.required_files.clone());
    add("Environment", spec.env.iter().map(|(name, value)| variable(name, value)).collect());
    let submitted = spec.submitted_utc.replace('T', " ").replace('Z', " UTC");
    rows.push(("Submitted", submitted));
    rows
}

/// Read what never changes after a job was submitted.
pub(super) fn submitted(mailbox: &Mailbox, id: &str) -> (String, Vec<(String, Option<u64>)>) {
    let Ok(bundle) = mailbox.bundle_dir(id) else { return Default::default() };
    let script = std::fs::read(bundle.join("run.sh")).unwrap_or_default();
    (String::from_utf8_lossy(&script).into_owned(), inputs::listing(&bundle).unwrap_or_default())
}

fn command(name: &str, script: &str) -> String {
    let inline = script.strip_prefix(super::INLINE).filter(|_| name.is_empty());
    let body = inline.unwrap_or(script).trim();
    let lines = count(body.lines().count() as u64, "line");
    match body.lines().next() {
        Some(first) if inline.is_some() && body == first => plain(first),
        Some(first) if inline.is_some() => format!("{} … ({lines})", plain(first)),
        _ => format!("{} ({lines})", plain(if name.is_empty() { "run.sh" } else { name })),
    }
}

/// People do pass credentials this way, although they should not.
fn variable(name: &str, value: &str) -> String {
    let upper = name.to_uppercase();
    let secret = ["KEY", "TOKEN", "SECRET", "PASS", "CREDENTIAL"].iter().any(|word| upper.contains(word));
    format!("{name}={}", if secret { "(hidden)" } else { value })
}

pub(super) fn total(files: usize, bytes: u64) -> String {
    format!("{}, {}", count(files as u64, "file"), format_bytes(bytes))
}

pub(super) fn format_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 999.5 {
            let digits = usize::from(unit != "B" && value < 9.95);
            return format!("{value:.digits$} {unit}");
        }
        value /= 1000.0;
    }
    format!("{value:.1} TB")
}

enum Entry {
    File(u64),
    Folder(BTreeMap<String, Self>),
}

impl Entry {
    fn bytes(&self) -> u64 {
        match self {
            Self::File(bytes) => *bytes,
            Self::Folder(entries) => entries.values().map(Self::bytes).sum(),
        }
    }
}

fn add(folder: &mut BTreeMap<String, Entry>, path: &str, bytes: u64) {
    let Some((name, rest)) = path.split_once('/') else {
        folder.insert(path.into(), Entry::File(bytes));
        return;
    };
    let entry = folder.entry(name.into()).or_insert_with(|| Entry::Folder(BTreeMap::new()));
    // Files and folders cannot share a name.
    if let Entry::Folder(entries) = entry {
        add(entries, rest, bytes);
    }
}

/// Number and size of all delivered files, and a tree of them.
pub(super) fn outputs(result: &TaskResult) -> (String, Vec<String>) {
    let mut root = BTreeMap::new();
    let sizes = result.output_sizes.iter().copied().chain(std::iter::repeat(0));
    for (path, bytes) in result.output_files.iter().zip(sizes) {
        add(&mut root, path, bytes);
    }
    let mut lines = Vec::new();
    draw(&root, None, &mut lines);
    (total(result.output_files.len(), result.output_sizes.iter().sum()), lines)
}

fn draw(entries: &BTreeMap<String, Entry>, indent: Option<&str>, lines: &mut Vec<String>) {
    for (i, (name, entry)) in entries.iter().enumerate() {
        let last = i + 1 == entries.len();
        let (branch, below) = match indent {
            None => (String::new(), String::new()),
            Some(indent) if last => (format!("{indent}└─ "), format!("{indent}   ")),
            Some(indent) => (format!("{indent}├─ "), format!("{indent}│  ")),
        };
        let slash = if matches!(entry, Entry::Folder(_)) { "/" } else { "" };
        lines.push(format!("{:>7}  {branch}{}{slash}", format_bytes(entry.bytes()), plain(name)));
        if let Entry::Folder(entries) = entry {
            draw(entries, Some(&below), lines);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mailbox::TerminalStatus;

    #[test]
    fn outputs_are_a_tree_with_sizes() {
        let mut result = TaskResult::new("a".into(), "a".into(), "oak".into(), TerminalStatus::Succeeded);
        let files = [("a/b/deep", 5), ("a/x", 1_200), ("a/y", 2_000_000), ("z", 999_960)];
        (result.output_files, result.output_sizes) = files.iter().map(|(f, n)| ((*f).to_owned(), *n)).unzip();
        let (total, tree) = outputs(&result);
        assert_eq!(total, "4 files, 3.0 MB");
        let expected = "
 2.0 MB  a/
    5 B  ├─ b/
    5 B  │  └─ deep
 1.2 KB  ├─ x
 2.0 MB  └─ y
 1.0 MB  z";
        assert_eq!(format!("\n{}", tree.join("\n")), expected);
        assert_eq!([0, 999, 12_345, 123_456_789].map(format_bytes), ["0 B", "999 B", "12 KB", "123 MB"]);
    }

    #[test]
    fn settings_show_what_was_asked_for_but_no_credentials() {
        let mut spec = TaskSpec { target_node: Some("oak".into()), ..TaskSpec::default() };
        spec.env = [("SEED", "3"), ("WANDB_API_KEY", "abc")].map(|(k, v)| (k.into(), v.into())).into();
        let inputs = [("cfg".into(), None), ("cfg/a".into(), Some(10)), ("d.csv".into(), Some(2_000))];
        let rows: BTreeMap<_, _> = settings(&spec, "#!/usr/bin/env python3\nx\n", &inputs).into_iter().collect();
        assert_eq!(rows["Inputs"], "cfg/, d.csv (2 files, 2.0 KB)");
        assert_eq!(rows["Environment"], "SEED=3, WANDB_API_KEY=(hidden)");
        assert_eq!((rows["Only on"].as_str(), rows.get("Needs tags")), ("oak", None));
        assert_eq!(rows["Command"], "run.sh (2 lines)");
        assert_eq!(command("train.py", "#!/usr/bin/env python3\nx\n"), "train.py (2 lines)");
        let inline = |body: &str| command("", &format!("{}{body}\n", super::super::INLINE));
        assert_eq!(inline("make test"), "make test");
        assert_eq!(inline("cd src\nmake"), "cd src … (2 lines)");
    }
}
