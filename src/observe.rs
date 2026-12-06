//! Types for a file's state: its database record from the last sync, its observation on disk during a cycle, and the transition between the two.

use std::time::SystemTime;

/// BLAKE3 hash of a file's content.
pub type Hash = [u8; 32];

/// Modification time, size, and content hash of a file at a single moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub mtime: SystemTime,
    pub size: u64,
    pub hash: Hash,
}

/// Database record for a key at a location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recorded {
    /// Nothing is recorded for the key at this location yet.
    None,
    /// Deletion record: replica deleted the file here, or found it missing after a sync.
    Deleted,
    /// Snapshot of the file after the last sync.
    Snapshot(Snapshot),
}

impl Recorded {
    /// Return the recorded snapshot, if there is one.
    pub fn snapshot(&self) -> Option<&Snapshot> {
        match self {
            Recorded::Snapshot(s) => Some(s),
            _ => None,
        }
    }

    /// True if the location has a snapshot or a deletion record.
    pub fn is_recorded(&self) -> bool {
        !matches!(self, Recorded::None)
    }
}

/// State of a key's file at a location, as a cycle finds it on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    Present(Snapshot),
    Missing,
    Unreadable(String),
}

impl Observation {
    /// Return the observed snapshot if the file is present.
    pub fn snapshot(&self) -> Option<&Snapshot> {
        match self {
            Observation::Present(s) => Some(s),
            _ => None,
        }
    }

    /// Return the observed content hash if the file is present.
    pub fn hash(&self) -> Option<Hash> {
        self.snapshot().map(|s| s.hash)
    }
}

/// Kind of change between a location's record and this cycle's observation of its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transition {
    Unchanged,
    Edited,
    /// File present with no record. If another location of the key has a record, this location takes its content from the others. Otherwise it proposes its own content.
    Appeared,
    /// File present at a location recorded as deleted. It counts as an edit, since someone deleted the file here and then put it back.
    Recreated,
    Disappeared,
    Unreadable,
}

/// Compare a record with what the cycle observed and return the transition.
pub fn classify(recorded: &Recorded, observation: &Observation) -> Transition {
    match (recorded, observation) {
        (_, Observation::Unreadable(_)) => Transition::Unreadable,
        (Recorded::None, Observation::Missing) => Transition::Unchanged,
        (Recorded::None, Observation::Present(_)) => Transition::Appeared,
        (Recorded::Deleted, Observation::Missing) => Transition::Unchanged,
        (Recorded::Deleted, Observation::Present(_)) => Transition::Recreated,
        (Recorded::Snapshot(_), Observation::Missing) => Transition::Disappeared,
        (Recorded::Snapshot(r), Observation::Present(s)) => if r.hash == s.hash { Transition::Unchanged } else { Transition::Edited },
    }
}

/// Format the first four bytes of a hash as hex, for logs and the dashboard.
pub fn short_hash(hash: &Hash) -> String {
    hash[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// Format the whole hash as hex. Blob files in the store use this text as their names.
pub fn hex(hash: &Hash) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// Parse a 64-character hex string into a hash. Other text gives None.
pub fn from_hex(text: &str) -> Option<Hash> {
    if text.len() != 64 || !text.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(hash: u8) -> Snapshot {
        Snapshot { mtime: SystemTime::UNIX_EPOCH, size: 1, hash: [hash; 32] }
    }

    #[test]
    fn classify_covers_each_record_and_observation_pair() {
        assert_eq!(classify(&Recorded::None, &Observation::Missing), Transition::Unchanged);
        assert_eq!(classify(&Recorded::None, &Observation::Present(snap(1))), Transition::Appeared);
        assert_eq!(classify(&Recorded::Deleted, &Observation::Missing), Transition::Unchanged);
        assert_eq!(classify(&Recorded::Deleted, &Observation::Present(snap(1))), Transition::Recreated);
        assert_eq!(classify(&Recorded::Snapshot(snap(1)), &Observation::Missing), Transition::Disappeared);
        assert_eq!(classify(&Recorded::Snapshot(snap(1)), &Observation::Present(snap(1))), Transition::Unchanged);
        assert_eq!(classify(&Recorded::Snapshot(snap(1)), &Observation::Present(snap(2))), Transition::Edited);
        // Unreadable files classify as Unreadable regardless of the record.
        assert_eq!(classify(&Recorded::None, &Observation::Unreadable("denied".into())), Transition::Unreadable);
        assert_eq!(classify(&Recorded::Snapshot(snap(1)), &Observation::Unreadable("denied".into())), Transition::Unreadable);
    }

    #[test]
    fn hex_round_trips() {
        let h = [0xabu8; 32];
        assert_eq!(from_hex(&hex(&h)), Some(h));
        assert_eq!(short_hash(&h), "abababab");
        assert_eq!(from_hex("zz"), None);
    }
}
