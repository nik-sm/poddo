//! One replaceable copy of the state, so that a client need not read every
//! record. It is only a starting point. Numbered records stay forever and
//! decide everything, so an old copy just means reading a few more of them.
//! See verification/database/Bookmark.tla for the rules this relies on.
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use podly_db::DatabaseId;
use serde::{Deserialize, Serialize};

use super::State;
use crate::mailbox::atomic_write_bytes;

#[derive(Serialize)]
struct Saved<'a> {
    database: DatabaseId,
    state: &'a State,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Loaded {
    database: DatabaseId,
    state: State,
}

pub(super) fn encode(database: DatabaseId, state: &State) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&Saved { database, state })?)
}

/// The gzip checksum also rejects a damaged or cut off file.
pub(super) fn load(path: &Path, database: DatabaseId) -> Result<State> {
    let mut bytes = Vec::new();
    GzDecoder::new(fs::File::open(path)?).read_to_end(&mut bytes)?;
    let saved: Loaded = serde_json::from_slice(&bytes)?;
    ensure!(saved.database == database, "bookmark belongs to another mailbox");
    Ok(saved.state)
}

/// Replace the bookmark, even with an older one. Both are true states.
pub(crate) fn save(path: &Path, encoded: &[u8]) -> Result<()> {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
    gzip.write_all(encoded)?;
    atomic_write_bytes(path, &gzip.finish()?)?;
    // A writer killed halfway leaves its private file behind. Removing one
    // that is still in use only makes that writer fail. Use server times.
    let written = path.metadata()?.modified()?;
    for entry in fs::read_dir(path.parent().context("missing bookmark directory")?)?.flatten() {
        let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| written.duration_since(t).ok());
        if entry.path() != path && old.is_some_and(|age| age > Duration::from_secs(3600)) {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}
