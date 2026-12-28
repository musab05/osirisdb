#[cfg(test)]
mod tests {
    use osirisdb::storage::page::heap::heap_page::{HEADER_SIZE, HeapPage, PAGE_SIZE, SLOT_SIZE};

    #[test]
    fn insert_tuple_at_slot_empty_page_with_gap() {
        let mut page = HeapPage::new(1);
        let tuple = b"hello world";

        assert_eq!(page.insert_tuple_at_slot(3, tuple), Some(3));
        assert_eq!(page.slot_count(), 4);

        for id in 0..3 {
            assert_eq!(page.get_tuple(id), None);
            let off = HEADER_SIZE + id as usize * SLOT_SIZE;
            assert_eq!(&page.as_bytes()[off..off + SLOT_SIZE], &[0, 0, 0, 0]);
        }

        assert_eq!(page.get_tuple(3), Some(tuple.as_slice()));
    }

    #[test]
    fn insert_tuple_at_slot_rejects_live_slot_and_reuses_deleted_slot() {
        let mut page = HeapPage::new(1);
        let first = b"first";
        let second = b"second";

        assert_eq!(page.insert_tuple_at_slot(1, first), Some(1));
        assert_eq!(page.slot_count(), 2);

        // Live slot must not be overwritten.
        assert_eq!(page.insert_tuple_at_slot(1, second), None);
        assert_eq!(page.get_tuple(1), Some(first.as_slice()));

        // Deleted slot can be reused without growing slot_count.
        assert!(page.delete_tuple(1));
        assert_eq!(page.insert_tuple_at_slot(1, second), Some(1));
        assert_eq!(page.slot_count(), 2);
        assert_eq!(page.get_tuple(1), Some(second.as_slice()));
    }

    #[test]
    fn insert_tuple_at_slot_compacts_when_fragmented() {
        let mut page = HeapPage::new(1);
        let big = vec![0xAB; 2000];
        let s0 = page.insert_tuple(&big).unwrap();
        let s1 = page.insert_tuple(&big).unwrap();
        assert!(page.delete_tuple(s0));

        // Contiguous free_space() is small, but total_free_space() has room after compaction.
        let replacement = vec![0xCD; 1900];
        assert_eq!(page.insert_tuple_at_slot(s0, &replacement), Some(s0));
        assert_eq!(page.get_tuple(s0), Some(replacement.as_slice()));
        assert_eq!(page.get_tuple(s1), Some(big.as_slice()));
    }

    #[test]
    fn insert_tuple_at_slot_rejects_oversized_tuple() {
        let mut page = HeapPage::new(1);
        let too_big = vec![0u8; PAGE_SIZE];
        assert_eq!(page.insert_tuple_at_slot(0, &too_big), None);
        assert_eq!(page.slot_count(), 0);
    }
}
