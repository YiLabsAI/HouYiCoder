//! A bounded cache of highlighted code blocks.
//!
//! Syntect parses a line per redraw, and its highlighter carries state from
//! one line to the next, so a line's colours depend on the lines before it.
//! Blocks are cached whole, keyed by fence language and the block source: a
//! closed block comes back without parsing, and the growing tail of an open
//! block is a new key each frame, which is the work the block needs anyway.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};

use ratatui::style::Style;

/// The most blocks held at once. A screen shows a handful; the bound keeps a
/// long session from retaining every block it ever drew.
const CAPACITY: usize = 128;

type Key = (String, u64);
type Spans = Vec<(Style, String)>;
type Block = Vec<Spans>;

#[derive(Default)]
struct Cache {
    map: HashMap<Key, Block>,
    order: VecDeque<Key>,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

/// The cache key for one fenced block of the given language.
pub(super) fn block_key(lang: &str, source: &str) -> Key {
    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    (lang.to_string(), hasher.finish())
}

/// The rendered lines stored for a block, marked as most recently used. The
/// clone is per visible block, not per line, and the store is bounded.
pub(super) fn stored_block(key: &Key) -> Option<Block> {
    CACHE.with_borrow_mut(|cache| {
        let block = cache.map.get(key)?.clone();
        touch(&mut cache.order, key);
        Some(block)
    })
}

/// Store a block's rendered lines and evict the least recently used entries.
pub(super) fn store_block(key: Key, block: Block) {
    CACHE.with_borrow_mut(|cache| {
        touch(&mut cache.order, &key);
        cache.map.insert(key, block);
        while cache.order.len() > CAPACITY {
            if let Some(old) = cache.order.pop_front() {
                cache.map.remove(&old);
            }
        }
    });
}

/// How many blocks the cache holds; a render test uses it to prove the cache
/// is written, which the drawn rows alone cannot show.
#[cfg(test)]
pub(super) fn block_count() -> usize {
    CACHE.with_borrow(|cache| cache.map.len())
}

/// Move a key to the back of the recency queue, adding it when absent.
fn touch(order: &mut VecDeque<Key>, key: &Key) {
    if let Some(index) = order.iter().position(|item| item == key) {
        order.remove(index);
    }
    order.push_back(key.clone());
}

#[cfg(test)]
mod tests;
