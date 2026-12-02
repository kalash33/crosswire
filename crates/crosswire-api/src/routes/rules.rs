//! Match-and-replace rule routes: read the rule set with its counters,
//! replace it, and flip the master switch (spec §5.1).
//!
//! A new set is parsed, validated and compiled **before** anything changes,
//! then swapped into the proxy's live [`RulesHandle`], recorded as the
//! source document `GET` returns, announced on the event stream and
//! persisted under the `match_replace` setting, in that order (the
//! `put_scope` pattern). A set that does not compile changes nothing.
//!
//! Rule patterns, replacements and validation messages (which can quote a
//! pattern) are returned to the caller only: they are never logged, and the
//! audit rows carry the rule count alone.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use axum::extract::State;
use axum::Extension;
use crosswire_proxy::RulesHandle;
use crosswire_rules::{
    document_to_string, parse_document, AppliesTo, Compiled, DocumentError, RuleError, RuleLimits,
    RuleSet, StatsSnapshot, DOCUMENT_FORMAT, DOCUMENT_VERSION,
};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Mutex};
use utoipa::ToSchema;

use crate::app::AppState;
use crate::auth::{AuthCtx, Scope as Cap};
use crate::error::{ApiError, ApiResult};
use crate::extract::Json;
use crate::routes::scope::EnabledBody;

/// The settings key the rule set is persisted under (the v1 rules document).
pub const SETTING_MATCH_REPLACE: &str = "match_replace";

/// The live match-and-replace state shared by the rules routes, the event
/// stream and the proxy.
///
/// It holds the proxy's [`RulesHandle`] (the compiled set every exchange
/// reads), the source document `GET /rules` returns, the stored value's load
/// error (if any), and a version counter that advances on every swap and
/// drives the `{"type":"rules","version":N}` event frame.
#[derive(Debug)]
pub struct RulesState {
    handle: Arc<RulesHandle>,
    current: RwLock<Current>,
    /// Serialises the mutating routes, so the compiled set, the source
    /// document and the stored value always come from the same request.
    writer: Mutex<()>,
    version: watch::Sender<u64>,
}

#[derive(Debug, Default)]
struct Current {
    doc: RuleSet,
    load_error: Option<String>,
}

impl Default for RulesState {
    fn default() -> RulesState {
        RulesState::from_parts(RulesHandle::empty(), RuleSet::default(), None)
    }
}

impl RulesState {
    fn from_parts(handle: RulesHandle, doc: RuleSet, load_error: Option<String>) -> RulesState {
        RulesState {
            handle: Arc::new(handle),
            current: RwLock::new(Current { doc, load_error }),
            writer: Mutex::new(()),
            version: watch::channel(0).0,
        }
    }

    /// Builds the state from the stored `match_replace` setting value, as
    /// `serve` reads it when it opens the project.
    ///
    /// Nothing stored gives an empty set with the master switch off. A value
    /// that does not parse (not JSON, another format, a newer version) or
    /// does not compile gives the same empty set plus a load error that
    /// `GET /rules` reports; the stored value itself is not touched, so
    /// nothing is lost until a `PUT /rules` replaces it. The warning logged
    /// then names neither the value nor the error text, since either can
    /// quote a rule.
    #[must_use]
    pub fn load(stored: Option<&str>) -> RulesState {
        let Some(raw) = stored else {
            return RulesState::default();
        };
        let error = match parse_document(raw.as_bytes()) {
            Ok(set) => match set.compile(&RuleLimits::default()) {
                Ok(compiled) => {
                    return RulesState::from_parts(RulesHandle::new(compiled), set, None);
                }
                Err(errors) => {
                    tracing::warn!(
                        errors = errors.len(),
                        "the stored match-and-replace rules did not compile; starting with no rules"
                    );
                    let list: Vec<String> = errors.iter().map(ToString::to_string).collect();
                    format!("the stored rules did not compile: {}", list.join("; "))
                }
            },
            Err(e) => {
                tracing::warn!(
                    "the stored match-and-replace rules did not parse; starting with no rules"
                );
                format!("the stored rules could not be read: {e}")
            }
        };
        RulesState::from_parts(RulesHandle::empty(), RuleSet::default(), Some(error))
    }

    /// The compiled set the proxy reads (pass it as `ProxyDeps::rules`).
    #[must_use]
    pub fn handle(&self) -> Arc<RulesHandle> {
        Arc::clone(&self.handle)
    }

    /// Why the stored value did not load at start, until a `PUT /rules`
    /// replaces it.
    #[must_use]
    pub fn load_error(&self) -> Option<String> {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .load_error
            .clone()
    }

    /// Watches the swap counter (it advances once per accepted change).
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    fn snapshot(&self) -> (RuleSet, Option<String>) {
        let current = self.current.read().unwrap_or_else(PoisonError::into_inner);
        (current.doc.clone(), current.load_error.clone())
    }

    /// Swaps in a compiled set and its source document, clears any load
    /// error and announces the change. The caller holds `writer`.
    fn swap(&self, doc: RuleSet, compiled: Compiled) {
        self.handle.store(compiled);
        {
            let mut current = self.current.write().unwrap_or_else(PoisonError::into_inner);
            current.doc = doc;
            current.load_error = None;
        }
        self.version.send_modify(|v| *v = v.wrapping_add(1));
    }
}

/// A rules document (spec §4.2): the `PUT /rules` body, the document part of
/// `GET /rules`, and the project's `match_replace` setting.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RulesDocDto {
    /// `crosswire.match-replace`; may be omitted on the way in.
    #[serde(default)]
    pub format: Option<String>,
    /// The document version; only `1` is accepted.
    pub version: u64,
    /// The master switch (default `false`).
    #[serde(default)]
    pub enabled: bool,
    /// The rules, in application order.
    #[serde(default)]
    pub rules: Vec<RuleDto>,
}

/// One match-and-replace rule.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RuleDto {
    /// A ULID, stable across edits; recorded changes name it.
    pub id: String,
    /// Display name, at most 128 bytes (default empty).
    #[serde(default)]
    pub name: String,
    /// Whether the rule runs (default `false`).
    #[serde(default)]
    pub enabled: bool,
    /// `request-first-line`, `request-header`, `request-body`,
    /// `response-first-line`, `response-header` or `response-body`. Another
    /// code is kept but the rule must stay disabled.
    pub target: String,
    /// What the rule looks for.
    #[serde(rename = "match")]
    pub matcher: RuleMatchDto,
    /// The replacement template (`$$`, `$N`, `${N}`; default empty).
    #[serde(default)]
    pub replace: String,
    /// `in-scope` (default) or `all`.
    #[serde(default = "in_scope")]
    pub applies_to: String,
    /// A free-form note, at most 1 KiB (default empty).
    #[serde(default)]
    pub comment: String,
}

fn in_scope() -> String {
    "in-scope".to_owned()
}

/// The `match` part of a rule.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RuleMatchDto {
    /// `literal` or `regex`. Another code is kept but the rule must stay
    /// disabled.
    #[serde(rename = "type")]
    pub kind: String,
    /// The literal text or the regex pattern (at most 4 KiB).
    #[serde(default)]
    pub pattern: String,
    /// Match without case (default `false`).
    #[serde(default)]
    pub case_insensitive: bool,
}

impl RulesDocDto {
    fn from_set(set: &RuleSet) -> RulesDocDto {
        RulesDocDto {
            format: Some(DOCUMENT_FORMAT.to_owned()),
            version: DOCUMENT_VERSION,
            enabled: set.enabled,
            rules: set
                .rules
                .iter()
                .map(|r| RuleDto {
                    id: r.id.to_string(),
                    name: r.name.clone(),
                    enabled: r.enabled,
                    target: r.target.code().to_owned(),
                    matcher: RuleMatchDto {
                        kind: r.matcher.kind().to_owned(),
                        pattern: r.matcher.pattern().to_owned(),
                        case_insensitive: r.matcher.case_insensitive(),
                    },
                    replace: r.replace.clone(),
                    applies_to: match r.applies_to {
                        AppliesTo::InScope => "in-scope",
                        AppliesTo::All => "all",
                    }
                    .to_owned(),
                    comment: r.comment.clone(),
                })
                .collect(),
        }
    }
}

/// One rule's counters since the set was last compiled (spec §4.4).
#[derive(Debug, Serialize)]
struct RuleStatsDto {
    hits: u64,
    messages: u64,
    failed: u64,
    capped: u64,
    skipped: SkippedDto,
}

#[derive(Debug, Serialize)]
struct SkippedDto {
    too_large: u64,
    encoded: u64,
    streaming: u64,
    expect_continue: u64,
    budget: u64,
}

impl From<StatsSnapshot> for RuleStatsDto {
    fn from(s: StatsSnapshot) -> RuleStatsDto {
        RuleStatsDto {
            hits: s.hits,
            messages: s.messages,
            failed: s.failed,
            capped: s.capped,
            skipped: SkippedDto {
                too_large: s.skipped.too_large,
                encoded: s.skipped.encoded,
                streaming: s.skipped.streaming,
                expect_continue: s.skipped.expect_continue,
                budget: s.skipped.budget,
            },
        }
    }
}

/// The `GET /rules` body: the document, the counters of every enabled rule
/// keyed by id, and the stored value's load error when there is one.
#[derive(Debug, Serialize)]
struct RulesView {
    #[serde(flatten)]
    doc: RulesDocDto,
    stats: BTreeMap<String, RuleStatsDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    load_error: Option<String>,
}

/// Returns the rule set, the per-rule counters (enabled rules only; they
/// restart at zero whenever the set is recompiled) and `load_error` when the
/// stored value could not be loaded at start.
#[utoipa::path(
    get,
    path = "/api/v1/rules",
    responses((status = 200, description = "The rules document plus `stats` (counters per enabled rule id) and, when the stored value did not load, `load_error`"))
)]
pub async fn get_rules(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
) -> ApiResult<Json<serde_json::Value>> {
    ctx.scopes.require(Cap::Read)?;
    let (doc, load_error) = state.rules.snapshot();
    let compiled = state.rules.handle.load();
    let stats = compiled
        .rules()
        .iter()
        .map(|r| (r.id().to_string(), RuleStatsDto::from(r.stats().snapshot())))
        .collect();
    let view = RulesView {
        doc: RulesDocDto::from_set(&doc),
        stats,
        load_error,
    };
    let value = serde_json::to_value(&view)
        .map_err(|e| ApiError::internal(format!("serializing the rules: {e}")))?;
    Ok(Json(value))
}

/// Replaces the rule set (and its master switch). The document is validated
/// and compiled first; any problem is `422 rules_invalid` with every error
/// listed in `error.errors`, and leaves the live set, the stored value and
/// the event stream untouched.
#[utoipa::path(
    put,
    path = "/api/v1/rules",
    request_body = RulesDocDto,
    responses(
        (status = 200, description = "The rules were replaced"),
        (status = 422, description = "`rules_invalid`: the document is malformed or a rule does not validate; `error.errors` lists `{rule_id?, field, code, message}`")
    )
)]
pub async fn put_rules(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
    Json(value): Json<serde_json::Value>,
) -> ApiResult<StatusCode> {
    ctx.scopes.require(Cap::Admin)?;
    let set = parse_put(&value)?;
    let rules = &state.rules;
    let _writer = rules.writer.lock().await;
    let compiled = compile(&set).await?;
    commit(&state, &ctx, set, compiled, "rules.set");
    Ok(StatusCode::OK)
}

/// Turns the master switch on or off, keeping the rules. Refused with
/// `409 rules_load_error` while the stored value could not be loaded, so the
/// switch cannot overwrite rules that are only unreadable.
#[utoipa::path(
    put,
    path = "/api/v1/rules/enabled",
    responses(
        (status = 200, description = "The master switch was changed"),
        (status = 409, description = "`rules_load_error`: the stored rules did not load; replace them with `PUT /rules` first")
    )
)]
pub async fn put_rules_enabled(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
    Json(body): Json<EnabledBody>,
) -> ApiResult<StatusCode> {
    ctx.scopes.require(Cap::Admin)?;
    let rules = &state.rules;
    let _writer = rules.writer.lock().await;
    let (mut set, load_error) = rules.snapshot();
    if load_error.is_some() {
        return Err(ApiError::conflict(
            "rules_load_error",
            "the stored rules did not load; replace them with PUT /api/v1/rules first",
        ));
    }
    set.enabled = body.enabled;
    let compiled = compile(&set).await?;
    commit(&state, &ctx, set, compiled, "rules.enabled");
    Ok(StatusCode::OK)
}

/// Parses a `PUT /rules` body. The document reader loads a rule with an
/// unknown `target` or `match.type` disabled (right for a stored value); a
/// client that asked for such a rule enabled gets it back enabled here, so
/// validation refuses it with `unknown_target` instead of silently storing
/// something else.
fn parse_put(value: &serde_json::Value) -> ApiResult<RuleSet> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| ApiError::internal(format!("re-encoding the body: {e}")))?;
    let mut set = parse_document(&bytes).map_err(document_error)?;
    for (i, rule) in set.rules.iter_mut().enumerate() {
        if rule.unsupported().is_some() && value["rules"][i]["enabled"].as_bool() == Some(true) {
            rule.enabled = true;
        }
    }
    Ok(set)
}

/// Validates and compiles a set off the reactor (up to 256 regexes).
async fn compile(set: &RuleSet) -> ApiResult<Compiled> {
    let set = set.clone();
    tokio::task::spawn_blocking(move || set.compile(&RuleLimits::default()))
        .await
        .map_err(|e| ApiError::internal(format!("compiling the rules: {e}")))?
        .map_err(rules_invalid)
}

/// Swaps, audits and persists an accepted set. The caller holds `writer`.
fn commit(state: &AppState, ctx: &AuthCtx, set: RuleSet, compiled: Compiled, action: &str) {
    let count = set.rules.len();
    let enabled = set.enabled;
    let serialized = document_to_string(&set);
    state.rules.swap(set, compiled);
    // Audit detail is the rule count (and the switch): never a rule's text.
    let result = if action == "rules.enabled" {
        format!(
            "{} ({count} rules)",
            if enabled { "enabled" } else { "disabled" }
        )
    } else {
        format!("ok ({count} rules)")
    };
    let _ = state.store.audit(&ctx.actor, action, "", &result);
    // Persist so a restart loads the same set (the server's `load_rules`
    // reads this setting at open).
    let persisted = state
        .control
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .setting_put(SETTING_MATCH_REPLACE, &serialized);
    if let Err(e) = persisted {
        tracing::warn!(key = SETTING_MATCH_REPLACE, error = %e, "rules applied but not persisted; they will revert on restart");
    }
}

fn rules_invalid(errors: Vec<RuleError>) -> ApiError {
    let list: Vec<serde_json::Value> = errors
        .iter()
        .map(|e| {
            let mut entry = serde_json::json!({
                "field": e.field,
                "code": e.code.as_str(),
                "message": e.message,
            });
            if let (Some(id), serde_json::Value::Object(map)) = (e.rule_id, &mut entry) {
                map.insert("rule_id".to_owned(), id.to_string().into());
            }
            entry
        })
        .collect();
    let message = match errors.len() {
        1 => "1 rule error".to_owned(),
        n => format!("{n} rule errors"),
    };
    ApiError::unprocessable(
        "rules_invalid",
        format!("the rules were not saved: {message}"),
    )
    .with_errors(serde_json::Value::Array(list))
}

fn document_error(e: DocumentError) -> ApiError {
    let field = match &e {
        DocumentError::Json(_) => "document",
        DocumentError::WrongFormat(_) => "format",
        DocumentError::UnsupportedVersion(_) => "version",
        DocumentError::BadId { .. } => "id",
    };
    ApiError::unprocessable(
        "rules_invalid",
        "the rules were not saved: not a valid rules document",
    )
    .with_errors(serde_json::json!([{
        "field": field,
        "code": "document_invalid",
        "message": e.to_string(),
    }]))
}
