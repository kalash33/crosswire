//! Match-and-replace rules routes: read, replace (validated and compiled
//! before the swap), the master switch, persistence, the `rules` event frame,
//! the stats shape and the stored-value load error.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Opts, TestApp, Ws};
use serde_json::{json, Value};

const DEADLINE: Duration = Duration::from_secs(3);

const ID_A: &str = "01JD0000000000000000000001";
const ID_B: &str = "01JD0000000000000000000002";

fn admin(cookie: &str) -> [(&str, &str); 3] {
    [
        ("Cookie", cookie),
        ("Sec-Fetch-Site", "same-origin"),
        ("Content-Type", "application/json"),
    ]
}

fn read(cookie: &str) -> [(&str, &str); 2] {
    [("Cookie", cookie), ("Sec-Fetch-Site", "same-origin")]
}

/// One rule as the document spells it.
fn rule(id: &str, enabled: bool, target: &str, kind: &str, pattern: &str, replace: &str) -> Value {
    json!({
        "id": id,
        "name": "r",
        "enabled": enabled,
        "target": target,
        "match": { "type": kind, "pattern": pattern, "case_insensitive": false },
        "replace": replace,
        "applies_to": "in-scope",
        "comment": ""
    })
}

fn doc(enabled: bool, rules: Vec<Value>) -> Value {
    json!({
        "format": "crosswire.match-replace",
        "version": 1,
        "enabled": enabled,
        "rules": rules
    })
}

/// A valid two-rule document: one enabled header rule, one disabled body rule.
fn good_doc() -> Value {
    doc(
        true,
        vec![
            rule(
                ID_A,
                true,
                "request-header",
                "regex",
                "^X-Secret-Pattern: .*$",
                "X-Test: 1",
            ),
            rule(ID_B, false, "response-body", "literal", "foo", "bar"),
        ],
    )
}

async fn put_rules(app: &TestApp, cookie: &str, body: &Value) -> common::Resp {
    let bytes = serde_json::to_vec(body).unwrap();
    app.send("PUT", "/api/v1/rules", &admin(cookie), Some(&bytes))
        .await
}

async fn get_rules(app: &TestApp, cookie: &str) -> Value {
    let resp = app.get("/api/v1/rules", &read(cookie)).await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    resp.json()
}

/// The document part of a `GET /rules` body (without `stats`/`load_error`).
fn doc_part(v: &Value) -> Value {
    let mut v = v.clone();
    if let Value::Object(map) = &mut v {
        map.remove("stats");
        map.remove("load_error");
    }
    v
}

fn audit_log(app: &TestApp) -> String {
    std::fs::read_to_string(app.store.dir().join("audit.jsonl")).unwrap_or_default()
}

#[tokio::test]
async fn get_on_a_fresh_project_is_an_empty_disabled_set() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let v = get_rules(&app, &cookie).await;
    assert_eq!(v["format"], "crosswire.match-replace");
    assert_eq!(v["version"], 1);
    assert_eq!(v["enabled"], false);
    assert_eq!(v["rules"], json!([]));
    assert_eq!(v["stats"], json!({}));
    assert!(v.get("load_error").is_none(), "no load error: {v}");
}

#[tokio::test]
async fn put_then_get_round_trips_swaps_and_persists() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let before = app.state.rules.handle().load();

    let put = put_rules(&app, &cookie, &good_doc()).await;
    assert_eq!(put.status, 200, "{}", put.body_string());

    // GET returns the document as sent.
    let v = get_rules(&app, &cookie).await;
    assert_eq!(doc_part(&v), good_doc());

    // The live set the proxy reads was swapped: master on, one enabled rule.
    let live = app.state.rules.handle().load();
    assert!(!Arc::ptr_eq(&before, &live), "the compiled set was swapped");
    assert!(live.enabled());
    assert_eq!(live.rules().len(), 1);
    assert_eq!(live.rules()[0].id().to_string(), ID_A);

    // Persisted under `match_replace`, as the same document.
    let stored = app
        .store
        .control()
        .unwrap()
        .setting_get("match_replace")
        .unwrap()
        .expect("the match_replace setting was written");
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored, good_doc());

    // Audited with the rule count only: never a pattern or a replacement.
    let log = audit_log(&app);
    let row = log
        .lines()
        .find(|l| l.contains("\"rules.set\""))
        .expect("rules.set is audited");
    assert!(row.contains("2 rules"), "{row}");
    for secret in ["X-Secret-Pattern", "X-Test", "foo", "bar"] {
        assert!(!log.contains(secret), "audit carries {secret}: {log}");
    }
}

#[tokio::test]
async fn stats_shape_per_enabled_rule() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    assert_eq!(put_rules(&app, &cookie, &good_doc()).await.status, 200);
    let v = get_rules(&app, &cookie).await;
    let stats = v["stats"].as_object().expect("stats is an object");
    assert_eq!(stats.len(), 1, "only enabled rules have counters: {v}");
    let s = &stats[ID_A];
    for key in ["hits", "messages", "failed", "capped"] {
        assert_eq!(s[key], 0, "{key} in {s}");
    }
    for key in [
        "too_large",
        "encoded",
        "streaming",
        "expect_continue",
        "budget",
    ] {
        assert_eq!(s["skipped"][key], 0, "skipped.{key} in {s}");
    }
}

/// Every validation code is a `422 rules_invalid` with an `errors` entry
/// naming the rule, the field and the code.
#[tokio::test]
async fn each_validation_code_is_422() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;

    let long = |n: usize| "a".repeat(n);
    let mut named = rule(ID_A, true, "request-body", "literal", "a", "b");
    named["name"] = Value::String(long(129));
    let mut commented = rule(ID_A, true, "request-body", "literal", "a", "b");
    commented["comment"] = Value::String(long(1025));
    let too_many: Vec<Value> = (0..257u32)
        .map(|n| {
            rule(
                &ulid::Ulid::from_parts(1, u128::from(n) + 1).to_string(),
                true,
                "request-body",
                "literal",
                "a",
                "b",
            )
        })
        .collect();

    let cases: Vec<(&str, &str, Vec<Value>)> = vec![
        ("too_many_rules", "rules", too_many),
        ("name_too_long", "name", vec![named]),
        ("comment_too_long", "comment", vec![commented]),
        (
            "pattern_too_long",
            "match.pattern",
            vec![rule(
                ID_A,
                true,
                "request-body",
                "literal",
                &long(4097),
                "b",
            )],
        ),
        (
            "replacement_too_long",
            "replace",
            vec![rule(
                ID_A,
                true,
                "request-body",
                "literal",
                "a",
                &long(64 * 1024 + 1),
            )],
        ),
        (
            "regex_invalid",
            "match.pattern",
            vec![rule(ID_A, true, "request-body", "regex", "a(", "b")],
        ),
        (
            "regex_too_big",
            "match.pattern",
            vec![rule(ID_A, true, "request-body", "regex", r"\w{100}", "b")],
        ),
        (
            "crlf_in_head_replacement",
            "replace",
            vec![rule(
                ID_A,
                true,
                "request-header",
                "literal",
                "a",
                "b\r\nX: y",
            )],
        ),
        (
            "empty_first_line",
            "replace",
            vec![rule(ID_A, true, "request-first-line", "literal", "a", "")],
        ),
        (
            "variables_not_supported",
            "replace",
            vec![rule(ID_A, true, "request-body", "literal", "a", "${token}")],
        ),
        (
            "bad_group_ref",
            "replace",
            vec![rule(ID_A, true, "request-body", "regex", "(a)", "$2")],
        ),
        (
            "unknown_target",
            "target",
            vec![rule(ID_A, true, "request-trailer", "literal", "a", "b")],
        ),
        (
            "duplicate_id",
            "id",
            vec![
                rule(ID_A, true, "request-body", "literal", "a", "b"),
                rule(ID_A, true, "request-body", "literal", "c", "d"),
            ],
        ),
    ];

    for (code, field, rules) in cases {
        let resp = put_rules(&app, &cookie, &doc(true, rules)).await;
        assert_eq!(resp.status, 422, "{code}: {}", resp.body_string());
        let v = resp.json();
        assert_eq!(v["error"]["code"], "rules_invalid", "{code}: {v}");
        let errors = v["error"]["errors"].as_array().expect("an errors list");
        let hit = errors
            .iter()
            .find(|e| e["code"] == code)
            .unwrap_or_else(|| panic!("{code} missing from {v}"));
        assert_eq!(hit["field"], field, "{code}: {v}");
        assert!(hit["message"].as_str().is_some_and(|m| !m.is_empty()));
        if code == "too_many_rules" {
            assert!(hit.get("rule_id").is_none(), "a set-level error: {v}");
        } else {
            assert_eq!(hit["rule_id"], ID_A, "{code}: {v}");
        }
    }
    // Nothing was stored or swapped.
    assert!(app
        .store
        .control()
        .unwrap()
        .setting_get("match_replace")
        .unwrap()
        .is_none());
    assert!(!app.state.rules.handle().load().enabled());
    assert!(!audit_log(&app).contains("\"rules.set\""));
}

#[tokio::test]
async fn bad_document_shapes_are_422() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let bodies = [
        json!({"format":"crosswire.match-replace","version":2,"enabled":true,"rules":[]}),
        json!({"format":"something-else","version":1,"rules":[]}),
        json!({"version":1,"rules":[{"id":"not-a-ulid","target":"request-body","match":{"type":"literal","pattern":"a"}}]}),
        json!({"enabled":true,"rules":[]}),
        json!([1, 2, 3]),
    ];
    for body in bodies {
        let resp = put_rules(&app, &cookie, &body).await;
        assert_eq!(resp.status, 422, "{body}: {}", resp.body_string());
        let v = resp.json();
        assert_eq!(v["error"]["code"], "rules_invalid", "{v}");
        assert_eq!(v["error"]["errors"][0]["code"], "document_invalid", "{v}");
    }
}

#[tokio::test]
async fn swap_is_atomic_on_error() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    assert_eq!(put_rules(&app, &cookie, &good_doc()).await.status, 200);
    let live = app.state.rules.handle().load();
    let stored = app
        .store
        .control()
        .unwrap()
        .setting_get("match_replace")
        .unwrap();

    // A document with one good rule and one bad one changes nothing.
    let bad = doc(
        false,
        vec![
            rule(ID_A, true, "request-body", "literal", "x", "y"),
            rule(ID_B, true, "request-body", "regex", "(", "z"),
        ],
    );
    let resp = put_rules(&app, &cookie, &bad).await;
    assert_eq!(resp.status, 422);

    assert_eq!(doc_part(&get_rules(&app, &cookie).await), good_doc());
    assert!(
        Arc::ptr_eq(&live, &app.state.rules.handle().load()),
        "the live set is untouched"
    );
    assert_eq!(
        app.store
            .control()
            .unwrap()
            .setting_get("match_replace")
            .unwrap(),
        stored,
        "the stored value is untouched"
    );
}

/// A PUT stores what the client sent after validation: a disabled rule with a
/// target this build does not know is kept verbatim.
#[tokio::test]
async fn disabled_unknown_target_round_trips() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let body = doc(
        true,
        vec![rule(ID_A, false, "request-trailer", "glob", "a*", "b")],
    );
    let resp = put_rules(&app, &cookie, &body).await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    assert_eq!(doc_part(&get_rules(&app, &cookie).await), body);
}

#[tokio::test]
async fn master_switch_is_persisted_and_audited() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let mut off = good_doc();
    off["enabled"] = Value::Bool(false);
    assert_eq!(put_rules(&app, &cookie, &off).await.status, 200);
    assert!(!app.state.rules.handle().load().enabled());

    let resp = app
        .send(
            "PUT",
            "/api/v1/rules/enabled",
            &admin(&cookie),
            Some(br#"{"enabled":true}"#),
        )
        .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());

    let v = get_rules(&app, &cookie).await;
    assert_eq!(v["enabled"], true);
    assert_eq!(v["rules"], good_doc()["rules"], "the rules are unchanged");
    let live = app.state.rules.handle().load();
    assert!(live.enabled());
    assert_eq!(live.rules().len(), 1);

    let stored: Value = serde_json::from_str(
        &app.store
            .control()
            .unwrap()
            .setting_get("match_replace")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stored["enabled"], true);

    let log = audit_log(&app);
    let row = log
        .lines()
        .find(|l| l.contains("\"rules.enabled\""))
        .expect("rules.enabled is audited");
    assert!(row.contains("enabled"), "{row}");
    assert!(!log.contains("X-Secret-Pattern"), "{log}");
}

#[tokio::test]
async fn swaps_send_a_rules_event_frame() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let mut ws = Ws::connect(app.addr, app.port, "/api/v1/events", &read(&cookie))
        .await
        .expect("the upgrade succeeds");
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(put_rules(&app, &cookie, &good_doc()).await.status, 200);
    let frame = ws.recv_text(DEADLINE).await.expect("a frame after the PUT");
    assert_eq!(
        serde_json::from_str::<Value>(&frame).unwrap(),
        json!({"type":"rules","version":1})
    );

    let resp = app
        .send(
            "PUT",
            "/api/v1/rules/enabled",
            &admin(&cookie),
            Some(br#"{"enabled":false}"#),
        )
        .await;
    assert_eq!(resp.status, 200);
    let frame = ws
        .recv_text(DEADLINE)
        .await
        .expect("a frame after the switch");
    assert_eq!(
        serde_json::from_str::<Value>(&frame).unwrap(),
        json!({"type":"rules","version":2})
    );

    // A refused PUT is not a swap: no frame.
    let bad = doc(
        true,
        vec![rule(ID_A, true, "request-body", "regex", "(", "")],
    );
    assert_eq!(put_rules(&app, &cookie, &bad).await.status, 422);
    assert!(
        ws.recv_text(Duration::from_millis(400)).await.is_none(),
        "no frame for a refused PUT"
    );
}

#[tokio::test]
async fn a_read_token_can_get_but_not_put() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let secret = app.make_token("reader", &["read"], &cookie).await;
    let auth = format!("Bearer {secret}");
    let get = app.get("/api/v1/rules", &[("Authorization", &auth)]).await;
    assert_eq!(get.status, 200);
    let body = serde_json::to_vec(&good_doc()).unwrap();
    for (path, body) in [
        ("/api/v1/rules", body.as_slice()),
        ("/api/v1/rules/enabled", br#"{"enabled":true}"#.as_slice()),
    ] {
        let resp = app
            .send(
                "PUT",
                path,
                &[
                    ("Authorization", &auth),
                    ("Content-Type", "application/json"),
                ],
                Some(body),
            )
            .await;
        assert_eq!(resp.status, 403, "{path}");
        assert_eq!(resp.json()["error"]["code"], "insufficient_scope");
    }
    assert!(!app.state.rules.handle().load().enabled());
}

/// A stored value that does not load starts with no rules and a
/// `load_error`; the master switch cannot overwrite the stored value, and a
/// full PUT (the reset) replaces it and clears the error.
#[tokio::test]
async fn corrupt_stored_value_reports_load_error() {
    let app = TestApp::with(Opts {
        match_replace: Some("{not json".to_owned()),
        ..Opts::default()
    })
    .await;
    let cookie = app.session_cookie().await;

    let v = get_rules(&app, &cookie).await;
    assert_eq!(v["rules"], json!([]));
    assert_eq!(v["enabled"], false);
    assert!(
        v["load_error"].as_str().is_some_and(|e| !e.is_empty()),
        "{v}"
    );

    let resp = app
        .send(
            "PUT",
            "/api/v1/rules/enabled",
            &admin(&cookie),
            Some(br#"{"enabled":true}"#),
        )
        .await;
    assert_eq!(resp.status, 409, "{}", resp.body_string());
    assert_eq!(resp.json()["error"]["code"], "rules_load_error");
    assert!(!app.state.rules.handle().load().enabled());

    assert_eq!(put_rules(&app, &cookie, &good_doc()).await.status, 200);
    let v = get_rules(&app, &cookie).await;
    assert!(v.get("load_error").is_none(), "{v}");
    assert_eq!(doc_part(&v), good_doc());
}

/// A stored value that parses and compiles is live from the start.
#[tokio::test]
async fn stored_value_loads_at_start() {
    let app = TestApp::with(Opts {
        match_replace: Some(good_doc().to_string()),
        ..Opts::default()
    })
    .await;
    let cookie = app.session_cookie().await;
    assert_eq!(doc_part(&get_rules(&app, &cookie).await), good_doc());
    let live = app.state.rules.handle().load();
    assert!(live.enabled());
    assert_eq!(live.rules().len(), 1);
}
