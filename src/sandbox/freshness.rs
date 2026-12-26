//! Advisory image labels. Missing labels (older builds) are not evidence of a change.
use std::{collections::BTreeMap, fs, path::Path};

use anyhow::Result;

use crate::{
    assets,
    config::{BASE_IMAGE, PROXY_IMAGE},
    output::notice,
    runner::Podman,
    trust,
};

const BASE: &str = "podly.base-assets";
const PROXY: &str = "podly.proxy-assets";
const PARENT: &str = "podly.base-id";
const CONTEXT: &str = "podly.context";

pub(super) fn inputs(runner: &dyn Podman, tag: &str, dir: &Path) -> Result<Vec<(&'static str, String)>> {
    match tag {
        BASE_IMAGE => return Ok(vec![(BASE, assets::image_checksum(false))]),
        PROXY_IMAGE => return Ok(vec![(PROXY, assets::image_checksum(true))]),
        _ => {}
    }
    let mut labels = Vec::new();
    let bytes = fs::read(dir.join("Containerfile"))?;
    let text = String::from_utf8_lossy(&bytes);
    if (text.contains("$BASE") || text.contains("${BASE}") || text.contains(BASE_IMAGE))
        && let Some(id) = runner.inspect("image", "{{.Id}}", BASE_IMAGE)
    {
        labels.push((PARENT, id));
    }
    // Build instructions can use globs, variables and ignore files. Compare the
    // approved context as a whole, without trying to expand Containerfile syntax.
    if text.lines().any(|line| {
        let op = line.split_whitespace().next().unwrap_or_default();
        op.eq_ignore_ascii_case("COPY") || op.eq_ignore_ascii_case("ADD") || line.contains("--mount=")
    }) {
        labels.push((CONTEXT, trust::context_digest(dir)?));
    }
    Ok(labels)
}

fn changed(labels: &BTreeMap<String, String>, key: &str, current: &str) -> bool {
    labels.get(key).is_some_and(|old| old != current)
}

pub(super) fn warn(runner: &dyn Podman, tag: &str, recipe: Option<&Path>) {
    let Some(raw) = runner.inspect("image", "{{json .Labels}}", tag) else { return };
    let Ok(labels) = serde_json::from_str::<BTreeMap<String, String>>(&raw) else { return };
    // A project based on podly-base inherits its bundled asset label.
    let reason = if changed(&labels, BASE, &assets::image_checksum(false)) {
        "bundled base files changed"
    } else if changed(&labels, PROXY, &assets::image_checksum(true)) {
        "bundled proxy files changed"
    } else if labels.contains_key(PARENT)
        && let Some(id) = runner.inspect("image", "{{.Id}}", BASE_IMAGE)
        && changed(&labels, PARENT, &id)
    {
        "the local base image changed"
    } else if labels.contains_key(CONTEXT)
        && let Some(dir) = recipe
        && let Ok(digest) = trust::context_digest(dir)
        && changed(&labels, CONTEXT, &digest)
    {
        "files in the .podly/ build context changed"
    } else {
        return;
    };
    notice(format_args!("{tag}: {reason}. Run `podly build` to refresh the image"));
}
