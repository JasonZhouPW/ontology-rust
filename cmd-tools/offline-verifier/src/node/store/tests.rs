use super::*;
use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
};
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/node-testdata/");
fn sample(h: u32) -> Vec<u8> {
    std::fs::read(format!("{FIXTURES}{h:08}.bin")).unwrap()
}
#[test]
fn crash_child() {
    let Some(path) = std::env::var_os("ONT_TEST_CHILD_DB") else {
        return;
    };
    let mut db = if std::env::var("ONT_TEST_COMMIT_BOUNDARY").as_deref() == Ok("first-sync") {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let db = Database::builder()
            .set_concurrency_mode(ConcurrencyMode::MultiWriter)
            .create_with_backend(ObserveFlush(redb::backends::FileBackend::new(file)))
            .unwrap();
        Store(Arc::new(db))
    } else {
        Store::open(Path::new(&path), false).unwrap()
    };
    let h = std::env::var("ONT_TEST_CHILD_HEIGHT")
        .unwrap()
        .parse()
        .unwrap();
    db.append(sample(h)).unwrap();
}
#[test]
fn killed_writer_recovers_complete_block_or_parent() {
    let dir = std::env::temp_dir().join(format!("ont-redb-crash-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    for (anchor, next) in [(181, 182), (182, 183), (21045688, 21045689)] {
        // 182 contains a normal transaction, 183 rotates the committee.
        let anchor_raw = sample(anchor);
        let digest = display(verify_block(&anchor_raw).unwrap().hash);
        for point in ["before", "first-sync", "after"] {
            let path = dir.join(format!("{anchor}-{point}"));
            let mut db = Store::open(&path, true).unwrap();
            db.init(&anchor_raw, anchor, &digest).unwrap();
            let old_cfg = if anchor == 21045688 { 20985689 } else { 0 };
            let config = sample(old_cfg);
            let cfg_hash = display(
                crate::read_header(&mut crate::Reader { rest: &config })
                    .unwrap()
                    .hash,
            );
            db.enable_vbft(&config, &cfg_hash).unwrap();
            let raw = sample(next);
            let block = crate::verify_block_body(&raw, crate::BlockUse::Import).unwrap();
            let txid = block.transactions.first().map(|(tx, _)| display(tx.hash));
            if !block.governance {
                if let Some((_, r)) = block.transactions.first() {
                    db.submit_with_min_price(&raw[r.clone()], None, 0).unwrap();
                }
            }
            drop(db);
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "node::store::tests::crash_child", "--nocapture"])
                .env("ONT_TEST_CHILD_DB", &path)
                .env("ONT_TEST_CHILD_HEIGHT", next.to_string())
                .env("ONT_TEST_COMMIT_BOUNDARY", point)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let stdout = child.stdout.take().unwrap();
            let (send, recv) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let found = BufReader::new(stdout)
                    .lines()
                    .map_while(Result::ok)
                    .any(|l| l.contains(&format!("commit boundary {point}")));
                let _ = send.send(found);
            });
            let found = recv.recv_timeout(std::time::Duration::from_secs(20));
            let _ = child.kill();
            child.wait().unwrap();
            assert_eq!(found, Ok(true), "child failed to reach {point}");
            let mut db = Store::open(&path, false).unwrap();
            let committed = point == "after";
            assert_eq!(db.tip().unwrap().0, if committed { next } else { anchor });
            assert_eq!(
                db.committee_height().unwrap(),
                Some(if committed && next != 182 {
                    next
                } else {
                    old_cfg
                })
            );
            if let Some(id) = txid {
                assert_eq!(
                    db.pending(&id).unwrap().is_some(),
                    !committed && !block.governance
                );
                assert_eq!(db.transaction(&id).unwrap().is_some(), committed);
            }
            db.inspect(None).unwrap();
            db.append(raw.clone()).unwrap();
            db.append(raw).unwrap();
            db.inspect(None).unwrap();
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

use redb::{backends::FileBackend, BackendError, StorageBackend};
use std::{
    ops::Bound,
    sync::atomic::{AtomicBool, Ordering},
};

static COMMITTING: AtomicBool = AtomicBool::new(false);

pub(super) fn before_commit() {
    COMMITTING.store(true, Ordering::Relaxed);
    boundary("before");
}
pub(super) fn boundary(point: &str) {
    if std::env::var("ONT_TEST_COMMIT_BOUNDARY").as_deref() == Ok(point) {
        println!("commit boundary {point}");
        std::io::stdout().flush().unwrap();
        loop {
            std::thread::park();
        }
    }
}

// Observe the first real flush within redb's commit. All I/O and locking
// still go through the native file backend on the same filesystem.
#[derive(Debug)]
struct ObserveFlush(FileBackend);
impl StorageBackend for ObserveFlush {
    fn sync_data(&self) -> Result<(), BackendError> {
        self.0.sync_data()?;
        if COMMITTING.load(Ordering::Relaxed) {
            boundary("first-sync");
        }
        Ok(())
    }
    fn len(&self) -> Result<u64, BackendError> {
        self.0.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.0.read(offset, out)
    }
    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.0.set_len(len)
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.0.write(offset, data)
    }
    fn close(&self) -> Result<(), BackendError> {
        self.0.close()
    }
    fn try_lock_range(&self, s: Bound<u64>, e: Bound<u64>) -> Result<bool, BackendError> {
        self.0.try_lock_range(s, e)
    }
    fn try_lock_shared_range(&self, s: Bound<u64>, e: Bound<u64>) -> Result<bool, BackendError> {
        self.0.try_lock_shared_range(s, e)
    }
    fn lock_range(&self, s: Bound<u64>, e: Bound<u64>) -> Result<(), BackendError> {
        self.0.lock_range(s, e)
    }
    fn lock_shared_range(&self, s: Bound<u64>, e: Bound<u64>) -> Result<(), BackendError> {
        self.0.lock_shared_range(s, e)
    }
    fn unlock_range(&self, s: Bound<u64>, e: Bound<u64>) -> Result<(), BackendError> {
        self.0.unlock_range(s, e)
    }
    fn query_lock_range(&self, s: Bound<u64>, e: Bound<u64>) -> Result<bool, BackendError> {
        self.0.query_lock_range(s, e)
    }
}

#[test]
fn rejected_candidate_and_partial_index_failure_preserve_tip_and_pool() {
    let path = std::env::temp_dir().join(format!("ont-redb-rollback-{}", std::process::id()));
    let mut db = Store::open(&path, true).unwrap();
    let parent = sample(181);
    let parent_hash = display(verify_block(&parent).unwrap().hash);
    db.init(&parent, 181, &parent_hash).unwrap();
    let raw = sample(182);
    assert!(Candidate::from_peer(raw.clone(), 183).is_err());
    let mut wrong_parent = Candidate::from_peer(raw.clone(), 182).unwrap();
    wrong_parent.block.parent = [0; 32];
    assert!(db.commit(wrong_parent).is_err());
    let mut candidate = Candidate::from_peer(raw.clone(), 182).unwrap();
    let (tx, r) = &candidate.block.transactions[0];
    let txid = display(tx.hash);
    db.submit_with_min_price(&raw[r.clone()], None, 0).unwrap();
    // Exercise an actual duplicate-key error after the block and its first
    // index entry have been staged in the transaction.
    let extra = verify_block(&raw).unwrap().transactions.remove(0);
    candidate.block.transactions.push(extra);
    assert!(db.commit(candidate).is_err());
    assert_eq!(db.tip().unwrap(), (181, parent_hash));
    assert!(db.block(182).unwrap().is_none());
    assert!(db.transaction(&txid).unwrap().is_none());
    assert_eq!(db.pool().unwrap(), vec![txid.clone()]);
    db.append(raw).unwrap();
    assert!(db.pending(&txid).unwrap().is_none());
    db.inspect(None).unwrap();
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn old_schema_upgrade_rolls_back_and_retries() {
    let dir = std::env::temp_dir().join(format!("ont-api-migration-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("ledger.redb");
    let mut db = Store::for_sync(&path).unwrap();
    let one = include_bytes!("../../../testdata/00000001.bin");
    db.append(one.to_vec()).unwrap();
    let expected = db.tip().unwrap().1;
    // Recreate a v1 layout with a damaged duplicate canonical hash.
    let w = db.write().unwrap();
    w.delete_table(HEIGHTS).unwrap();
    w.delete_table(proofs::NODES).unwrap();
    w.open_table(META).unwrap().insert("schema", 1).unwrap();
    w.open_table(HASHES)
        .unwrap()
        .insert(1, &key(crate::MAINNET_GENESIS_HASH).unwrap())
        .unwrap();
    w.commit().unwrap();
    assert!(Store::open(&path, false).is_err());
    let r = db.0.begin_read().unwrap();
    assert_eq!(meta(&r.open_table(META).unwrap(), "schema").unwrap(), 1);
    assert!(r.open_table(HEIGHTS).is_err());
    drop(r);
    let w = db.write().unwrap();
    w.open_table(HASHES)
        .unwrap()
        .insert(1, &key(&expected).unwrap())
        .unwrap();
    w.commit().unwrap();
    drop(db);
    let db = Store::open(&path, false).unwrap();
    assert_eq!(db.block_height(&expected).unwrap(), Some(1));
    assert_eq!(db.inspect(None).unwrap()["blocks"], 2);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn gas_budget_must_fit_the_pool_amount_type() {
    for (limit, price, ok) in [
        (0, u64::MAX, true),
        (u64::MAX, 1, true),
        (u64::MAX / 2, 2, true),
        (u64::MAX / 2 + 1, 2, false),
        (u64::MAX, u64::MAX, false),
    ] {
        assert_eq!(check_gas_budget(limit, price).is_ok(), ok);
    }
}

#[test]
fn pool_activation_uses_committed_tip() {
    for (tip, eip, multi) in [
        (13_919_999, false, true),
        (13_920_000, true, true),
        (20_950_990, true, true),
        (20_950_991, true, false),
        (20_950_999, true, false),
        (20_951_000, true, true),
    ] {
        assert_eq!(check_pool_fork(tip, 0xd3, 1).is_ok(), eip);
        assert_eq!(check_pool_fork(tip, 0xd1, 2).is_ok(), multi);
        assert!(check_pool_fork(tip, 0xd1, 1).is_ok());
    }
}

#[test]
fn genesis_sync_checks_block_root_before_commit() {
    let db = Database::builder()
        .create_with_backend(redb::backends::InMemoryBackend::new())
        .unwrap();
    let mut store = Store(Arc::new(db));
    store.init_genesis().unwrap();
    let first = include_bytes!("../../../testdata/00000001.bin");
    let mut candidate = Candidate::from_peer(first.to_vec(), 1).unwrap();
    candidate.block.block_root = [0; 32];
    assert!(store
        .commit(candidate)
        .unwrap_err()
        .to_string()
        .contains("block root mismatch"));
    assert_eq!(store.tip().unwrap().0, 0);
    store.append(first.to_vec()).unwrap();
    for height in 2..=5 {
        store.append(sample(height)).unwrap();
    }
    store.inspect(None).unwrap();
    assert_eq!(
        store.status().unwrap()["executed_height"],
        serde_json::Value::Null
    );
}

#[test]
fn pool_gas_policy_matches_go_defaults() {
    for (kind, limit, price, ok) in [
        (0xd1, 19999, 500, false),
        (0xd1, 20000, 499, false),
        (0xd1, 20000, 500, true),
        (0xd0, 19999999, 500, false),
        (0xd0, 20000000, 500, true),
        (0xd3, 15000000, 500, true),
        (0xd3, 15000001, 500, false),
    ] {
        assert_eq!(check_pool_gas(kind, limit, price, 500).is_ok(), ok);
    }
}

#[test]
fn pending_nonce_replacement_survives_restart_and_schema_upgrade() {
    use k256::ecdsa::SigningKey;
    use sha3::{Digest, Keccak256};
    let signer = SigningKey::from_bytes(&[4; 32].into()).unwrap();
    let signed = |price: u64| {
        let prefix = || {
            let mut r = rlp::RlpStream::new_list(9);
            r.append(&2u64)
                .append(&(price * 1_000_000_000))
                .append(&21_000u64)
                .append(&[11u8; 20].as_slice())
                .append_empty_data()
                .append_empty_data();
            r
        };
        let mut unsigned = prefix();
        unsigned
            .append(&58u64)
            .append_empty_data()
            .append_empty_data();
        let (sig, v) = signer
            .sign_digest_recoverable(Keccak256::new_with_prefix(unsigned.out()))
            .unwrap();
        let mut r = prefix();
        r.append(&(151u64 + u64::from(v.to_byte())));
        for scalar in sig.to_bytes().chunks_exact(32) {
            r.append(&&scalar[scalar.iter().position(|b| *b != 0).unwrap()..]);
        }
        let raw = r.out();
        let mut wire = vec![0, 0xd3, raw.len() as u8];
        wire.extend(raw);
        wire
    };
    let path = std::env::temp_dir().join(format!("ont-pending-nonce-{}", std::process::id()));
    let mut db = Store::open(&path, true).unwrap();
    let anchor = include_bytes!("../../../testdata/21097338.bin");
    db.init(
        anchor,
        21097338,
        "81cd31920a4f75c9efe66733cf57a97074d92af79d0b4bfea19992f87f1420fe",
    )
    .unwrap();
    let low = signed(500);
    let high = signed(506);
    let first = db.submit(&low, None).unwrap();
    assert!(db.submit(&signed(505), None).is_err());
    let winner = db.submit(&high, None).unwrap();
    assert_eq!(db.pool().unwrap().as_slice(), std::slice::from_ref(&winner));
    assert!(db.pending(&first).unwrap().is_none());
    assert_eq!(db.inspect(None).unwrap()["pending_bytes"], high.len());
    // A v4 pool could contain both hashes. Rebuild the index from their original order.
    let w = db.write().unwrap();
    w.delete_table(NONCES).unwrap();
    w.open_table(META).unwrap().insert("schema", 4).unwrap();
    w.open_table(POOL)
        .unwrap()
        .insert(&key(&first).unwrap(), (1, low.as_slice()))
        .unwrap();
    w.open_table(META)
        .unwrap()
        .insert("pool_bytes", (low.len() + high.len()) as u64)
        .unwrap();
    w.commit().unwrap();
    drop(db);
    let db = Store::open(&path, false).unwrap();
    assert_eq!(db.pool().unwrap(), [winner]);
    assert_eq!(db.inspect(None).unwrap()["pending_bytes"], high.len());
    drop(db);
    std::fs::remove_file(path).unwrap();
}
