// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use crate::change_feed::processor::estimator::{
    extract_first_item_lsn, extract_lsn_from_session_token,
};
use serde_json::json;

#[test]
fn parses_v1_and_v2_session_token_lsns() {
    assert_eq!(extract_lsn_from_session_token("0:1#100#0=100"), Some(100));
    assert_eq!(
        extract_lsn_from_session_token("0:1#42#0=42,1:1#10#0=10"),
        Some(42)
    );
    assert_eq!(extract_lsn_from_session_token("0:-1#17"), Some(17));
    assert_eq!(extract_lsn_from_session_token("0:5"), Some(5));
    assert_eq!(extract_lsn_from_session_token(""), None);
    assert_eq!(extract_lsn_from_session_token("invalid"), None);
}

#[test]
fn extracts_lsn_from_latest_and_avad_documents() {
    assert_eq!(
        extract_first_item_lsn(&json!({ "id": "1", "_lsn": 12 })),
        Some(12)
    );
    assert_eq!(
        extract_first_item_lsn(&json!({ "id": "1", "_lsn": "15" })),
        Some(15)
    );
    assert_eq!(
        extract_first_item_lsn(&json!({ "current": { "id": "1" }, "metadata": { "lsn": 27 } })),
        Some(27)
    );
    assert_eq!(
        extract_first_item_lsn(&json!({ "current": { "id": "1", "_lsn": 31 }, "metadata": {} })),
        Some(31)
    );
    assert_eq!(extract_first_item_lsn(&json!({ "id": "1" })), None);
}
