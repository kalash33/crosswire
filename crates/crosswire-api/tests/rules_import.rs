//! Match-and-replace import and export: `POST /rules/import` (forced
//! disabled, colliding ids regenerated, validated and compiled before the
//! swap, a 1 MiB body cap, append and replace) and `GET /rules/export` (an
//! attachment that imports back to the same set).

mod common;

use std::collections::HashSet;
use std::sync::Arc;

use common::{Opts, TestApp};
use serde_json::{json, Value};

const ID_A: &str = "01JD0000000000000000000001";
const ID_B: &str = "01JD0000000000000000000002";
const ID_C: &str = "01JD0000000000000000000003";
const ID_D: &str = "01JD0000000000000000000004";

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

async fn put_rules(app: &TestApp, cookie: &str, body: &Value) {
    let bytes = serde_json::to_vec(body).unwrap();
    let resp = app
        .send("PUT", "/api/v1/rules", &admin(cookie), Some(&bytes))
        .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
}

async fn import(app: &TestApp, cookie: &str, document: &Value, mode: &str) -> common::Resp {
    let body = serde_json::to_vec(&json!({ "document": document, "mode": mode })).unwrap();
    app.send("POST", "/api/v1/rules/import", &admin(cookie), Some(&body))
        .await
}

async fn get_rules(app: &TestApp, cookie: &str) -> Value {
    let resp = app.get("/api/v1/rules", &read(cookie)).await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    resp.json()
}

fn ids(v: &Value) -> Vec<String> {
    v["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect()
}

fn stored(app: &TestApp) -> Option<String> {
    app.store
        .control()
        .unwrap()
        .setting_get("match_replace")
        .unwrap()
}

fn audit_log(app: &TestApp) -> String {
    std::fs::read_to_string(app.store.dir().join("audit.jsonl")).unwrap_or_default()
}

#[tokio::test]
async fn import_forces_disabled() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let incoming = doc(
        true,
        vec![
            rule(
                ID_A,
                true,
                "request-header",
                "regex",
                "^X-Imp-Secret: .*$",
                "X-Imp: 1",
            ),
            rule(ID_B, true, "response-body", "literal", "imp-foo", "imp-bar"),
        ],
    );
    let resp = import(&app, &cookie, &incoming, "replace").await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    let v = resp.json();
    assert_eq!(v["imported"], 2);
    assert_eq!(v["skipped"], json!([]));

    let after = get_rules(&app, &cookie).await;
    assert_eq!(ids(&after), [ID_A, ID_B]);
    for r in after["rules"].as_array().unwrap() {
        assert_eq!(
            r["enabled"], false,
            "an imported rule arrives disabled: {r}"
        );
    }
    // The master switch is not the import's to turn on.
    assert_eq!(after["enabled"], false);
    // Nothing runs in the proxy.
    assert!(app.state.rules.handle().load().rules().is_empty());

    // Persisted, disabled.
    let stored: Value = serde_json::from_str(&stored(&app).expect("persisted")).unwrap();
    assert!(stored["rules"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["enabled"] == false));

    // Audited with counts only.
    let log = audit_log(&app);
    let row = log
        .lines()
        .find(|l| l.contains("\"rules.import\""))
        .expect("rules.import is audited");
    assert!(row.contains("2 imported"), "{row}");
    for secret in ["X-Imp-Secret", "X-Imp:", "imp-foo", "imp-bar"] {
        assert!(!log.contains(secret), "audit carries {secret}: {log}");
    }
}

#[tokio::test]
async fn import_regenerates_colliding_ids() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    put_rules(&app, &cookie, &good_doc()).await;

    // ID_A collides with the live set; the second ID_C collides with the
    // first one in the same document; ID_D is new.
    let incoming = doc(
        false,
        vec![
            rule(ID_A, true, "request-body", "literal", "a", "b"),
            rule(ID_C, false, "request-body", "literal", "c", "d"),
            rule(ID_C, false, "request-body", "literal", "e", "f"),
            rule(ID_D, false, "request-body", "literal", "g", "h"),
        ],
    );
    let resp = import(&app, &cookie, &incoming, "append").await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    assert_eq!(resp.json()["imported"], 4);

    let after = get_rules(&app, &cookie).await;
    let got = ids(&after);
    assert_eq!(got.len(), 6);
    // The live rules keep their ids, place and state.
    assert_eq!(got[0], ID_A);
    assert_eq!(got[1], ID_B);
    assert_eq!(after["rules"][0]["enabled"], true);
    assert_eq!(
        after["rules"][0]["match"]["pattern"],
        "^X-Secret-Pattern: .*$"
    );
    // Non-colliding ids are kept.
    assert_eq!(got[3], ID_C);
    assert_eq!(got[5], ID_D);
    // Colliding ones got fresh ULIDs, all distinct.
    for i in [2, 4] {
        assert!(ulid::Ulid::from_string(&got[i]).is_ok(), "{}", got[i]);
        assert!(![ID_A, ID_B, ID_C, ID_D].contains(&got[i].as_str()));
    }
    let unique: HashSet<&String> = got.iter().collect();
    assert_eq!(unique.len(), 6, "ids are unique: {got:?}");
    // Order and content within the import are kept.
    assert_eq!(after["rules"][2]["match"]["pattern"], "a");
    assert_eq!(after["rules"][4]["match"]["pattern"], "e");
}

#[tokio::test]
async fn import_over_1_mib_is_413() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    put_rules(&app, &cookie, &good_doc()).await;
    let before = stored(&app);

    // Unknown fields are ignored, so padding makes a valid document of any
    // size.
    let mut big = doc(
        false,
        vec![rule(ID_C, false, "request-body", "literal", "a", "b")],
    );
    big["padding"] = Value::String("x".repeat(1 << 20));
    let resp = import(&app, &cookie, &big, "replace").await;
    assert_eq!(resp.status, 413, "{}", resp.body_string());
    assert_eq!(ids(&get_rules(&app, &cookie).await), [ID_A, ID_B]);
    assert_eq!(stored(&app), before);

    // Just under the cap is accepted.
    big["padding"] = Value::String("x".repeat(900 * 1024));
    let resp = import(&app, &cookie, &big, "replace").await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    assert_eq!(ids(&get_rules(&app, &cookie).await), [ID_C]);
}

#[tokio::test]
async fn import_validates_before_swap() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    put_rules(&app, &cookie, &good_doc()).await;
    let live = app.state.rules.handle().load();
    let before_doc = get_rules(&app, &cookie).await;
    let before_stored = stored(&app);

    let unchanged = |app: &TestApp| {
        assert!(
            Arc::ptr_eq(&live, &app.state.rules.handle().load()),
            "the live set was not swapped"
        );
        assert_eq!(stored(app), before_stored, "nothing was persisted");
    };

    // A rule that does not validate: the whole import is refused, even
    // though the rule would arrive disabled.
    let bad = doc(
        false,
        vec![
            rule(ID_C, false, "request-body", "literal", "a", "b"),
            rule(ID_D, true, "request-body", "regex", "(", "b"),
        ],
    );
    let resp = import(&app, &cookie, &bad, "replace").await;
    assert_eq!(resp.status, 422, "{}", resp.body_string());
    let v = resp.json();
    assert_eq!(v["error"]["code"], "rules_invalid");
    assert_eq!(v["error"]["errors"][0]["code"], "regex_invalid");
    assert_eq!(v["error"]["errors"][0]["rule_id"], ID_D);
    unchanged(&app);

    // Not a rules document.
    for document in [
        json!({ "something": "else" }),
        json!({ "format": "other", "version": 1 }),
        json!({ "version": 2, "rules": [] }),
        json!([1, 2, 3]),
    ] {
        let resp = import(&app, &cookie, &document, "append").await;
        assert_eq!(resp.status, 422, "{document}: {}", resp.body_string());
        let v = resp.json();
        assert_eq!(v["error"]["code"], "rules_invalid", "{v}");
        assert_eq!(v["error"]["errors"][0]["code"], "document_invalid", "{v}");
        unchanged(&app);
    }

    // Appending past the rule limit.
    let many: Vec<Value> = (0..255u32)
        .map(|n| {
            rule(
                &ulid::Ulid::from_parts(9, u128::from(n) + 1).to_string(),
                false,
                "request-body",
                "literal",
                "a",
                "b",
            )
        })
        .collect();
    let resp = import(&app, &cookie, &doc(false, many), "append").await;
    assert_eq!(resp.status, 422, "{}", resp.body_string());
    assert_eq!(resp.json()["error"]["errors"][0]["code"], "too_many_rules");
    unchanged(&app);

    // A mode that is neither.
    let resp = import(&app, &cookie, &good_doc(), "merge").await;
    assert_eq!(resp.status, 400, "{}", resp.body_string());
    assert_eq!(resp.json()["error"]["code"], "bad_mode");
    unchanged(&app);

    assert_eq!(get_rules(&app, &cookie).await, before_doc);
    assert!(
        !audit_log(&app).contains("\"rules.import\""),
        "a refused import is not audited as one"
    );
}

#[tokio::test]
async fn import_append_and_replace() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    put_rules(&app, &cookie, &good_doc()).await;

    // Append keeps the live rules (and their switches) and the master switch.
    let resp = import(
        &app,
        &cookie,
        &doc(
            false,
            vec![rule(ID_C, true, "request-body", "literal", "c", "d")],
        ),
        "append",
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    let after = get_rules(&app, &cookie).await;
    assert_eq!(ids(&after), [ID_A, ID_B, ID_C]);
    assert_eq!(after["enabled"], true);
    assert_eq!(after["rules"][0]["enabled"], true);
    assert_eq!(after["rules"][2]["enabled"], false);
    // The live set still runs rule A.
    let live = app.state.rules.handle().load();
    assert_eq!(live.rules().len(), 1);
    assert_eq!(live.rules()[0].id().to_string(), ID_A);

    // Replace drops the live rules and keeps the master switch.
    let resp = import(
        &app,
        &cookie,
        &doc(
            false,
            vec![rule(ID_D, true, "request-body", "literal", "e", "f")],
        ),
        "replace",
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    let after = get_rules(&app, &cookie).await;
    assert_eq!(ids(&after), [ID_D]);
    assert_eq!(after["enabled"], true);
    assert!(app.state.rules.handle().load().rules().is_empty());

    let log = audit_log(&app);
    assert_eq!(
        log.lines()
            .filter(|l| l.contains("\"rules.import\""))
            .count(),
        2
    );

    // With an unreadable stored value, append is refused (it would overwrite
    // the stored rules) and replace is allowed and clears the error.
    let broken = TestApp::with(Opts {
        match_replace: Some("not json".to_owned()),
        ..Opts::default()
    })
    .await;
    let cookie = broken.session_cookie().await;
    let one = doc(
        false,
        vec![rule(ID_C, false, "request-body", "literal", "c", "d")],
    );
    let resp = import(&broken, &cookie, &one, "append").await;
    assert_eq!(resp.status, 409, "{}", resp.body_string());
    assert_eq!(resp.json()["error"]["code"], "rules_load_error");
    assert_eq!(stored(&broken), None, "nothing was written");
    let resp = import(&broken, &cookie, &one, "replace").await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    let after = get_rules(&broken, &cookie).await;
    assert!(after.get("load_error").is_none(), "{after}");
    assert_eq!(ids(&after), [ID_C]);
}

#[tokio::test]
async fn export_headers_and_round_trip() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    put_rules(&app, &cookie, &good_doc()).await;

    // A read token is enough.
    let secret = app.make_token("reader", &["read"], &cookie).await;
    let auth = format!("Bearer {secret}");
    let resp = app
        .get("/api/v1/rules/export", &[("Authorization", &auth)])
        .await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    assert!(
        resp.header("content-type")
            .is_some_and(|v| v.starts_with("application/json")),
        "{:?}",
        resp.header("content-type")
    );
    assert_eq!(
        resp.header("content-disposition"),
        Some("attachment; filename=\"crosswire-rules.json\"")
    );
    let exported = resp.json();
    assert_eq!(exported, good_doc(), "the export is the stored document");

    // Audited with the count only.
    let log = audit_log(&app);
    let row = log
        .lines()
        .find(|l| l.contains("\"rules.export\""))
        .expect("rules.export is audited");
    assert!(row.contains("2 rules"), "{row}");
    assert!(!log.contains("X-Secret-Pattern"), "{log}");

    // The file imports back into another project as the same rules, disabled.
    let other = TestApp::new().await;
    let other_cookie = other.session_cookie().await;
    let resp = import(&other, &other_cookie, &exported, "replace").await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    let mut expected = good_doc();
    expected["enabled"] = json!(false);
    expected["rules"][0]["enabled"] = json!(false);
    let mut got = get_rules(&other, &other_cookie).await;
    if let Value::Object(map) = &mut got {
        map.remove("stats");
    }
    assert_eq!(got, expected);

    // An unreadable stored value is not exported as an empty set.
    let broken = TestApp::with(Opts {
        match_replace: Some("not json".to_owned()),
        ..Opts::default()
    })
    .await;
    let cookie = broken.session_cookie().await;
    let resp = broken.get("/api/v1/rules/export", &read(&cookie)).await;
    assert_eq!(resp.status, 409, "{}", resp.body_string());
    assert_eq!(resp.json()["error"]["code"], "rules_load_error");
}

/// The hand-written Burp user-options fixture of `crosswire-rules`.
fn burp_fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../crosswire-rules/tests/fixtures/burp-user-options.json"
    ))
    .unwrap()
}

#[tokio::test]
async fn burp_mapping_table() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    put_rules(&app, &cookie, &good_doc()).await;

    let resp = import(&app, &cookie, &burp_fixture(), "append").await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    assert_eq!(resp.json()["imported"], 7);

    let after = get_rules(&app, &cookie).await;
    let rules = after["rules"].as_array().unwrap();
    assert_eq!(rules.len(), 9);
    // The live rules are kept, and still run.
    assert_eq!(ids(&after)[..2], [ID_A, ID_B]);
    assert_eq!(app.state.rules.handle().load().rules().len(), 1);
    let expect = [
        (
            "request-header",
            "regex",
            "^User-Agent: .*$",
            "User-Agent: crosswire-test",
        ),
        ("request-header", "literal", "", "X-Added: 1"),
        ("response-body", "literal", "price=", "price=$$5"),
        (
            "response-header",
            "regex",
            r"^Server: (\w+)/.*$",
            r"Server: $1 $$ \x",
        ),
        ("request-first-line", "regex", "HTTP/2", "HTTP/1.1"),
        ("response-first-line", "literal", "403 Forbidden", "200 OK"),
        ("request-body", "literal", "token=old", "token=new"),
    ];
    for (r, (target, kind, pattern, replace)) in rules[2..].iter().zip(expect) {
        assert_eq!(r["target"], target, "{r}");
        assert_eq!(r["match"]["type"], kind, "{r}");
        assert_eq!(r["match"]["pattern"], pattern, "{r}");
        assert_eq!(r["match"]["case_insensitive"], false, "{r}");
        assert_eq!(r["replace"], replace, "{r}");
        assert_eq!(r["enabled"], false, "a Burp rule arrives disabled: {r}");
        assert_eq!(r["applies_to"], "in-scope", "{r}");
        assert!(ulid::Ulid::from_string(r["id"].as_str().unwrap()).is_ok());
    }
    assert_eq!(rules[2]["name"], "Swap the user agent");
    assert_eq!(rules[2]["comment"], "Swap the user agent");
    assert_eq!(rules[3]["name"], "Burp rule 2");

    // Audited with counts only.
    let log = audit_log(&app);
    let row = log
        .lines()
        .find(|l| l.contains("\"rules.import\""))
        .expect("rules.import is audited");
    assert!(row.contains("7 imported, 5 skipped"), "{row}");
    for secret in ["User-Agent", "token=old", "Swap the user agent"] {
        assert!(!log.contains(secret), "audit carries {secret}: {log}");
    }
}

#[tokio::test]
async fn burp_unsupported_types_skipped() {
    let app = TestApp::new().await;
    let cookie = app.session_cookie().await;
    let resp = import(&app, &cookie, &burp_fixture(), "replace").await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    assert_eq!(
        resp.json()["skipped"],
        json!([
            { "index": 7, "reason": "unsupported rule type request_param_name" },
            { "index": 8, "reason": "unsupported rule type request_param_value" },
            { "index": 9, "reason": "regex_invalid (match.pattern)" },
            { "index": 10, "reason": "variables_not_supported (replace)" },
            { "index": 11, "reason": "no rule_type" },
        ])
    );

    // A Burp file with nothing usable imports nothing, and replace empties
    // the set.
    let none = json!({ "proxy": { "match_replace_rules": [
        { "rule_type": "request_param_name", "string_match": "a" },
    ] } });
    let resp = import(&app, &cookie, &none, "replace").await;
    assert_eq!(resp.status, 200, "{}", resp.body_string());
    let v = resp.json();
    assert_eq!(v["imported"], 0);
    assert_eq!(v["skipped"][0]["index"], 0);
    assert_eq!(ids(&get_rules(&app, &cookie).await), Vec::<String>::new());
}
