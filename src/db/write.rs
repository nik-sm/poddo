use std::{
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use podly_db::{Attempt, Change, Database, Outcome, Version, check_external_path};
use serde::Deserialize;

use super::{Bytes, Report, Store, emit, parse_id, token, unhex};

#[derive(Debug, Args)]
pub(super) struct Proposal {
    #[command(flatten)]
    store: Store,
    /// Override the generated recovery name with a fresh name
    #[arg(long, value_name = "NAME")]
    attempt: Option<String>,
    /// Require the exact ID:REVISION token from a read
    #[arg(long, value_name = "VERSION")]
    if_version: Option<String>,
    /// Save without submitting. Submit later with resolve --retry
    #[arg(long)]
    prepare_only: bool,
}

pub(super) fn stdin(limit: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    io::stdin().lock().take(limit + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= limit, "stdin exceeds {limit} bytes");
    Ok(data)
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Operation {
    Put(Bytes, Bytes),
    Delete(Bytes),
}

impl Bytes {
    fn decode(self) -> Result<Vec<u8>> {
        match self {
            Self::Text(s) => Ok(s.into_bytes()),
            Self::Hex { hex } => unhex(&hex),
        }
    }
}

pub(super) fn batch() -> Result<Vec<Change>> {
    // Allow hex expansion and framing. Podly DB enforces the encoded record limit.
    let input = stdin(64 * 1024 * 1024)?;
    let ops: Vec<Operation> = serde_json::from_slice(&input).map_err(|e| {
        // Serde's error message may contain keys or values.
        anyhow::anyhow!(
            "invalid transaction at line {}, column {}. See podly db transaction --help",
            e.line(),
            e.column()
        )
    })?;
    ops.into_iter()
        .map(|op| {
            Ok(match op {
                Operation::Put(k, v) => Change::Put(k.decode()?, v.decode()?),
                Operation::Delete(k) => Change::Delete(k.decode()?),
            })
        })
        .collect()
}

fn recovery(root: &Path, name: &str) -> Result<PathBuf> {
    // Names never contain path components and cannot select a database
    // record even if a mount alias or a stale lookup defeats a check below.
    ensure!(
        !name.is_empty()
            && !name.starts_with('-')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "expected an attempt name containing only ASCII letters, digits, - and _ with no leading dash"
    );
    let dir = root.join("attempts");
    let meta = dir.symlink_metadata().context("cannot inspect recovery directory")?;
    ensure!(meta.is_dir() && meta.mode() & 0o077 == 0, "expected a private recovery directory (mode 0700)");
    let data = root.join("data").symlink_metadata()?;
    ensure!((data.dev(), data.ino()) != (meta.dev(), meta.ino()), "recovery directory aliases database");
    let path = dir.join(format!("{name}.attempt"));
    check_external_path(&path)?;
    Ok(path)
}

impl Proposal {
    pub(super) fn submit(self, changes: Vec<Change>, json: bool, out: &mut impl Write) -> Result<i32> {
        let mut db = self.store.open()?;
        let snapshot = db.snapshot()?;
        let version = snapshot.version();
        if let Some(expected) = &self.if_version {
            let (id, rev) = expected.split_once(':').context("expected ID:REVISION")?;
            ensure!(parse_id(id)? == db.id(), "database identity mismatch");
            let n = rev.parse::<u64>().context("invalid revision")?;
            ensure!(n.to_string() == rev, "expected canonical decimal revision");
            if n != version.revision() {
                let version = token(version);
                if json {
                    emit(out, Report::Mismatch { outcome: "version_mismatch", version })?;
                } else {
                    writeln!(out, "Version mismatch. Observed {version}. No attempt prepared.")?;
                }
                return Ok(6);
            }
        }
        let attempt = snapshot.prepare(changes)?;
        let generated = self.attempt.is_none();
        let name = self.attempt.unwrap_or_else(|| format!("{:032x}", u128::from_be_bytes(attempt.id())));
        let path = recovery(&self.store.path, &name)?;
        attempt.save(path).context("cannot save attempt. This invocation did not submit. Never reuse a name")?;
        let result = if self.prepare_only {
            receipt(out, json, &name, attempt.base(), None)
        } else {
            decide(&mut db, &attempt, &name, true, json, out)
        };
        // If submission or writing the reply fails, the caller may have no
        // other way to learn a generated name. Don't echo user input here.
        if generated { result.with_context(|| format!("saved attempt {name}")) } else { result }
    }
}

pub(super) fn resolve(store: Store, name: String, retry: bool, json: bool, out: &mut impl Write) -> Result<i32> {
    let path = recovery(&store.path, &name)?;
    let attempt = Attempt::load(path).context("cannot load attempt. No decision established")?;
    let mut db = store.open()?;
    ensure!(db.id() == attempt.base().database(), "database identity mismatch");
    decide(&mut db, &attempt, &name, retry, json, out)
}

fn decide(
    db: &mut Database,
    attempt: &Attempt,
    name: &str,
    submit: bool,
    json: bool,
    out: &mut impl Write,
) -> Result<i32> {
    let outcome = if submit { db.commit(attempt) } else { db.resolve(attempt) }
        .context("no decision established. Keep the saved attempt and use podly db resolve")?;
    receipt(out, json, name, attempt.base(), Some(outcome))
        .context("reply lost. Use podly db resolve with the same name")
}

fn receipt(out: &mut impl Write, json: bool, name: &str, version: Version, outcome: Option<Outcome>) -> Result<i32> {
    let (outcome, code) = match outcome {
        Some(Outcome::Committed) => ("committed", 0),
        Some(Outcome::Conflict) => ("conflict", 4),
        Some(Outcome::Unknown) => ("unknown", 5),
        None => ("prepared", 0),
    };
    let base = token(version);
    let target = version.revision().checked_add(1).context("revision exhausted")?.to_string();
    if json {
        emit(out, Report::Receipt { attempt: name.to_owned(), outcome, base, target })?;
    } else {
        writeln!(out, "{outcome} (base {base}, target revision {target})\nAttempt {name}")?;
        if code == 4 {
            writeln!(
                out,
                "Nothing was stored, because another change came first. Look at the new value, then try again."
            )?;
        }
        if code == 5 {
            writeln!(out, "Keep the attempt. Use podly db resolve again or add --retry to submit it unchanged.")?;
        }
    }
    out.flush()?;
    Ok(code)
}
