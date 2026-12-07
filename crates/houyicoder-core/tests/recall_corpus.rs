//! Shared corpus loading and seeding for the recall benchmark suites. The
//! fixture carries two hundred topic entries in recency order plus sixty-four
//! query pairs: English lexical, CJK lexical, CJK queries over English
//! descriptions, English paraphrases with no lexical overlap, and negatives.
//!
//! Seeding pins one mtime per entry, a second apart in fixture order, because
//! the rank breaks score ties by recency and files written inside one second
//! would tie in filesystem-hash order, making the candidate window unstable.

use std::collections::hash_map::DefaultHasher;
use std::env::{self, temp_dir};
use std::fs::{self, FileTimes};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fs::OpenOptions;
use houyicoder_api::memory::MemoryProvider;
use houyicoder_context::{MemoryEntry, MemoryScope, MemoryType};
use houyicoder_memory::MarkdownMemoryProvider;
use serde::Deserialize;
use std::process::id;

/// One topic record: the description is the frontmatter line the lexical
/// rank scores, the body rides along for the write path only.
#[derive(Deserialize)]
pub struct CorpusEntry {
    pub key: String,
    pub description: String,
    pub body: String,
}

/// One benchmark query. The category selects the gate the pair feeds, and
/// expected is the key a correct recall surfaces, absent for negatives.
#[derive(Deserialize)]
pub struct CorpusPair {
    pub category: String,
    pub query: String,
    pub expected: Option<String>,
}

#[derive(Deserialize)]
pub struct Corpus {
    pub entries: Vec<CorpusEntry>,
    pub pairs: Vec<CorpusPair>,
}

impl Corpus {
    /// Every pair in one category, in fixture order.
    pub fn pairs_in(&self, category: &str) -> Vec<&CorpusPair> {
        self.pairs
            .iter()
            .filter(|p| p.category == category)
            .collect()
    }
}

/// Read the fixture that ships beside the tests.
pub fn load_corpus() -> Corpus {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/recall_corpus.json");
    let text = fs::read_to_string(&path).expect("corpus fixture readable");
    serde_json::from_str(&text).expect("corpus fixture parses")
}

/// Seed every entry under a fresh root and return the provider over it plus
/// the root for cleanup. The description travels as the record's own summary,
/// so the corpus measures the write path a caller actually uses.
#[allow(dead_code)]
pub fn seed_corpus(corpus: &Corpus) -> (MarkdownMemoryProvider, PathBuf) {
    let root = unique_root("recall-corpus");
    fs::create_dir_all(&root).expect("corpus root creatable");
    let provider = MarkdownMemoryProvider::new(root.clone());
    for entry in &corpus.entries {
        provider
            .write_in_scope(
                MemoryEntry::new(entry.key.as_str(), entry.body.clone(), MemoryType::Project)
                    .with_meta(entry.description.clone(), 0),
                MemoryScope::Auto,
                None,
            )
            .expect("corpus entry seeds");
    }
    pin_recency(&root, corpus);
    (provider, root)
}

/// Seed the corpus once under a shared cache directory, reusing it across tests
/// so multi-process test runners avoid writing hundreds of files repeatedly.
#[allow(dead_code)]
pub fn shared_seed_corpus(corpus: &Corpus) -> (MarkdownMemoryProvider, PathBuf) {
    let mut hasher = DefaultHasher::new();
    corpus.entries.len().hash(&mut hasher);
    for entry in &corpus.entries {
        entry.key.hash(&mut hasher);
        entry.description.hash(&mut hasher);
        entry.body.hash(&mut hasher);
    }
    let hash = hasher.finish();
    let root = temp_dir().join(format!("houyi-recall-shared-{hash:016x}"));
    let ready = root.join(".ready");
    if !ready.exists() {
        let tmp = unique_root("recall-shared-tmp");
        fs::create_dir_all(&tmp).expect("corpus tmp creatable");
        let provider = MarkdownMemoryProvider::new(tmp.clone());
        for entry in &corpus.entries {
            provider
                .write_in_scope(
                    MemoryEntry::new(entry.key.as_str(), entry.body.clone(), MemoryType::Project)
                        .with_meta(entry.description.clone(), 0),
                    MemoryScope::Auto,
                    None,
                )
                .expect("corpus entry seeds");
        }
        pin_recency(&tmp, corpus);
        drop(fs::write(tmp.join(".ready"), b"ok"));
        if fs::rename(&tmp, &root).is_err() {
            drop(fs::remove_dir_all(&tmp));
        }
    }
    (MarkdownMemoryProvider::new(root.clone()), root)
}

/// Best-effort cleanup of a seeded root.
#[allow(dead_code)]
pub fn discard_root(root: &Path) {
    let _removed = fs::remove_dir_all(root);
}

/// Give every topic file a distinct mtime, a second apart in fixture order
/// and safely in the past, so recency tie-breaks are deterministic.
fn pin_recency(root: &Path, corpus: &Corpus) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock readable")
        .as_secs();
    let base = now.saturating_sub(corpus.entries.len() as u64 + 60);
    for (index, entry) in corpus.entries.iter().enumerate() {
        let path = root.join(format!("{}.md", entry.key));
        let file = OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("topic file openable");
        let modified = UNIX_EPOCH + Duration::from_secs(base + index as u64);
        file.set_times(FileTimes::new().set_modified(modified))
            .expect("mtime pinnable");
    }
}

#[allow(dead_code)]
static SEQ: AtomicUsize = AtomicUsize::new(0);

#[allow(dead_code)]
fn unique_root(tag: &str) -> PathBuf {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    env::temp_dir().join(format!("{tag}-{}-{seq}-{nanos}", id()))
}
