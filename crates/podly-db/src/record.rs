//! Canonical v1 encoding. The persisted handle is exactly the proposed row.

use std::{collections::BTreeMap, io};

use sha2::{Digest, Sha256};

use super::{Attempt, Change, DatabaseId, Version, fresh, invalid};

const HEADER: &[u8; 8] = b"PODLYID1";
const ROW: &[u8; 8] = b"PODLYTX1";
const DIGEST: usize = 32;
const MAX_CHANGES: usize = 65_536;
pub const LIMIT: usize = 16 * 1024 * 1024;

pub struct Decoded {
    pub id: [u8; 16],
    pub base: Version,
    pub changes: Vec<Change>,
}

fn finish(mut body: Vec<u8>) -> Vec<u8> {
    body.extend_from_slice(&Sha256::digest(&body));
    body
}

fn verify<'a>(bytes: &'a [u8], magic: &[u8]) -> io::Result<&'a [u8]> {
    if bytes.len() > LIMIT || bytes.len() < DIGEST {
        return Err(invalid("invalid record length"));
    }
    let (body, digest) = bytes.split_at(bytes.len() - DIGEST);
    if &Sha256::digest(body)[..] != digest {
        return Err(invalid("record checksum mismatch"));
    }
    body.strip_prefix(magic).ok_or_else(|| invalid("unknown format"))
}

pub fn marker(id: DatabaseId) -> Vec<u8> {
    finish([HEADER.as_slice(), &id].concat())
}

pub fn identity(bytes: &[u8]) -> io::Result<DatabaseId> {
    verify(bytes, HEADER)?.try_into().map_err(|_| invalid("bad identity size"))
}

fn length(n: usize) -> io::Result<[u8; 4]> {
    Ok(u32::try_from(n).map_err(|_| invalid("length overflow"))?.to_be_bytes())
}

pub fn prepare(base: Version, changes: impl IntoIterator<Item = Change>) -> io::Result<Attempt> {
    base.next()?;
    let mut body = ROW.to_vec();
    body.extend(base.database);
    body.extend(base.revision.to_be_bytes());
    let id = fresh()?;
    body.extend(id);

    let mut sorted = BTreeMap::new();
    let mut size = body.len() + 4 + DIGEST;
    for change in changes {
        let (key, value) = match change {
            Change::Put(k, v) => (k, Some(v)),
            Change::Delete(k) => (k, None),
        };
        size = size.saturating_add(5).saturating_add(key.len());
        if let Some(v) = &value {
            size = size.saturating_add(4).saturating_add(v.len());
        }
        if size > LIMIT || sorted.len() == MAX_CHANGES {
            return Err(invalid("batch too large"));
        }
        if sorted.insert(key, value).is_some() {
            return Err(invalid("duplicate key"));
        }
    }
    if sorted.is_empty() {
        return Err(invalid("empty batch"));
    }
    body.extend(length(sorted.len())?);
    for (key, value) in sorted {
        body.extend(length(key.len())?);
        body.extend(key);
        body.push(u8::from(value.is_some()));
        if let Some(value) = value {
            body.extend(length(value.len())?);
            body.extend(value);
        }
    }
    Ok(Attempt { id, base, bytes: finish(body) })
}

fn take<const N: usize>(input: &mut &[u8]) -> io::Result<[u8; N]> {
    let (head, tail) = input.split_first_chunk().ok_or_else(|| invalid("truncated record"))?;
    *input = tail;
    Ok(*head)
}

fn count(input: &mut &[u8]) -> io::Result<usize> {
    usize::try_from(u32::from_be_bytes(take(input)?)).map_err(|_| invalid("length overflow"))
}

fn field<'a>(input: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let n = count(input)?;
    input.split_off(..n).ok_or_else(|| invalid("truncated field"))
}

pub fn decode(bytes: &[u8]) -> io::Result<Decoded> {
    let mut input = verify(bytes, ROW)?;
    let base = Version { database: take(&mut input)?, revision: u64::from_be_bytes(take(&mut input)?) };
    base.next()?;
    let id = take::<16>(&mut input)?;
    let n = count(&mut input)?;
    if !(1..=MAX_CHANGES).contains(&n) {
        return Err(invalid("invalid operation count"));
    }
    let mut changes = Vec::new();
    let mut previous = None;
    for _ in 0..n {
        let key = field(&mut input)?;
        if previous.is_some_and(|prev| prev >= key) {
            return Err(invalid("keys out of order or duplicated"));
        }
        previous = Some(key);
        changes.push(match take::<1>(&mut input)? {
            [0] => Change::Delete(key.to_vec()),
            [1] => Change::Put(key.to_vec(), field(&mut input)?.to_vec()),
            _ => return Err(invalid("unknown operation")),
        });
    }
    if !input.is_empty() {
        return Err(invalid("trailing data"));
    }
    Ok(Decoded { id, base, changes })
}

#[cfg(test)]
mod tests {
    use Change::*;

    use super::*;

    #[test]
    fn exact_size_and_change_limits_round_trip() {
        let base = Version { database: [8; 16], revision: 0 };
        let put = |size| Put(vec![], vec![0; size]);
        let overhead = prepare(base, [put(0)]).unwrap().as_bytes().len();
        let full = prepare(base, [put(LIMIT - overhead)]).unwrap();
        assert_eq!(full.as_bytes().len(), LIMIT);
        assert_eq!(Attempt::from_bytes(full.as_bytes()).unwrap().as_bytes(), full.as_bytes());
        assert!(prepare(base, [put(LIMIT - overhead + 1)]).is_err());

        let changes = (0..MAX_CHANGES).map(|i| Delete(i.to_be_bytes().to_vec()));
        let many = prepare(base, changes).unwrap();
        assert_eq!(decode(many.as_bytes()).unwrap().changes.len(), MAX_CHANGES);
    }

    #[test]
    fn bounds_and_duplicate_keys() {
        let base = Version { database: [8; 16], revision: 0 };
        assert!(prepare(base, []).is_err());
        assert!(prepare(base, [Delete(vec![]), Put(vec![], vec![])]).is_err());
        assert!(prepare(base, [Put(vec![], vec![0; LIMIT])]).is_err());
        let many = (0..=MAX_CHANGES).map(|i| Delete(i.to_be_bytes().to_vec()));
        assert!(prepare(base, many).is_err());
    }

    #[test]
    fn strict_framing_even_with_a_valid_checksum() {
        let base = Version { database: [8; 16], revision: 123 };
        let attempt = prepare(base, [Delete(vec![2]), Delete(vec![1])]).unwrap();
        let bytes = attempt.as_bytes();
        let body = &bytes[..bytes.len() - DIGEST];
        assert_eq!(&body[52..], &[0, 0, 0, 1, 1, 0, 0, 0, 0, 1, 2, 0]);
        assert_eq!(Attempt::from_bytes(bytes).unwrap().as_bytes(), bytes);
        for i in 0..body.len() {
            assert!(decode(&finish(body[..i].to_vec())).is_err());
        }
        for i in 0..bytes.len() {
            let mut damaged = bytes.to_vec();
            damaged[i] ^= 1;
            assert!(decode(&damaged).is_err());
        }
        for (offset, bad) in [(0, 0), (48, 255), (51, 0), (52, 255), (57, 2), (62, 1), (62, 0)] {
            let mut invalid = body.to_vec();
            invalid[offset] = bad;
            assert!(decode(&finish(invalid)).is_err());
        }
        let mut invalid = body.to_vec();
        invalid[24..32].fill(255);
        assert!(decode(&finish(invalid)).is_err());
        assert!(decode(&finish([body, &[0]].concat())).is_err());
    }
}
