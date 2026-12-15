use super::*;

#[test]
fn test_put_then_get_repeats() {
    let key = block_key("rust", "fn main() {}\n");
    let block = vec![vec![(Style::default(), "fn main() {}".into())]];
    store_block(key.clone(), block);
    let hit = stored_block(&key).expect("a stored block comes back from the cache");
    assert_eq!(hit.len(), 1);
}

#[test]
fn test_capacity_evicts_oldest() {
    for index in 0..=CAPACITY {
        store_block(block_key("rust", &format!("block {index}")), Vec::new());
    }
    CACHE.with_borrow(|cache| assert!(cache.map.len() <= CAPACITY));
    assert!(
        stored_block(&block_key("rust", "block 0")).is_none(),
        "the oldest block is evicted first"
    );
}
