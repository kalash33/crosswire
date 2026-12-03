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

// -- POST /rules/test (spec §5.2, D17) ---------------------------------------

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use bytes::Bytes;
use common::{request_message, response_message};
use crosswire_model::{Body, Exchange, ExchangeState, ScopeState};

const ID_C: &str = "01JD0000000000000000000003";

async fn post_test(app: &TestApp, cookie: &str, body: &Value) -> common::Resp {
    let bytes = serde_json::to_vec(body).unwrap();
    app.send("POST", "/api/v1/rules/test", &admin(cookie), Some(&bytes))
        .await
}

/// The decoded `output` of a rule-test result.
fn output(v: &Value) -> Vec<u8> {
    B64.decode(v["output"].as_str().expect("output is a string"))
        .expect("output is base64")
}

/// Submits an in-scope exchange with this request and response and waits
/// for it; returns its id.
async fn seed_exchange(app: &TestApp, req: (&[u8], Body), resp: (&[u8], Body)) -> String {
    let mut e = Exchange::new(request_message(req.0, req.1));
    e.set_response(response_message(resp.0, resp.1));
    e.set_scope_state(ScopeState::In);
    e.set_state(ExchangeState::Committed);
    let id = e.id().to_string();
    let before = app
        .store
        .list(&Default::default(), None, 1000)
        .unwrap()
        .items
        .len();
    app.submit(e);
    app.wait_count(before + 1).await;
    id
}

fn per_rule<'a>(v: &'a Value, id: &str) -> &'a Value {
    v["per_rule"]
        .as_array()
        .expect("per_rule is a list")
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no report for {id}: {v}"))
}

#[tokio::test]
async fn test_on_exchange_request_and_response() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let id = seed_exchange(
        &app,
        (
            b"GET /a HTTP/1.1\r\nHost: a.test\r\nX-Role: user\r\n\r\n",
            Body::None,
        ),
        (
            b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n",
            Body::inline(Bytes::from_static(b"hello world")),
        ),
    )
    .await;
    // A draft: one request-header rule and one response-body rule; the live
    // set stays empty.
    let draft = doc(
        false,
        vec![
            rule(
                ID_A,
                true,
                "request-header",
                "literal",
                "X-Role: user",
                "X-Role: admin",
            ),
            rule(
                ID_B,
                true,
                "response-body",
                "regex",
                "w(or)ld",
                "there, w${1}ld",
            ),
        ],
    );

    let resp = post_test(
        &app,
        &cookie,
        &json!({ "rules": draft, "source": { "exchange": id, "side": "request" } }),
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    let v = resp.json();
    assert_eq!(
        output(&v),
        b"GET /a HTTP/1.1\r\nHost: a.test\r\nX-Role: admin\r\n\r\n"
    );
    assert_eq!(v["truncated_input"], false);
    assert_eq!(v["changes_truncated"], false);
    assert!(v["elapsed_us"].is_u64(), "{v}");
    let changes = v["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1, "{v}");
    assert_eq!(
        changes[0]["reason"],
        json!({ "match-replace": { "rule": ID_A } })
    );
    assert_eq!(per_rule(&v, ID_A)["outcome"], "applied");
    assert_eq!(per_rule(&v, ID_A)["hits"], 1);
    // The response-body rule does not run on a request.
    assert!(v["per_rule"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["id"] != ID_B));

    let resp = post_test(
        &app,
        &cookie,
        &json!({ "rules": draft, "source": { "exchange": id, "side": "response" } }),
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    let v = resp.json();
    // The body is rewritten and its Content-Length fixed up.
    assert_eq!(
        output(&v),
        b"HTTP/1.1 200 OK\r\nContent-Length: 18\r\n\r\nhello there, world"
    );
    assert_eq!(per_rule(&v, ID_B)["outcome"], "applied");
    let reasons: Vec<&Value> = v["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| &c["reason"])
        .collect();
    assert_eq!(
        reasons,
        vec![
            &json!({ "match-replace": { "rule": ID_B } }),
            &json!("content-length")
        ],
        "{v}"
    );

    // An unknown exchange is 404; a malformed id is 400.
    let missing = post_test(
        &app,
        &cookie,
        &json!({ "rules": draft, "source": { "exchange": ID_C, "side": "request" } }),
    )
    .await;
    assert_eq!(missing.status, 404, "{}", missing.body_string());
}

#[tokio::test]
async fn test_previews_under_the_live_capture_cap() {
    // `serve --capture-cap 1024`: the relay's hold limit is
    // intercept_hold.min(capture_cap) = 1 KiB, so a 2 KiB body is not
    // rewritten. The preview must say the same, not use the defaults.
    let opts = Opts {
        proxy_limits: crosswire_proxy::ProxyLimits::builder()
            .capture_cap(1024)
            .build(),
        ..Opts::default()
    };
    let app = TestApp::with(opts).await;
    let cookie = app.session_cookie().await;
    let draft = doc(
        true,
        vec![rule(ID_B, true, "response-body", "literal", "x", "y")],
    );
    let mut raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2048\r\n\r\n".to_vec();
    raw.extend_from_slice(&[b'x'; 2048]);
    let resp = post_test(
        &app,
        &cookie,
        &json!({ "rules": draft, "source": { "raw": B64.encode(&raw), "kind": "response" } }),
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    let v = resp.json();
    assert_eq!(output(&v), raw, "the body passes through unchanged");
    assert_eq!(per_rule(&v, ID_B)["outcome"], "skipped");
    assert_eq!(per_rule(&v, ID_B)["detail"], "too-large");

    // Under the default limits (4 MiB) the same body is rewritten.
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let resp = post_test(
        &app,
        &cookie,
        &json!({ "rules": draft, "source": { "raw": B64.encode(&raw), "kind": "response" } }),
    )
    .await;
    assert_eq!(per_rule(&resp.json(), ID_B)["outcome"], "applied");
}

#[tokio::test]
async fn test_on_raw() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    // `rules` omitted: the live set runs (its master switch is on here).
    let live = doc(
        true,
        vec![rule(
            ID_A,
            true,
            "request-first-line",
            "literal",
            "/old",
            "/new",
        )],
    );
    let put = put_rules(&app, &cookie, &live).await;
    assert_eq!(put.status, 200, "{}", put.body_string());

    let raw = b"POST /old HTTP/1.1\r\nHost: a.test\r\nContent-Length: 3\r\n\r\nabc";
    let resp = post_test(
        &app,
        &cookie,
        &json!({ "source": { "raw": B64.encode(raw), "kind": "request" } }),
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    let v = resp.json();
    assert_eq!(
        output(&v),
        b"POST /new HTTP/1.1\r\nHost: a.test\r\nContent-Length: 3\r\n\r\nabc"
    );
    assert_eq!(per_rule(&v, ID_A)["outcome"], "applied");
    assert_eq!(v["truncated_input"], false);

    // A raw response answers `method` (HEAD: no body to rewrite).
    let draft = doc(
        true,
        vec![rule(ID_B, true, "response-body", "literal", "x", "y")],
    );
    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx";
    let resp = post_test(
        &app,
        &cookie,
        &json!({ "rules": draft, "source": { "raw": B64.encode(raw), "kind": "response" } }),
    )
    .await;
    assert_eq!(
        output(&resp.json()),
        b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\ny"
    );
    let resp = post_test(
        &app,
        &cookie,
        &json!({ "rules": draft, "source": { "raw": B64.encode(&raw[..raw.len() - 1]), "kind": "response", "method": "HEAD" } }),
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    assert!(resp.json()["changes"].as_array().unwrap().is_empty());

    // A chunked response is rewritten as one chunk, trailers kept.
    let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n1\r\nx\r\n0\r\nT: 1\r\n\r\n";
    let resp = post_test(
        &app,
        &cookie,
        &json!({ "rules": draft, "source": { "raw": B64.encode(raw), "kind": "response" } }),
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    assert_eq!(
        output(&resp.json()),
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nyy\r\n0\r\nT: 1\r\n\r\n"
    );

    // Not HTTP: 422 bad_message. Not base64: 400.
    let resp = post_test(
        &app,
        &cookie,
        &json!({ "source": { "raw": B64.encode(b"not a message"), "kind": "request" } }),
    )
    .await;
    assert_eq!(resp.status, 422, "{}", resp.body_string());
    assert_eq!(resp.json()["error"]["code"], "bad_message");
    let resp = post_test(
        &app,
        &cookie,
        &json!({ "source": { "raw": "***", "kind": "request" } }),
    )
    .await;
    assert_eq!(resp.status, 400, "{}", resp.body_string());

    // The change list stops at 10,000 (two rules of 6,000 hits each); the
    // output is still complete.
    let mut many = b"POST / HTTP/1.1\r\nHost: a.test\r\nContent-Length: 12000\r\n\r\n".to_vec();
    many.extend(b"ab".repeat(6000));
    let draft = doc(
        true,
        vec![
            rule(ID_A, true, "request-body", "literal", "a", "c"),
            rule(ID_B, true, "request-body", "literal", "b", "d"),
        ],
    );
    let resp = post_test(
        &app,
        &cookie,
        &json!({ "rules": draft, "source": { "raw": B64.encode(&many), "kind": "request" } }),
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    let v = resp.json();
    assert_eq!(v["changes"].as_array().unwrap().len(), 10_000);
    assert_eq!(v["changes_truncated"], true);
    assert!(output(&v).ends_with(&b"cd".repeat(6000)));
    assert_eq!(per_rule(&v, ID_B)["hits"], 6000);

    // Raw input over 4 MiB is refused before anything runs.
    let mut big = b"POST / HTTP/1.1\r\nHost: a.test\r\nContent-Length: 4194304\r\n\r\n".to_vec();
    big.resize(big.len() + (4 << 20), b'a');
    let resp = post_test(
        &app,
        &cookie,
        &json!({ "source": { "raw": B64.encode(&big), "kind": "request" } }),
    )
    .await;
    assert_eq!(resp.status, 413, "{}", resp.body_string());
    assert_eq!(resp.json()["error"]["code"], "input_too_large");
}

#[tokio::test]
async fn test_blob_body_capped_4_mib() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let body = vec![b'a'; 5 << 20];
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-A: 1\r\n\r\n",
        body.len()
    );
    let id = seed_exchange(
        &app,
        (b"GET / HTTP/1.1\r\nHost: a.test\r\n\r\n", Body::None),
        (head.as_bytes(), Body::inline(Bytes::from(body))),
    )
    .await;
    // Over 16 KiB, so the store keeps it as a blob.
    let stored = app.store.get(id.parse().unwrap()).unwrap().unwrap();
    assert!(
        matches!(stored.response().unwrap().body(), Body::Blob { .. }),
        "the body is a blob"
    );
    let draft = doc(
        true,
        vec![
            rule(ID_A, true, "response-header", "literal", "X-A: 1", "X-A: 2"),
            rule(ID_B, true, "response-body", "literal", "a", "b"),
        ],
    );
    let resp = post_test(
        &app,
        &cookie,
        &json!({ "rules": draft, "source": { "exchange": id, "side": "response" } }),
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    let v = resp.json();
    assert_eq!(v["truncated_input"], true);
    // Head rules ran; the body (cut at 4 MiB) was left to the relay's
    // too-large rule and passed through.
    let out = output(&v);
    let new_head = head.replace("X-A: 1", "X-A: 2");
    assert!(out.starts_with(new_head.as_bytes()));
    assert_eq!(out.len(), new_head.len() + (4 << 20));
    assert_eq!(per_rule(&v, ID_A)["outcome"], "applied");
    assert_eq!(per_rule(&v, ID_B)["outcome"], "skipped");
    assert_eq!(per_rule(&v, ID_B)["detail"], "too-large");
}

#[tokio::test]
async fn test_draft_include_disabled() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let raw = B64.encode(b"GET /x HTTP/1.1\r\nHost: a.test\r\n\r\n");
    let draft = doc(
        true,
        vec![
            rule(ID_A, false, "request-first-line", "literal", "/x", "/y"),
            rule(ID_B, true, "request-header", "literal", "a.test", "b.test"),
        ],
    );
    let source = json!({ "raw": raw, "kind": "request" });

    // By default a disabled draft rule does not run.
    let v = post_test(&app, &cookie, &json!({ "rules": draft, "source": source }))
        .await
        .json();
    assert_eq!(output(&v), b"GET /x HTTP/1.1\r\nHost: b.test\r\n\r\n");
    assert!(v["per_rule"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["id"] != ID_A));

    // `include_disabled` runs it too.
    let v = post_test(
        &app,
        &cookie,
        &json!({ "rules": draft, "include_disabled": true, "source": source }),
    )
    .await
    .json();
    assert_eq!(output(&v), b"GET /y HTTP/1.1\r\nHost: b.test\r\n\r\n");
    assert_eq!(per_rule(&v, ID_A)["outcome"], "applied");

    // `only` narrows the run to the listed rules.
    let v = post_test(
        &app,
        &cookie,
        &json!({ "rules": draft, "include_disabled": true, "only": [ID_A], "source": source }),
    )
    .await
    .json();
    assert_eq!(output(&v), b"GET /y HTTP/1.1\r\nHost: a.test\r\n\r\n");
    assert_eq!(v["per_rule"].as_array().unwrap().len(), 1, "{v}");

    // The draft's master switch does not matter: a preview always runs.
    let mut off = draft.clone();
    off["enabled"] = json!(false);
    let v = post_test(&app, &cookie, &json!({ "rules": off, "source": source }))
        .await
        .json();
    assert_eq!(output(&v), b"GET /x HTTP/1.1\r\nHost: b.test\r\n\r\n");

    // A draft that does not validate is 422 rules_invalid, as on PUT.
    let bad = doc(
        true,
        vec![rule(ID_A, true, "request-body", "regex", "(", "")],
    );
    let resp = post_test(&app, &cookie, &json!({ "rules": bad, "source": source })).await;
    assert_eq!(resp.status, 422, "{}", resp.body_string());
    assert_eq!(resp.json()["error"]["code"], "rules_invalid");

    // A read token may run a preview (D17).
    let token = app.make_token("ro", &["read"], &cookie).await;
    let auth = format!("Bearer {token}");
    let bytes = serde_json::to_vec(&json!({ "rules": draft, "source": source })).unwrap();
    let resp = app
        .send(
            "POST",
            "/api/v1/rules/test",
            &[
                ("Authorization", auth.as_str()),
                ("Content-Type", "application/json"),
            ],
            Some(&bytes),
        )
        .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
}

#[tokio::test]
async fn test_sends_and_records_nothing() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let live = doc(
        true,
        vec![rule(
            ID_A,
            true,
            "request-header",
            "literal",
            "a.test",
            "b.test",
        )],
    );
    assert_eq!(put_rules(&app, &cookie, &live).await.status, 200);
    let id = seed_exchange(
        &app,
        (b"GET / HTTP/1.1\r\nHost: a.test\r\n\r\n", Body::None),
        (b"HTTP/1.1 204 No Content\r\n\r\n", Body::None),
    )
    .await;
    let audit_before = audit_log(&app);
    let listed = |app: &TestApp| {
        app.store
            .list(&Default::default(), None, 1000)
            .unwrap()
            .items
            .len()
    };
    let rows_before = listed(&app);

    for source in [
        json!({ "exchange": id, "side": "request" }),
        json!({ "raw": B64.encode(b"GET / HTTP/1.1\r\nHost: a.test\r\n\r\n"), "kind": "request" }),
    ] {
        let resp = post_test(&app, &cookie, &json!({ "source": source })).await;
        assert_eq!(resp.status, 200, "{}", resp.body_string());
        assert_eq!(per_rule(&resp.json(), ID_A)["outcome"], "applied");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Nothing recorded, nothing dialled, nothing audited, and the live
    // counters did not move.
    assert_eq!(listed(&app), rows_before);
    assert_eq!(app.transport.connect_count(), 0);
    assert_eq!(app.transport.dns_count(), 0);
    assert_eq!(audit_log(&app), audit_before);
    let stats = &get_rules(&app, &cookie).await["stats"][ID_A];
    assert_eq!(stats["hits"], 0, "{stats}");
    assert_eq!(stats["messages"], 0, "{stats}");
}

/// The preview runs on the blocking pool: on this single-threaded runtime
/// (the server shares it), a slow pass inline would hold every other
/// request until it finished.
#[tokio::test]
async fn test_endpoint_runs_off_reactor() {
    let app = Arc::new(TestApp::new().await);
    let cookie = app.session_cookie().await;
    // A counted repetition passes the compile limits but costs O(n·m) on a
    // matching body.
    let draft = doc(
        true,
        vec![rule(ID_A, true, "request-body", "regex", "a{2048}", "b")],
    );
    let mut raw = format!(
        "POST / HTTP/1.1\r\nHost: a.test\r\nContent-Length: {}\r\n\r\n",
        SLOW_BODY
    )
    .into_bytes();
    raw.resize(raw.len() + SLOW_BODY, b'a');
    let body = json!({ "rules": draft, "source": { "raw": B64.encode(&raw), "kind": "request" } });

    let (slow_app, slow_cookie) = (Arc::clone(&app), cookie.clone());
    let slow = tokio::spawn(async move {
        let resp = post_test(&slow_app, &slow_cookie, &body).await;
        (resp.status, tokio::time::Instant::now())
    });
    // Let the preview start, then ask for something cheap.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let health = app.get("/api/v1/health", &read(&cookie)).await;
    let health_done = tokio::time::Instant::now();
    assert_eq!(health.status, 200);
    let (status, slow_done) = slow.await.unwrap();
    assert_eq!(status, 200);
    assert!(
        health_done < slow_done,
        "a cheap request waited for the preview to finish"
    );
}

/// Request-body bytes for the off-reactor test: enough that the pass takes
/// well over the test's 200 ms head start, in a debug build.
const SLOW_BODY: usize = 6 << 10;
