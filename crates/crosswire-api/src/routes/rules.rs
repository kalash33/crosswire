//! Match-and-replace rule routes: read the rule set with its counters,
//! replace it, flip the master switch, import and export it (spec §5.1), and
//! preview a set on one message (`POST /rules/test`, spec §5.2).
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

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Instant;

use axum::extract::State;
use axum::response::IntoResponse;
use axum::Extension;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use crosswire_model::{Body, Head, ScopeState, StartLineSpans};
use crosswire_proxy::{ProxyLimits, RulesHandle};
use crosswire_rules::{
    document_to_string, from_burp, parse_document, AppliesTo, Compiled, DocumentError,
    PreviewInput, RuleError, RuleLimits, RuleOutcome, RuleSet, Side, SkipReason, StatsSnapshot,
    DOCUMENT_FORMAT, DOCUMENT_VERSION,
};
use crosswire_store::{BodySide, Store};
use http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use http::{HeaderValue, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Mutex, Semaphore};
use ulid::Ulid;
use utoipa::ToSchema;

use crate::app::AppState;
use crate::auth::{AuthCtx, Scope as Cap};
use crate::error::{ApiError, ApiResult};
use crate::extract::Json;
use crate::routes::parse_ulid;
use crate::routes::repeater::ChangeDto;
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
    /// Bounds the rule-test previews running at once (each may compile up
    /// to 256 regexes and hold several copies of a 4 MiB message).
    previews: Semaphore,
    /// The proxy's limits (`serve`'s `--capture-cap` included): a preview
    /// runs under the relay's hold limit and parse limits, not defaults.
    limits: ProxyLimits,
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
            previews: Semaphore::new(TEST_CONCURRENCY),
            limits: ProxyLimits::default(),
            version: watch::channel(0).0,
        }
    }

    /// Sets the proxy limits the rule-test preview runs under (by default
    /// [`ProxyLimits::default`]). `serve` passes the proxy's own, so a
    /// `--capture-cap` below the hold limit is the preview's limit too.
    #[must_use]
    pub fn with_proxy_limits(mut self, limits: ProxyLimits) -> RulesState {
        self.limits = limits;
        self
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
    // Under the writer lock, so the document and the counters come from the
    // same set even while a PUT is swapping.
    let (doc, load_error, compiled) = {
        let _writer = state.rules.writer.lock().await;
        let (doc, load_error) = state.rules.snapshot();
        (doc, load_error, state.rules.handle.load())
    };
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
    let detail = format!("ok ({} rules)", set.rules.len());
    commit(&state, &ctx, set, compiled, "rules.set", &detail);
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
    let detail = format!(
        "{} ({} rules)",
        if set.enabled { "enabled" } else { "disabled" },
        set.rules.len()
    );
    commit(&state, &ctx, set, compiled, "rules.enabled", &detail);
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
/// `detail` is the audit result: counts and the switch only, never a rule's
/// text.
fn commit(
    state: &AppState,
    ctx: &AuthCtx,
    set: RuleSet,
    compiled: Compiled,
    action: &str,
    detail: &str,
) {
    let serialized = document_to_string(&set);
    state.rules.swap(set, compiled);
    let _ = state.store.audit(&ctx.actor, action, "", detail);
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

// -- POST /rules/import, GET /rules/export (spec §5.1, D4) --------------------

/// The request-body limit of `POST /rules/import` (1 MiB); a larger body is
/// `413` before any of it is parsed.
pub const IMPORT_BODY_LIMIT: usize = 1 << 20;

/// The `POST /rules/import` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RulesImportBody {
    /// A rules document (the `GET /rules/export` file), or a Burp Suite
    /// user- or project-options JSON file, whose
    /// `proxy.match_replace_rules` are mapped onto native rules (detected by
    /// that shape).
    #[schema(value_type = Object)]
    pub document: serde_json::Value,
    /// `append` (after the current rules) or `replace` (instead of them).
    pub mode: String,
}

/// What an import did.
#[derive(Debug, Serialize, ToSchema)]
pub struct RulesImportResult {
    /// Rules added to the set (all disabled).
    pub imported: usize,
    /// Entries of the source that were not imported, and why.
    pub skipped: Vec<RulesImportSkip>,
}

/// One source entry an import left out.
#[derive(Debug, Serialize, ToSchema)]
pub struct RulesImportSkip {
    /// The entry's position in the source's rule list.
    pub index: usize,
    /// Why it was left out.
    pub reason: String,
}

/// The rules an import adds, before they meet the live set.
struct Incoming {
    rules: Vec<crosswire_rules::Rule>,
    skipped: Vec<RulesImportSkip>,
}

/// Reads an import's `document`: a Burp options file when it has that
/// shape, else a native rules document. Burp entries that cannot be mapped
/// are reported as skipped; a native document is all or nothing.
fn parse_import(document: &serde_json::Value) -> ApiResult<Incoming> {
    if let Some(burp) = from_burp(document, Ulid::generate, &RuleLimits::default()) {
        return Ok(Incoming {
            rules: burp.rules,
            skipped: burp
                .skipped
                .into_iter()
                .map(|s| RulesImportSkip {
                    index: s.index,
                    reason: s.reason,
                })
                .collect(),
        });
    }
    let bytes = serde_json::to_vec(document)
        .map_err(|e| ApiError::internal(format!("re-encoding the body: {e}")))?;
    let set = parse_document(&bytes).map_err(document_error)?;
    Ok(Incoming {
        rules: set.rules,
        skipped: Vec::new(),
    })
}

/// Imports rules into the set, from a rules document or from a Burp Suite
/// options file (its `proxy.match_replace_rules`; entries that cannot be
/// mapped are listed in `skipped`). Every imported rule arrives **disabled** and
/// the master switch is left as it is, so nothing an import brings runs
/// until the operator turns it on. An imported id that the kept rules or an
/// earlier imported rule already use is replaced by a fresh ULID. The
/// resulting set is validated and compiled before anything changes: a rule
/// that does not validate refuses the whole import (`422 rules_invalid`).
#[utoipa::path(
    post,
    path = "/api/v1/rules/import",
    request_body = RulesImportBody,
    responses(
        (status = 200, description = "The rules were imported, disabled", body = RulesImportResult),
        (status = 400, description = "`bad_mode`: mode is not `append` or `replace`"),
        (status = 409, description = "`rules_load_error`: the stored rules did not load; only `replace` may overwrite them"),
        (status = 413, description = "The body is over 1 MiB"),
        (status = 422, description = "`rules_invalid`: the document is not a rules document, or the resulting set does not validate; `error.errors` lists `{rule_id?, field, code, message}`")
    )
)]
pub async fn import_rules(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
    Json(body): Json<RulesImportBody>,
) -> ApiResult<Json<RulesImportResult>> {
    ctx.scopes.require(Cap::Admin)?;
    let replace = match body.mode.as_str() {
        "append" => false,
        "replace" => true,
        _ => {
            return Err(ApiError::bad_request(
                "bad_mode",
                "mode must be append or replace",
            ))
        }
    };
    let incoming = parse_import(&body.document)?;
    let rules = &state.rules;
    let _writer = rules.writer.lock().await;
    let (current, load_error) = rules.snapshot();
    if load_error.is_some() && !replace {
        return Err(ApiError::conflict(
            "rules_load_error",
            "the stored rules did not load; import with mode replace, or replace them with PUT /api/v1/rules first",
        ));
    }
    let mut set = if replace {
        RuleSet {
            enabled: current.enabled,
            rules: Vec::new(),
        }
    } else {
        current
    };
    let imported = incoming.rules.len();
    let mut used: HashSet<Ulid> = set.rules.iter().map(|r| r.id).collect();
    for mut rule in incoming.rules {
        rule.enabled = false;
        while !used.insert(rule.id) {
            rule.id = Ulid::generate();
        }
        set.rules.push(rule);
    }
    let compiled = compile(&set).await?;
    let detail = format!(
        "{} {imported} imported, {} skipped ({} rules)",
        if replace { "replace:" } else { "append:" },
        incoming.skipped.len(),
        set.rules.len()
    );
    commit(&state, &ctx, set, compiled, "rules.import", &detail);
    Ok(Json(RulesImportResult {
        imported,
        skipped: incoming.skipped,
    }))
}

/// Downloads the rule set as a rules document (the file `POST /rules/import`
/// reads), as an attachment named `crosswire-rules.json`. The export is the
/// operator's own rules, unredacted; it is audited with the rule count.
#[utoipa::path(
    get,
    path = "/api/v1/rules/export",
    responses(
        (status = 200, description = "The rules document, `Content-Disposition: attachment; filename=\"crosswire-rules.json\"`", content_type = "application/json"),
        (status = 409, description = "`rules_load_error`: the stored rules did not load, so there is nothing faithful to export")
    )
)]
pub async fn export_rules(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
) -> ApiResult<impl IntoResponse> {
    ctx.scopes.require(Cap::Read)?;
    let (doc, load_error) = {
        let _writer = state.rules.writer.lock().await;
        state.rules.snapshot()
    };
    if load_error.is_some() {
        return Err(ApiError::conflict(
            "rules_load_error",
            "the stored rules did not load; there is nothing to export",
        ));
    }
    let body = document_to_string(&doc);
    let _ = state.store.audit(
        &ctx.actor,
        "rules.export",
        "",
        &format!("ok ({} rules)", doc.rules.len()),
    );
    let mut headers = http::HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"crosswire-rules.json\""),
    );
    Ok((StatusCode::OK, headers, body))
}

// -- POST /rules/test (spec §5.2, D17) ---------------------------------------

/// The most message bytes a preview runs on: raw input over this is
/// refused, and a stored body is cut here (`truncated_input`). It equals the
/// relay's default hold limit, so a body the preview cuts is one the relay
/// would not rewrite either.
pub const TEST_INPUT_MAX: usize = 4 << 20;

/// The rule-test previews that run at once; later ones wait their turn.
const TEST_CONCURRENCY: usize = 2;

/// The most changes a preview returns (`changes_truncated` past it).
pub const TEST_MAX_CHANGES: usize = 10_000;

/// The request-body limit of `POST /rules/test`: 4 MiB of raw input in
/// base64 plus room for a draft rule set.
pub const TEST_BODY_LIMIT: usize = 8 << 20;

/// The `POST /rules/test` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RuleTestBody {
    /// An unsaved draft (a rules document); omitted, the live set runs.
    #[serde(default)]
    #[schema(value_type = Option<RulesDocDto>)]
    pub rules: Option<serde_json::Value>,
    /// Run only these rule ids (default: every enabled rule of the set).
    #[serde(default)]
    pub only: Option<Vec<String>>,
    /// Run disabled rules too (default `false`).
    #[serde(default)]
    pub include_disabled: bool,
    /// The message to run on.
    pub source: RuleTestSource,
    /// The scope verdict the rules see: `in`, `out`, `empty` or
    /// `host-mismatch` (default: the exchange's, or `in` for raw input).
    #[serde(default)]
    pub scope_state: Option<String>,
}

/// Where a preview's message comes from: a recorded exchange, or raw bytes.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum RuleTestSource {
    /// One side of a recorded exchange, as recorded (a request's recorded
    /// bytes are what went upstream). A stored body is read up to 4 MiB.
    Exchange {
        /// The exchange id.
        exchange: String,
        /// `request` or `response`.
        side: String,
    },
    /// A message given in full.
    Raw {
        /// The message bytes (head and body as framed), base64, at most
        /// 4 MiB decoded.
        raw: String,
        /// `request` or `response`.
        kind: String,
        /// For a response, the method of the request it answers (default
        /// `GET`; `HEAD` means no body).
        #[serde(default)]
        method: Option<String>,
    },
}

/// What a rule-test preview produced. Nothing was sent or recorded.
#[derive(Debug, Serialize, ToSchema)]
pub struct RuleTestResult {
    /// The message after every stage and fix-up (head and body as framed),
    /// base64.
    pub output: String,
    /// The changes, in application order: positions of every change (history keeps their bytes up to 1 MiB per message, then a diffs-truncated marker).
    pub changes: Vec<ChangeDto>,
    /// What each rule that ran did, head rules first.
    pub per_rule: Vec<RuleTestReport>,
    /// Time spent applying the rules, microseconds.
    pub elapsed_us: u64,
    /// The input is not the whole message: the stored body was over the
    /// 4 MiB test cap, or its capture was cut. Body rules were then
    /// reported `skipped` (`too-large`) and the body passed through.
    pub truncated_input: bool,
    /// `changes` stops at the first 10,000 changes; `output` and `per_rule`
    /// are still complete.
    pub changes_truncated: bool,
}

/// One rule's part in a preview.
#[derive(Debug, Serialize, ToSchema)]
pub struct RuleTestReport {
    /// The rule id.
    pub id: String,
    /// `applied`, `no-match`, `skipped`, `failed` or `capped`.
    pub outcome: String,
    /// Replacements made (`applied` only; else 0).
    pub hits: u32,
    /// For `skipped`, why (`too-large`, `encoded`, `streaming`,
    /// `expect-continue`, `budget`); for `failed`, what broke.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One message, ready to preview.
struct TestInput {
    message: Vec<u8>,
    side: Side,
    scope: ScopeState,
    method: Vec<u8>,
    cut: bool,
}

/// Runs a rule set (a draft, or the live one) on one message, exactly as
/// the relay would, and returns the result. It sends nothing, records
/// nothing and leaves the live counters alone (the set is compiled afresh
/// for the run). The work, including reading a stored body, runs on the
/// blocking pool. A read scope suffices (D17).
#[utoipa::path(
    post,
    path = "/api/v1/rules/test",
    request_body = RuleTestBody,
    responses(
        (status = 200, description = "The preview", body = RuleTestResult),
        (status = 400, description = "`bad_source`, `bad_scope_state` or `unknown_rule`: the request is malformed"),
        (status = 404, description = "`not_found` / `no_response`: no such exchange or side"),
        (status = 413, description = "`input_too_large`: raw input over 4 MiB"),
        (status = 422, description = "`rules_invalid`: the draft does not validate; `bad_message`: the input is not an HTTP/1 message")
    )
)]
pub async fn test_rules(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
    Json(body): Json<RuleTestBody>,
) -> ApiResult<Json<RuleTestResult>> {
    ctx.scopes.require(Cap::Read)?;
    let mut set = match &body.rules {
        Some(value) => parse_put(value)?,
        None => state.rules.snapshot().0,
    };
    narrow(&mut set, body.only.as_deref(), body.include_disabled)?;
    let scope = body.scope_state.as_deref().map(parse_scope).transpose()?;
    let store = Arc::clone(&state.store);
    let source = body.source;
    let _permit = state
        .rules
        .previews
        .acquire()
        .await
        .map_err(|e| ApiError::internal(format!("waiting to run the preview: {e}")))?;
    let limits = state.rules.limits.clone();
    tokio::task::spawn_blocking(move || run_test(&store, &limits, set, source, scope))
        .await
        .map_err(|e| ApiError::internal(format!("running the preview: {e}")))?
        .map(Json)
}

/// Keeps the rules a preview runs: those in `only` (when given), enabled
/// or, with `include_disabled`, every supported one. The master switch is
/// forced on: a preview always runs.
fn narrow(set: &mut RuleSet, only: Option<&[String]>, include_disabled: bool) -> ApiResult<()> {
    if let Some(only) = only {
        if only.len() > RuleLimits::default().max_rules {
            return Err(ApiError::bad_request(
                "unknown_rule",
                "`only` lists more ids than a set can hold",
            ));
        }
        let mut ids = Vec::with_capacity(only.len());
        for id in only {
            let id = parse_ulid(id)?;
            if !set.rules.iter().any(|r| r.id == id) {
                return Err(ApiError::bad_request(
                    "unknown_rule",
                    "`only` names a rule the set does not have",
                ));
            }
            ids.push(id);
        }
        set.rules.retain(|r| ids.contains(&r.id));
    }
    if include_disabled {
        for rule in &mut set.rules {
            if rule.unsupported().is_none() {
                rule.enabled = true;
            }
        }
    }
    set.enabled = true;
    Ok(())
}

fn parse_scope(s: &str) -> ApiResult<ScopeState> {
    match s {
        "in" => Ok(ScopeState::In),
        "out" => Ok(ScopeState::Out),
        "empty" => Ok(ScopeState::Empty),
        "host-mismatch" => Ok(ScopeState::HostMismatch),
        _ => Err(ApiError::bad_request(
            "bad_scope_state",
            "scope_state must be in, out, empty or host-mismatch",
        )),
    }
}

fn parse_side(s: &str) -> ApiResult<Side> {
    match s {
        "request" => Ok(Side::Request),
        "response" => Ok(Side::Response),
        _ => Err(ApiError::bad_request(
            "bad_source",
            "side and kind must be request or response",
        )),
    }
}

/// The blocking part of a preview: load the input, compile, apply.
fn run_test(
    store: &Store,
    limits: &ProxyLimits,
    set: RuleSet,
    source: RuleTestSource,
    scope: Option<ScopeState>,
) -> ApiResult<RuleTestResult> {
    let input = load_input(store, source, scope)?;
    let compiled = set.compile(&RuleLimits::default()).map_err(rules_invalid)?;
    let hold_limit = usize::try_from(limits.intercept_hold.min(limits.capture_cap))
        .unwrap_or(usize::MAX)
        .min(TEST_INPUT_MAX);
    let started = Instant::now();
    let preview = compiled
        .preview(
            &PreviewInput {
                message: &input.message,
                side: input.side,
                scope: input.scope,
                request_method: &input.method,
                body_cut: input.cut,
                hold_limit,
            },
            &limits.parse,
        )
        .map_err(|e| ApiError::unprocessable("bad_message", e.to_string()))?;
    let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    // The diff-budget marker says where recorded bytes would stop; the
    // preview lists positions only, so it is not a change to show.
    let mut listed = preview
        .changes
        .iter()
        .filter(|c| !crosswire_rules::is_diffs_truncated(c.reason()));
    let changes: Vec<ChangeDto> = listed
        .by_ref()
        .take(TEST_MAX_CHANGES)
        .map(ChangeDto::from)
        .collect();
    let changes_truncated = listed.next().is_some();
    Ok(RuleTestResult {
        output: B64.encode(&preview.output),
        changes,
        changes_truncated,
        per_rule: preview
            .per_rule
            .iter()
            .map(|r| {
                let (outcome, hits, detail) = match &r.outcome {
                    RuleOutcome::Applied { hits } => ("applied", *hits, None),
                    RuleOutcome::NoMatch => ("no-match", 0, None),
                    RuleOutcome::Skipped(why) => ("skipped", 0, Some(skip_code(*why).to_owned())),
                    RuleOutcome::Failed(m) => ("failed", 0, Some(m.clone())),
                    RuleOutcome::Capped => ("capped", 0, None),
                };
                RuleTestReport {
                    id: r.rule.to_string(),
                    outcome: outcome.to_owned(),
                    hits,
                    detail,
                }
            })
            .collect(),
        elapsed_us,
        truncated_input: input.cut,
    })
}

fn skip_code(why: SkipReason) -> &'static str {
    match why {
        SkipReason::TooLarge => "too-large",
        SkipReason::Encoded => "encoded",
        SkipReason::Streaming => "streaming",
        SkipReason::ExpectContinue => "expect-continue",
        SkipReason::Budget => "budget",
    }
}

/// Reads the message a preview runs on, bounded by [`TEST_INPUT_MAX`].
fn load_input(
    store: &Store,
    source: RuleTestSource,
    scope: Option<ScopeState>,
) -> ApiResult<TestInput> {
    match source {
        RuleTestSource::Raw { raw, kind, method } => {
            let side = parse_side(&kind)?;
            // Refuse before decoding: base64 of 4 MiB is 5,592,408 bytes.
            if raw.len() > TEST_INPUT_MAX.div_ceil(3) * 4 {
                return Err(too_large());
            }
            let message = B64
                .decode(raw.as_bytes())
                .map_err(|_| ApiError::bad_request("bad_source", "raw is not base64"))?;
            if message.len() > TEST_INPUT_MAX {
                return Err(too_large());
            }
            Ok(TestInput {
                message,
                side,
                scope: scope.unwrap_or(ScopeState::In),
                method: method.unwrap_or_else(|| "GET".to_owned()).into_bytes(),
                cut: false,
            })
        }
        RuleTestSource::Exchange { exchange, side } => {
            let side = parse_side(&side)?;
            let id = parse_ulid(&exchange)?;
            let ex = store
                .get(id)
                .map_err(|e| ApiError::internal(format!("get failed: {e}")))?
                .ok_or_else(|| ApiError::not_found("not_found", "no such exchange"))?;
            let method = head_bytes(ex.request().head())
                .and_then(|(bytes, spans)| match spans {
                    StartLineSpans::Request { method, .. } => {
                        bytes.get(method.range()).map(<[u8]>::to_vec)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| b"GET".to_vec());
            let (msg, body_side) = match side {
                Side::Request => (ex.request(), BodySide::Req),
                Side::Response => (
                    ex.response().ok_or_else(|| {
                        ApiError::not_found("no_response", "the exchange has no response")
                    })?,
                    BodySide::Resp,
                ),
            };
            let Some((head, _)) = head_bytes(msg.head()) else {
                return Err(ApiError::unprocessable(
                    "bad_message",
                    "the recorded message is not an HTTP/1 head",
                ));
            };
            let mut message = head.to_vec();
            let cut = match msg.body() {
                Body::None => false,
                Body::Inline {
                    bytes,
                    truncated_at,
                    capture_dropped,
                    ..
                } => {
                    let take = bytes.len().min(TEST_INPUT_MAX);
                    message.extend_from_slice(&bytes[..take]);
                    take < bytes.len() || truncated_at.is_some() || *capture_dropped
                }
                Body::Blob {
                    truncated_at,
                    capture_dropped,
                    ..
                } => {
                    let mut bytes = store
                        .get_body(id, body_side)
                        .map_err(|e| ApiError::internal(format!("body read failed: {e}")))?
                        .unwrap_or_default();
                    let over = bytes.len() > TEST_INPUT_MAX;
                    bytes.truncate(TEST_INPUT_MAX);
                    message.extend_from_slice(&bytes);
                    over || truncated_at.is_some() || *capture_dropped
                }
                _ => {
                    return Err(ApiError::unprocessable(
                        "bad_message",
                        "the recorded body is in a newer format",
                    ))
                }
            };
            Ok(TestInput {
                message,
                side,
                scope: scope.unwrap_or_else(|| ex.scope_state()),
                method,
                cut,
            })
        }
    }
}

/// The bytes and start-line spans of an HTTP/1 head.
fn head_bytes(head: &Head) -> Option<(&[u8], &StartLineSpans)> {
    match head {
        Head::Http1Raw { bytes, spans, .. } => Some((bytes.as_ref(), spans.start_line())),
        _ => None,
    }
}

fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "input_too_large",
        "the test input is over 4 MiB",
    )
}
