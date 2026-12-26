use osirisdb::storage::error::StorageError;
use osirisdb::storage::page::raw_page::PAGE_SIZE;
use osirisdb::storage::wal::wal_manager::{Lsn, WalManager};
use osirisdb::storage::wal::wal_record::{WalRecord, WalRecordType};
use std::collections::HashSet;
use std::env::temp_dir;
use std::fs;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::thread;

fn create_dummy_record() -> WalRecord {
    WalRecord {
        lsn: 0,
        prev_lsn: 0,
        txn_id: 1,
        record_type: WalRecordType::Insert,
        file_id: 1,
        page_id: 1,
        offset: 0,
        length: 10,
        before_image: vec![],
        after_image: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
    }
}

#[test]
fn test_log_manager_initialization() {
    let log_path = temp_dir().join("test_init.log");
    let manager = WalManager::new(&log_path).unwrap();

    assert_eq!(manager.get_flushed_lsn(), 0);

    // Clean up
    let _ = fs::remove_file(log_path);
}

#[test]
fn test_log_manager_append_and_flush() {
    let log_path = temp_dir().join("test_append_flush.log");
    let manager = WalManager::new(&log_path).unwrap();

    assert_eq!(manager.get_flushed_lsn(), 0);

    let mut record1 = create_dummy_record();
    let lsn1 = manager.append_record(&mut record1).unwrap();
    assert_eq!(lsn1, Lsn(1));

    let mut record2 = create_dummy_record();
    let lsn2 = manager.append_record(&mut record2).unwrap();
    assert_eq!(lsn2, Lsn(2));

    // Flush manually
    manager.flush().unwrap();

    // Now flushed_lsn should be updated to 2
    assert_eq!(manager.get_flushed_lsn(), 2);

    // Clean up
    let _ = fs::remove_file(log_path);
}

#[test]
fn test_log_manager_group_commit_wait_for_flush() {
    let log_path = temp_dir().join("test_group_commit.log");
    let manager = Arc::new(WalManager::new(&log_path).unwrap());

    let mut record = create_dummy_record();
    let lsn = manager.append_record(&mut record).unwrap();

    // Spawn a worker thread that waits for the background thread to flush
    let manager_clone = Arc::clone(&manager);
    let handle = thread::spawn(move || {
        manager_clone.wait_for_flush(lsn.0).unwrap();
    });

    handle.join().unwrap();
    assert!(manager.get_flushed_lsn() >= lsn.0);

    // Clean up
    let _ = fs::remove_file(log_path);
}

#[test]
fn test_log_manager_concurrent_appenders() {
    let log_path = temp_dir().join("test_concurrent_append.log");
    let manager = Arc::new(WalManager::new(&log_path).unwrap());
    let collected_lsns = Arc::new(Mutex::new(Vec::new()));

    let num_threads = 8;
    let records_per_thread = 100;
    let mut handles = Vec::new();

    for thread_idx in 0..num_threads {
        let mgr = Arc::clone(&manager);
        let lsns_ref = Arc::clone(&collected_lsns);

        handles.push(thread::spawn(move || {
            for i in 0..records_per_thread {
                let mut record = create_dummy_record();
                record.txn_id = (thread_idx * 1000 + i) as u64;
                let lsn = mgr.append_record(&mut record).unwrap();
                lsns_ref.lock().unwrap().push(lsn.0);
            }
        }));
    }

    for handle in handles {
        handle.join().unwrap();
    }

    let all_lsns = collected_lsns.lock().unwrap();
    assert_eq!(all_lsns.len(), num_threads * records_per_thread);

    // Verify all LSNs are unique and strictly in range [1..=800]
    let unique_set: HashSet<u64> = all_lsns.iter().copied().collect();
    assert_eq!(unique_set.len(), num_threads * records_per_thread);

    for expected in 1..=(num_threads * records_per_thread) as u64 {
        assert!(unique_set.contains(&expected));
    }

    // Clean up
    let _ = fs::remove_file(log_path);
}

#[test]
fn test_log_manager_concurrent_group_commit() {
    let log_path = temp_dir().join("test_concurrent_group_commit.log");
    let manager = Arc::new(WalManager::new(&log_path).unwrap());

    let num_threads = 10;
    let mut handles = Vec::new();

    for _ in 0..num_threads {
        let mgr = Arc::clone(&manager);
        handles.push(thread::spawn(move || {
            let mut record = create_dummy_record();
            let lsn = mgr.append_record(&mut record).unwrap();
            // Block until this record is safely flushed to disk
            mgr.wait_for_flush(lsn.0).unwrap();
            assert!(mgr.get_flushed_lsn() >= lsn.0);
        }));
    }

    for handle in handles {
        handle.join().unwrap();
    }

    assert!(manager.get_flushed_lsn() >= num_threads as u64);

    // Clean up
    let _ = fs::remove_file(log_path);
}

#[test]
fn test_log_manager_auto_flush_on_capacity() {
    let log_path = temp_dir().join("test_auto_flush_capacity.log");
    let manager = WalManager::new(&log_path).unwrap();

    // Append enough records to exceed the 4096-byte default capacity
    for _ in 0..100 {
        let mut record = create_dummy_record();
        manager.append_record(&mut record).unwrap();
    }

    // Auto-flush must have occurred because 100 * ~55 bytes > 4096 bytes
    assert!(manager.get_flushed_lsn() > 0);

    // Clean up
    let _ = fs::remove_file(log_path);
}

#[test]
fn test_wal_record_validation_and_bounds() {
    let mut rec = create_dummy_record();
    rec.lsn = 42;
    let bytes = rec.serialize().unwrap();

    // Valid round-trip
    let decoded = WalRecord::deserialize(&bytes).unwrap();
    assert_eq!(decoded.lsn, 42);
    assert_eq!(decoded.after_image, rec.after_image);

    // Too small
    assert_eq!(
        WalRecord::deserialize(&bytes[..10]).unwrap_err(),
        StorageError::LogRecordTooSmall
    );

    // Checksum mismatch
    let mut flipped = bytes.clone();
    flipped[10] ^= 0xFF;
    assert_eq!(
        WalRecord::deserialize(&flipped).unwrap_err(),
        StorageError::ChecksumMismatch
    );

    // Oversized image length rejected on serialize
    let mut oversized = create_dummy_record();
    oversized.after_image = vec![0u8; PAGE_SIZE + 1];
    let oversized_bytes = oversized.serialize().unwrap();
    assert!(matches!(
        WalRecord::deserialize(&oversized_bytes),
        Err(StorageError::WalFieldLengthExceeded {
            field: "after_len",
            ..
        })
    ));

    // Trailing garbage bytes inside payload rejected
    let mut with_trailing = bytes[..bytes.len() - 4].to_vec();
    with_trailing.extend_from_slice(&[0xAA, 0xBB]);
    let crc = osirisdb::storage::integrity::checksum::crc32c(&with_trailing);
    with_trailing.extend_from_slice(&crc.to_le_bytes());
    assert_eq!(
        WalRecord::deserialize(&with_trailing).unwrap_err(),
        StorageError::CorruptRecord
    );
}

#[test]
fn test_wal_manager_recovers_next_lsn_and_ignores_torn_tail() {
    let log_path = temp_dir().join("test_recover_next_lsn.log");
    let _ = fs::remove_file(&log_path);

    {
        let mut manager = WalManager::new(&log_path).unwrap();
        for _ in 0..3 {
            let mut rec = create_dummy_record();
            manager.append_record(&mut rec).unwrap();
        }
        manager.shutdown().unwrap();
    }

    // Append incomplete/torn bytes to simulate crash mid-write
    {
        let mut f = fs::OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(&[1, 2, 3, 4, 5]).unwrap();
    }

    // Reopen: must recover max_lsn = 3 and assign LSN 4 next
    let mut reopened = WalManager::new(&log_path).unwrap();
    assert_eq!(reopened.get_flushed_lsn(), 3);

    let mut rec4 = create_dummy_record();
    let lsn4 = reopened.append_record(&mut rec4).unwrap();
    assert_eq!(lsn4, Lsn(4));
    reopened.shutdown().unwrap();

    let _ = fs::remove_file(log_path);
}

#[test]
fn test_wal_manager_truncate_before_and_disk_lsn_order() {
    let log_path = temp_dir().join("test_truncate_before.log");
    let _ = fs::remove_file(&log_path);

    let mut manager = WalManager::new(&log_path).unwrap();
    for i in 1..=5u64 {
        let mut rec = create_dummy_record();
        let lsn = manager.append_record(&mut rec).unwrap();
        assert_eq!(lsn, Lsn(i));
    }
    manager.flush().unwrap();

    // Truncate records with LSN < 4; only 4 and 5 should remain
    manager.truncate_before(4).unwrap();
    manager.shutdown().unwrap();

    let raw = fs::read(&log_path).unwrap();
    let remaining = WalRecord::scan_records(&raw, false).unwrap();
    let lsns: Vec<u64> = remaining.iter().map(|r| r.lsn).collect();
    assert_eq!(lsns, vec![4, 5]);

    let _ = fs::remove_file(log_path);
}

#[test]
fn test_wal_manager_concurrent_disk_order_matches_lsn() {
    let log_path = temp_dir().join("test_concurrent_disk_order.log");
    let _ = fs::remove_file(&log_path);

    let manager = Arc::new(WalManager::new(&log_path).unwrap());
    let mut handles = Vec::new();

    for t in 0..4 {
        let mgr = Arc::clone(&manager);
        handles.push(thread::spawn(move || {
            for i in 0..25 {
                let mut rec = create_dummy_record();
                rec.txn_id = (t * 100 + i) as u64;
                mgr.append_record(&mut rec).unwrap();
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }
    manager.flush().unwrap();
    drop(manager);

    let raw = fs::read(&log_path).unwrap();
    let records = WalRecord::scan_records(&raw, false).unwrap();
    assert_eq!(records.len(), 100);
    for (idx, rec) in records.iter().enumerate() {
        assert_eq!(rec.lsn, (idx + 1) as u64);
    }

    let _ = fs::remove_file(log_path);
}
