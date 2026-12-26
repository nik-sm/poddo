//! Differential test using only the library's public API.
use std::collections::HashMap;

use podly_db::{Attempt, Change, Database, Outcome::*, Snapshot};

type Map = HashMap<Vec<u8>, Vec<u8>>;

fn compare(view: &Snapshot, expected: &Map) {
    assert_eq!(view.iter().len(), expected.len());
    let mut previous = None;
    for (k, v) in view.iter() {
        assert!(previous.is_none_or(|prev| prev < k));
        assert_eq!(expected[k], v);
        assert_eq!(view.get(k), Some(v));
        previous = Some(k);
    }
}

#[test]
fn delayed_batches_against_reference_map() -> std::io::Result<()> {
    for seed in [0, 1, 42, u32::MAX] {
        exercise_history(seed)?;
    }
    Ok(())
}

fn exercise_history(mut seed: u32) -> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("db");
    let mut db = Database::create(&path)?;
    let mut versions = vec![(db.snapshot()?, Map::new())];
    let mut winners = Vec::new();
    let mut handles = Vec::new();
    let mut draw = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed >> 8
    };
    for step in 0..256 {
        if step % 19 == 0 {
            db = Database::reopen(&path, db.id())?;
        }
        let index = if draw() % 3 == 0 { draw() as usize % versions.len() } else { winners.len() };
        let (view, prior) = &versions[index];
        compare(view, prior);
        let mut after = prior.clone();
        let mut batch = Vec::new();
        let start = draw() % 12;
        for offset in 0..=draw() % 4 {
            let k = vec![0xff, 0, ((start + offset) % 12) as u8];
            if draw() % 3 == 0 {
                after.remove(&k);
                batch.push(Change::Delete(k));
            } else {
                let v = draw().to_be_bytes().to_vec();
                after.insert(k.clone(), v.clone());
                batch.push(Change::Put(k, v));
            }
        }
        let attempt = view.prepare(batch)?;
        let restored = Attempt::from_bytes(attempt.as_bytes())?;
        if index == winners.len() {
            assert_eq!(db.resolve(&restored)?, Unknown);
            assert_eq!(db.commit(&restored)?, Committed);
            let next = db.snapshot()?;
            assert_ne!(next.version(), view.version());
            versions.push((next, after));
            winners.push(step);
        } else {
            assert_eq!(db.commit(&restored)?, Conflict);
        }
        handles.push((index, attempt));
        let current = db.snapshot()?;
        compare(&current, &versions[winners.len()].1);
        let choice = draw() as usize % handles.len();
        let (base, old) = &handles[choice];
        let expected = if winners[*base] == choice { Committed } else { Conflict };
        assert_eq!(db.resolve(old)?, expected);
        assert_eq!(db.commit(old)?, expected);
        assert_eq!(db.snapshot()?.version(), current.version());
    }
    let mut recovered = Database::open(&path)?;
    for (id, (base, attempt)) in handles.iter().enumerate() {
        assert_eq!(recovered.resolve(attempt)?, if winners[*base] == id { Committed } else { Conflict });
    }
    compare(&recovered.snapshot()?, &versions[winners.len()].1);
    Ok(())
}
