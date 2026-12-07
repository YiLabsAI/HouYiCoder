//! The write boundary refuses an entry that looks like a credential, before any
//! file is created, and names the rule rather than the matched text.

use super::super::MarkdownMemoryProvider;
use houyicoder_api::memory::MemoryProvider;
use houyicoder_context::{MemoryEntry, MemoryError, MemoryScope, MemoryType};
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::path::PathBuf;
use std::process::id;

fn root(tag: &str) -> PathBuf {
    let root = temp_dir().join(format!("secret-{tag}-{}", id()));
    drop(remove_dir_all(&root));
    create_dir_all(&root).expect("mkdir");
    root
}

#[test]
fn test_credential_write_refused() {
    let root = root("refuse");
    let provider = MarkdownMemoryProvider::new(root.clone());
    let outcome = provider.write_in_scope(
        MemoryEntry::new(
            "leak",
            "deploy with sk-ant-api03-abcdefghijklmnopqrst",
            MemoryType::Reference,
        ),
        MemoryScope::Auto,
        None,
    );
    assert!(
        matches!(outcome, Err(MemoryError::Secret(_))),
        "the write is refused: {outcome:?}"
    );
    assert!(!root.join("leak.md").exists(), "no record lands");
    drop(remove_dir_all(&root));
}

#[test]
fn test_ordinary_write_passes() {
    let root = root("pass");
    let provider = MarkdownMemoryProvider::new(root.clone());
    let outcome = provider.write_in_scope(
        MemoryEntry::new(
            "policy",
            "integration tests hit a real database",
            MemoryType::Feedback,
        ),
        MemoryScope::Auto,
        None,
    );
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(root.join("policy.md").exists(), "the record lands");
    drop(remove_dir_all(&root));
}

#[test]
fn test_private_key_refused() {
    let root = root("pem");
    let provider = MarkdownMemoryProvider::new(root.clone());
    let outcome = provider.write_in_scope(
        MemoryEntry::new(
            "key",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIE\n-----END RSA PRIVATE KEY-----",
            MemoryType::Reference,
        ),
        MemoryScope::Auto,
        None,
    );
    assert!(
        matches!(outcome, Err(MemoryError::Secret(_))),
        "{outcome:?}"
    );
    drop(remove_dir_all(&root));
}

#[test]
fn test_description_checked() {
    let root = root("desc");
    let provider = MarkdownMemoryProvider::new(root.clone());
    let outcome = provider.write_in_scope(
        MemoryEntry::new("note", "harmless body", MemoryType::Reference)
            .with_meta("token ghp_abcdefghijklmnopqrstuvwxyz", 0),
        MemoryScope::Auto,
        None,
    );
    assert!(
        matches!(outcome, Err(MemoryError::Secret(_))),
        "{outcome:?}"
    );
    drop(remove_dir_all(&root));
}

/// Ordinary prose that happens to carry a prefix is not a credential: the
/// suffix length is what separates an identifier from a key.
#[test]
fn test_prefix_words_pass() {
    let root = root("words");
    let provider = MarkdownMemoryProvider::new(root.clone());
    for (key, body) in [
        ("region", "deploy to ASIA-EAST region"),
        ("registry", "npm_registry is configured"),
        ("hub", "hf_hub cache lives in the workspace"),
    ] {
        let outcome = provider.write_in_scope(
            MemoryEntry::new(key, body, MemoryType::Reference),
            MemoryScope::Auto,
            None,
        );
        assert!(outcome.is_ok(), "{key}: {outcome:?}");
    }
    drop(remove_dir_all(&root));
}

/// An access key id has a fixed body length and alphabet, so a region name or
/// a short word after the prefix is not one.
#[test]
fn test_access_key_body() {
    let root = root("aws");
    let provider = MarkdownMemoryProvider::new(root.clone());
    let key = provider.write_in_scope(
        MemoryEntry::new("aws", "id AKIAABCDEFGHIJKLMNOP", MemoryType::Reference),
        MemoryScope::Auto,
        None,
    );
    assert!(matches!(key, Err(MemoryError::Secret(_))), "{key:?}");
    let word = provider.write_in_scope(
        MemoryEntry::new("region", "AKIA-EAST region", MemoryType::Reference),
        MemoryScope::Auto,
        None,
    );
    assert!(word.is_ok(), "{word:?}");
    drop(remove_dir_all(&root));
}

/// An access key id embedded inside a longer identifier is not one: the
/// prefix has to start a word.
#[test]
fn test_access_key_embedded() {
    let root = root("embedded");
    let provider = MarkdownMemoryProvider::new(root.clone());
    let outcome = provider.write_in_scope(
        MemoryEntry::new(
            "embedded",
            "identifier xAKIAABCDEFGHIJKLMNOP",
            MemoryType::Reference,
        ),
        MemoryScope::Auto,
        None,
    );
    assert!(outcome.is_ok(), "{outcome:?}");
    drop(remove_dir_all(&root));
}
