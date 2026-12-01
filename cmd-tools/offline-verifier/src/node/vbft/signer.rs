//! Offline commit replay. A journal belongs to one network and one public key.
use crate::{
    node::{store::Store, NodeResult},
    Hash,
};
use p256::ecdsa::{signature::Signer, Signature, SigningKey};
use redb::{
    ConcurrencyMode, Database, Durability, ReadableDatabase, ReadableTable, TableDefinition,
    WriteTransaction,
};
use std::{
    fs::{File, OpenOptions},
    io::Read,
    path::Path,
};
use zeroize::Zeroizing;

pub(in crate::node) struct Commit {
    pub(super) height: u32,
    pub(super) hash: Hash,
    pub(super) proposer: u32,
    pub(super) committer: u16,
}

impl Commit {
    pub(super) fn prefix(&self) -> Vec<u8> {
        let mut msg = vec![2]; // Go BlockCommitMessage
        msg.extend(u32::from(self.committer).to_le_bytes());
        msg.extend(self.proposer.to_le_bytes());
        msg.extend(self.height.to_le_bytes());
        msg.extend(self.hash);
        msg.extend([0, 0]); // full block, no additional endorsements attached
        msg
    }
    fn payload(&self, key: &SigningKey, mut msg: Vec<u8>) -> Vec<u8> {
        let sig: Signature = key.sign(&self.hash);
        msg.push(64);
        msg.extend(sig.to_bytes());
        let mut out = vec![0; 40];
        out.extend(self.committer.to_le_bytes());
        out.extend([0; 4]);
        out.push(msg.len() as u8);
        out.extend(msg);
        let envelope: Signature = key.sign(&out);
        out.push(33);
        out.extend(key.verifying_key().to_encoded_point(true).as_bytes());
        out.push(64);
        out.extend(envelope.to_bytes());
        out
    }
}

// One durable high-water mark. Reserving another height permanently closes earlier heights.
type Entry = (u64, &'static [u8; 33], u32, &'static [u8; 32]);
const STATE: TableDefinition<u8, Entry> = TableDefinition::new("vbft.commit-watermark.v1");

fn writer(db: &Database) -> NodeResult<WriteTransaction> {
    let mut w = db.begin_write()?;
    w.set_durability(Durability::Immediate)?;
    w.set_two_phase_commit(true);
    Ok(w)
}

pub(in crate::node) fn init(path: &Path, key: &[u8]) -> NodeResult<()> {
    let key: &[u8; 33] = key.try_into()?;
    crate::public_key(key)?;
    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(path)?;
    // Persist the name before making the initialized record visible to another process.
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    File::open(parent)?.sync_all()?;
    let db = Database::builder()
        .set_concurrency_mode(ConcurrencyMode::MultiWriter)
        .create_with_backend(redb::backends::FileBackend::new(file))?;
    let w = writer(&db)?;
    w.open_table(STATE)?
        .insert(0, (crate::network().id, key, 0, &[0; 32]))?;
    w.commit()?;
    Ok(())
}

pub(super) fn watermark(path: &Path, key: &SigningKey) -> NodeResult<(u32, Hash)> {
    let db = Database::builder()
        .set_concurrency_mode(ConcurrencyMode::MultiWriter)
        .open(path)?;
    let r = db.begin_read()?;
    let table = r.open_table(STATE)?;
    let record = table.get(0)?.ok_or("missing signing journal record")?;
    let (network, owner, height, digest) = record.value();
    if network != crate::network().id
        || owner != key.verifying_key().to_encoded_point(true).as_bytes()
    {
        return Err("wrong journal network or signer".into());
    }
    Ok((height, *digest))
}

pub(super) fn reserve(path: &Path, key: &[u8; 33], height: u32, digest: &Hash) -> NodeResult<()> {
    let db = Database::builder()
        .set_concurrency_mode(ConcurrencyMode::MultiWriter)
        .open(path)?;
    let w = writer(&db)?;
    let mut table = w.open_table(STATE)?;
    let record = table.get(0)?.ok_or("missing signing journal record")?;
    let (network, owner, last, locked) = record.value();
    if network != crate::network().id || owner != key {
        return Err("wrong journal network or signer".into());
    }
    if height == 0 || height < last || (height == last && digest != locked) {
        return Err("conflicting or stale VBFT commit".into());
    }
    if height == last {
        return Ok(());
    }
    drop(record);
    table.insert(0, (network, key, height, digest))?;
    drop(table);
    #[cfg(test)]
    tests::exit_at("before");
    w.commit()?;
    #[cfg(test)]
    tests::exit_at("after");
    Ok(())
}

pub(in crate::node) fn local_keygen(path: &Path) -> NodeResult<String> {
    use std::io::Write;
    let mut secret = Zeroizing::new([0u8; 32]);
    let key = loop {
        getrandom::fill(&mut *secret).map_err(|_| "signing key generation failed")?;
        if let Ok(k) = SigningKey::from_slice(&secret[..]) {
            break k;
        }
    };
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(path)?;
    f.write_all(&secret[..])?;
    f.sync_all()?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    File::open(parent)?.sync_all()?;
    Ok(hex::encode(
        key.verifying_key().to_encoded_point(true).as_bytes(),
    ))
}

pub(in crate::node) fn read_key(input: impl Read) -> NodeResult<SigningKey> {
    let mut buf = Zeroizing::new([0u8; 33]);
    let mut input = input.take(33);
    input
        .read_exact(&mut buf[..32])
        .map_err(|_| "expected 32 raw signing key bytes on stdin")?;
    if input.read(&mut buf[32..])? != 0 {
        return Err("expected 32 raw signing key bytes on stdin".into());
    }
    SigningKey::from_slice(&buf[..32]).map_err(|_| "invalid P-256 signing key".into())
}

pub(in crate::node) fn replay(
    store: &Store,
    path: &Path,
    height: u32,
    input: impl Read,
) -> NodeResult<serde_json::Value> {
    let key = read_key(input)?;
    let encoded = key.verifying_key().to_encoded_point(true);
    let vote = store.certified_commit(height, encoded.as_bytes())?;
    let msg = vote.prefix();
    reserve(
        path,
        encoded.as_bytes().try_into()?,
        height,
        &crate::hash(&msg),
    )?;
    let payload = vote.payload(&key, msg);
    Ok(
        serde_json::json!({"height":height,"hash":crate::display(vote.hash),"committer":vote.committer,"payload":hex::encode(payload)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn owner() -> [u8; 33] {
        SigningKey::from_slice(&[7; 32])
            .unwrap()
            .verifying_key()
            .to_encoded_point(true)
            .as_bytes()
            .try_into()
            .unwrap()
    }

    pub(super) fn exit_at(point: &str) {
        if std::env::var("ONT_TEST_JOURNAL_EXIT").as_deref() == Ok(point) {
            std::process::exit(71);
        }
    }

    #[test]
    fn crash_child() {
        if let Some(path) = std::env::var_os("ONT_TEST_VOTE_FILE") {
            reserve(Path::new(&path), &owner(), 5, &[1; 32]).unwrap();
        }
    }

    #[test]
    fn journal_recovers_across_process_exit() {
        let dir = std::env::temp_dir().join(format!("ont-vote-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let key = owner();
        for point in ["before", "after"] {
            let path = dir.join(point);
            init(&path, &key).unwrap();
            assert!(init(&path, &key).is_err());
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "node::vbft::signer::tests::crash_child"])
                .env("ONT_TEST_VOTE_FILE", &path)
                .env("ONT_TEST_JOURNAL_EXIT", point)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(71));
            let alternative = reserve(&path, &key, 5, &[2; 32]);
            assert_eq!(alternative.is_ok(), point == "before");
            let locked = if point == "before" { [2; 32] } else { [1; 32] };
            reserve(&path, &key, 5, &locked).unwrap();
            assert!(reserve(&path, &[9; 33], 6, &locked).is_err());
            reserve(&path, &key, 6, &locked).unwrap();
            assert!(reserve(&path, &key, 5, &locked).is_err());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
