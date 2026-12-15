//! Tests for the prompt block decoder.

use super::join_text;
use houyicoder_protocol::error::ErrorCategory;
use houyicoder_protocol::frontend::run::{ContentBlock, EmbeddedResource};

fn text(body: &str) -> ContentBlock {
    ContentBlock::Text { text: body.into() }
}

#[test]
fn test_text_blocks_joined() {
    let joined = join_text(vec![text("one "), text("two")]).expect("text is carried");
    assert_eq!(joined, "one two");
}

#[test]
fn test_image_block_refused() {
    let err = join_text(vec![
        text("before"),
        ContentBlock::Image {
            data: "AAAA".into(),
            mime_type: "image/png".into(),
        },
    ])
    .expect_err("image is not carried");
    assert_eq!(err.category, ErrorCategory::InvalidRequest);
    assert!(err.message.contains("image"), "{}", err.message);
}

#[test]
fn test_resource_block_refused() {
    let err = join_text(vec![ContentBlock::Resource {
        resource: EmbeddedResource {
            uri: "untitled:plan".into(),
            text: Some("hi".into()),
            blob: None,
            mime_type: None,
        },
    }])
    .expect_err("an embedded resource is not carried here");
    assert_eq!(err.category, ErrorCategory::InvalidRequest);
    assert!(err.message.contains("resource"), "{}", err.message);
}
