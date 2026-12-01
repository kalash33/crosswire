//! The persisted v1 rules document (spec §4.2, format.md "Match-and-replace
//! rules document").

use crosswire_rules::{
    document_to_string, parse_document, AppliesTo, DocumentError, Matcher, Rule, RuleSet, Target,
};
use serde_json::{json, Value};
use ulid::Ulid;

const ID1: &str = "01JD0000000000000000000001";
const ID2: &str = "01JD0000000000000000000002";

fn rule(id: &str, target: Target, matcher: Matcher) -> Rule {
    Rule {
        id: Ulid::from_string(id).unwrap(),
        name: "n".to_owned(),
        enabled: true,
        target,
        matcher,
        replace: "r".to_owned(),
        applies_to: AppliesTo::All,
        comment: "c".to_owned(),
    }
}

#[test]
fn spec_example_parses() {
    let doc = json!({ "format": "crosswire.match-replace", "version": 1, "enabled": true,
      "rules": [ { "id": ID1, "name": "Strip CSP", "enabled": true,
                   "target": "response-header",
                   "match": { "type": "regex", "pattern": "^Content-Security-Policy:.*$", "case_insensitive": true },
                   "replace": "", "applies_to": "in-scope", "comment": "" } ] });
    let set = parse_document(doc.to_string().as_bytes()).expect("parses");
    assert!(set.enabled);
    assert_eq!(set.rules.len(), 1);
    let r = &set.rules[0];
    assert_eq!(r.id.to_string(), ID1);
    assert_eq!(r.name, "Strip CSP");
    assert!(r.enabled);
    assert_eq!(r.target, Target::ResponseHeader);
    assert_eq!(
        r.matcher,
        Matcher::Regex {
            pattern: "^Content-Security-Policy:.*$".to_owned(),
            case_insensitive: true
        }
    );
    assert_eq!(r.replace, "");
    assert_eq!(r.applies_to, AppliesTo::InScope);
}

#[test]
fn round_trip() {
    let set = RuleSet {
        enabled: true,
        rules: vec![
            rule(
                ID1,
                Target::RequestHeader,
                Matcher::Literal {
                    text: "User-Agent: x".to_owned(),
                    case_insensitive: true,
                },
            ),
            rule(
                ID2,
                Target::ResponseBody,
                Matcher::Regex {
                    pattern: "a(b)c".to_owned(),
                    case_insensitive: false,
                },
            ),
        ],
    };
    let text = document_to_string(&set);
    assert_eq!(parse_document(text.as_bytes()).unwrap(), set);

    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["format"], "crosswire.match-replace");
    assert_eq!(v["version"], 1);
    assert_eq!(v["rules"][0]["target"], "request-header");
    assert_eq!(v["rules"][0]["match"]["type"], "literal");
    assert_eq!(v["rules"][0]["match"]["pattern"], "User-Agent: x");
    assert_eq!(v["rules"][0]["applies_to"], "all");
    assert_eq!(v["rules"][1]["match"]["type"], "regex");
}

#[test]
fn unknown_fields_are_ignored() {
    let doc = json!({ "format": "crosswire.match-replace", "version": 1, "enabled": false,
        "future": 1,
        "rules": [ { "id": ID1, "target": "request-body", "enabled": true, "future": [1],
                     "match": { "type": "literal", "pattern": "x", "future": true } } ] });
    let set = parse_document(doc.to_string().as_bytes()).unwrap();
    assert_eq!(set.rules.len(), 1);
    assert_eq!(set.rules[0].target, Target::RequestBody);
    assert!(set.rules[0].enabled);
    assert_eq!(set.rules[0].applies_to, AppliesTo::InScope);
}

#[test]
fn unknown_target_loads_disabled() {
    let doc = json!({ "format": "crosswire.match-replace", "version": 1, "enabled": true,
        "rules": [
          { "id": ID1, "enabled": true, "target": "websocket-frame",
            "match": { "type": "literal", "pattern": "x" } },
          { "id": ID2, "enabled": true, "target": "request-body",
            "match": { "type": "glob", "pattern": "*" } } ] });
    let set = parse_document(doc.to_string().as_bytes()).expect("the document still loads");
    assert_eq!(set.rules.len(), 2);

    assert!(!set.rules[0].enabled);
    assert_eq!(
        set.rules[0].target,
        Target::Unsupported("websocket-frame".to_owned())
    );
    assert_eq!(set.rules[0].unsupported(), Some("target"));

    assert!(!set.rules[1].enabled);
    assert_eq!(set.rules[1].unsupported(), Some("match.type"));

    // Kept verbatim on the way back out.
    let v: Value = serde_json::from_str(&document_to_string(&set)).unwrap();
    assert_eq!(v["rules"][0]["target"], "websocket-frame");
    assert_eq!(v["rules"][1]["match"]["type"], "glob");
    assert_eq!(v["rules"][1]["match"]["pattern"], "*");
}

#[test]
fn version_2_refused() {
    let doc = json!({ "format": "crosswire.match-replace", "version": 2, "enabled": true,
        "rules": [ { "shape": "different" } ] });
    assert_eq!(
        parse_document(doc.to_string().as_bytes()),
        Err(DocumentError::UnsupportedVersion(2))
    );
}

#[test]
fn version_0_and_missing_version_refused() {
    let doc = json!({ "format": "crosswire.match-replace", "version": 0, "rules": [] });
    assert_eq!(
        parse_document(doc.to_string().as_bytes()),
        Err(DocumentError::UnsupportedVersion(0))
    );
    let doc = json!({ "format": "crosswire.match-replace", "rules": [] });
    assert!(matches!(
        parse_document(doc.to_string().as_bytes()),
        Err(DocumentError::Json(_))
    ));
}

#[test]
fn wrong_format_refused() {
    let doc = json!({ "format": "burp.options", "version": 1, "rules": [] });
    assert_eq!(
        parse_document(doc.to_string().as_bytes()),
        Err(DocumentError::WrongFormat("burp.options".to_owned()))
    );
}

#[test]
fn bad_id_refused() {
    let doc = json!({ "format": "crosswire.match-replace", "version": 1,
        "rules": [ { "id": "nope", "target": "request-body", "match": { "type": "literal", "pattern": "x" } } ] });
    assert!(matches!(
        parse_document(doc.to_string().as_bytes()),
        Err(DocumentError::BadId { index: 0, .. })
    ));
}

#[test]
fn malformed_json_refused() {
    assert!(matches!(
        parse_document(b"{not json"),
        Err(DocumentError::Json(_))
    ));
}
