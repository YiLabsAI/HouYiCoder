//! Tests for the client file-system reverse verbs.

use super::*;

#[test]
fn test_read_request_wire_shape() {
    let req = ReadTextFileRequest::new("s1", "/abs/a.rs")
        .line(10)
        .limit(20);
    let j = serde_json::to_string(&req).expect("serialize");
    assert!(j.contains(r#""sessionId":"s1""#), "{j}");
    assert!(j.contains(r#""path":"/abs/a.rs""#), "{j}");
    assert!(j.contains(r#""line":10"#), "{j}");
    assert!(j.contains(r#""limit":20"#), "{j}");
    let back: ReadTextFileRequest = serde_json::from_str(&j).expect("decode");
    assert_eq!(back.line, Some(10));
    assert_eq!(back.limit, Some(20));
}

#[test]
fn test_read_omits_unset_paging() {
    let req = ReadTextFileRequest::new("s1", "/abs/a.rs");
    let j = serde_json::to_string(&req).expect("serialize");
    assert!(!j.contains("line"), "unset line omitted: {j}");
    assert!(!j.contains("limit"), "unset limit omitted: {j}");
}

#[test]
fn test_read_response_carries_content() {
    let resp = ReadTextFileResponse::new("hello");
    let j = serde_json::to_string(&resp).expect("serialize");
    assert!(j.contains(r#""content":"hello""#), "{j}");
    let back: ReadTextFileResponse = serde_json::from_str(&j).expect("decode");
    assert_eq!(back.content, "hello");
}

#[test]
fn test_write_request_wire_shape() {
    let req = WriteTextFileRequest::new("s1", "/abs/a.rs", "body");
    let j = serde_json::to_string(&req).expect("serialize");
    assert!(j.contains(r#""sessionId":"s1""#), "{j}");
    assert!(j.contains(r#""path":"/abs/a.rs""#), "{j}");
    assert!(j.contains(r#""content":"body""#), "{j}");
    let back: WriteTextFileRequest = serde_json::from_str(&j).expect("decode");
    assert_eq!(back.content, "body");
}

#[test]
fn test_write_decodes_empty_result() {
    // A client may answer with an empty object; the response has to decode it
    // rather than demand a field.
    let back: WriteTextFileResponse = serde_json::from_str("{}").expect("decode empty");
    assert!(back.meta.is_none());
    let j = serde_json::to_string(&WriteTextFileResponse::new()).expect("serialize");
    assert_eq!(j, "{}");
}
