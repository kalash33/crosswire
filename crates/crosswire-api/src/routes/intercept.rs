//! Intercept routes: inspect and configure the hold queue (the rules persist
//! in the `intercept_rules` setting), and resolve held requests and
//! responses by forwarding (unchanged or edited), dropping, or releasing all.

use crate::extract::{Json, Path};
use axum::extract::State;
use axum::response::IntoResponse;
use axum::Extension;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use bytes::Bytes;
use crosswire_proxy::{
    EditedBytes, HeldKind, HeldSummary, Intercept, InterceptError, InterceptRules, OnTimeout,
    Overflow, ResponseOnTimeout,
};
use http::header::CONTENT_TYPE;
use http::StatusCode;
use serde::{Deserialize, Serialize};
use std::sync::PoisonError;
use utoipa::ToSchema;

use crate::app::AppState;
use crate::auth::{AuthCtx, Scope};
use crate::error::{ApiError, ApiResult};
use crate::routes::parse_ulid;

/// The settings key the intercept rules persist under, as [`RulesDto`] JSON.
/// `crosswire serve` reads the same key at startup.
const SETTING_INTERCEPT_RULES: &str = "intercept_rules";

/// The intercept rules, over the wire (and, as JSON, in the
/// `intercept_rules` setting).
///
/// The response fields are optional on the way in and take their defaults
/// when absent, so a 0.1.x client that sends only the request fields keeps
/// working.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RulesDto {
    /// Path extensions never held (without the dot).
    pub skip_extensions: Vec<String>,
    /// Skip out-of-scope requests and their responses.
    pub skip_out_of_scope: bool,
    /// `forward-newest` or `forward-oldest` on a full queue.
    pub overflow: String,
    /// `forward` or `respond-504` on a request hold timeout.
    pub on_timeout: String,
    /// Response media type prefixes never held by rule, matched without
    /// case (`image/` skips `image/png`). Defaults to images, fonts, audio,
    /// video, CSS and JavaScript.
    #[serde(default = "default_skip_mime_types")]
    pub skip_mime_types: Vec<String>,
    /// Hold every response that is not skipped, not only those asked for
    /// with `intercept_response`. Defaults to `false`.
    #[serde(default)]
    pub hold_responses: bool,
    /// `forward` or `drop` on a response hold timeout. Defaults to
    /// `forward`.
    #[serde(default = "default_response_on_timeout")]
    pub response_on_timeout: String,
}

/// The default `skip_mime_types`, from the proxy's defaults.
fn default_skip_mime_types() -> Vec<String> {
    InterceptRules::default().skip_mime_types
}

/// The default `response_on_timeout`.
fn default_response_on_timeout() -> String {
    "forward".to_string()
}

impl From<InterceptRules> for RulesDto {
    fn from(r: InterceptRules) -> RulesDto {
        RulesDto {
            skip_extensions: r.skip_extensions,
            skip_out_of_scope: r.skip_out_of_scope,
            overflow: match r.overflow {
                Overflow::ForwardNewest => "forward-newest",
                Overflow::ForwardOldest => "forward-oldest",
                _ => "forward-newest",
            }
            .to_string(),
            on_timeout: match r.on_timeout {
                OnTimeout::Forward => "forward",
                OnTimeout::Respond504 => "respond-504",
                _ => "forward",
            }
            .to_string(),
            skip_mime_types: r.skip_mime_types,
            hold_responses: r.hold_responses,
            response_on_timeout: match r.response_on_timeout {
                ResponseOnTimeout::Forward => "forward",
                ResponseOnTimeout::Drop => "drop",
                _ => "forward",
            }
            .to_string(),
        }
    }
}

impl RulesDto {
    /// Converts to the proxy rules, rejecting unknown enum spellings.
    ///
    /// # Errors
    ///
    /// A `400 bad_rules` [`ApiError`] naming the unknown `overflow`,
    /// `on_timeout` or `response_on_timeout` spelling.
    pub fn into_rules(self) -> Result<InterceptRules, ApiError> {
        let overflow = match self.overflow.as_str() {
            "forward-newest" => Overflow::ForwardNewest,
            "forward-oldest" => Overflow::ForwardOldest,
            other => {
                return Err(ApiError::bad_request(
                    "bad_rules",
                    format!("unknown overflow: {other}"),
                ))
            }
        };
        let on_timeout = match self.on_timeout.as_str() {
            "forward" => OnTimeout::Forward,
            "respond-504" => OnTimeout::Respond504,
            other => {
                return Err(ApiError::bad_request(
                    "bad_rules",
                    format!("unknown on_timeout: {other}"),
                ))
            }
        };
        let response_on_timeout = match self.response_on_timeout.as_str() {
            "forward" => ResponseOnTimeout::Forward,
            "drop" => ResponseOnTimeout::Drop,
            other => {
                return Err(ApiError::bad_request(
                    "bad_rules",
                    format!("unknown response_on_timeout: {other}"),
                ))
            }
        };
        Ok(InterceptRules {
            skip_extensions: self.skip_extensions,
            skip_out_of_scope: self.skip_out_of_scope,
            overflow,
            on_timeout,
            skip_mime_types: self.skip_mime_types,
            hold_responses: self.hold_responses,
            response_on_timeout,
        })
    }
}

/// One held request or response.
#[derive(Serialize)]
pub struct HeldDto {
    /// The hold id.
    pub id: String,
    /// `request` or `response`.
    pub kind: &'static str,
    /// The addressed host.
    pub host: String,
    /// The request method.
    pub method: String,
    /// The request target.
    pub path: String,
    /// A response's status code; absent for a request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// A response's `Content-Encoding` value; absent when it has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_encoding: Option<String>,
    /// The buffered body size (de-chunked for a response).
    pub size: usize,
    /// Whether the entry may be edited.
    pub editable: bool,
    /// Whether the upstream connection speaks TLS.
    pub tls: bool,
    /// The upstream port.
    pub port: u16,
}

impl From<HeldSummary> for HeldDto {
    fn from(h: HeldSummary) -> HeldDto {
        HeldDto {
            id: h.id.to_string(),
            kind: match h.kind {
                HeldKind::Request => "request",
                HeldKind::Response => "response",
            },
            host: h.host,
            method: h.method,
            path: h.path,
            status: h.status,
            content_encoding: h.content_encoding,
            size: h.size,
            editable: h.editable,
            tls: h.tls,
            port: h.port,
        }
    }
}

/// The intercept status.
#[derive(Serialize)]
pub struct InterceptStatus {
    /// Whether intercept is holding requests.
    pub enabled: bool,
    /// The current rules.
    pub rules: RulesDto,
    /// The held requests and responses, oldest first.
    pub held: Vec<HeldDto>,
}

/// The `PUT /intercept/enabled` body.
#[derive(Deserialize, ToSchema)]
pub struct EnabledBody {
    /// Whether intercept is on.
    pub enabled: bool,
}

/// The `POST /intercept/held/{id}/forward` body.
#[derive(Deserialize, ToSchema)]
pub struct ForwardBody {
    /// A replacement head (request or response), base64 (standard).
    pub head: Option<String>,
    /// A replacement body, base64 (standard).
    pub body: Option<String>,
    /// For a held request: also hold its response, once. `true` on a held
    /// response is `400 not_a_request`. Absent means `false`.
    #[serde(default)]
    pub intercept_response: Option<bool>,
}

/// The current intercept status.
#[utoipa::path(
    get,
    path = "/api/v1/intercept",
    responses((status = 200, description = "Intercept status"))
)]
pub async fn get_intercept(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
) -> ApiResult<Json<InterceptStatus>> {
    ctx.scopes.require(Scope::Read)?;
    Ok(Json(InterceptStatus {
        enabled: state.intercept.enabled(),
        rules: state.intercept.rules().into(),
        held: state
            .intercept
            .held()
            .into_iter()
            .map(HeldDto::from)
            .collect(),
    }))
}

/// Turns intercept on or off.
#[utoipa::path(
    put,
    path = "/api/v1/intercept/enabled",
    responses((status = 200, description = "Intercept toggled"))
)]
pub async fn put_enabled(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
    Json(body): Json<EnabledBody>,
) -> ApiResult<StatusCode> {
    ctx.scopes.require(Scope::Admin)?;
    state.intercept.set_enabled(body.enabled);
    let _ = state.store.audit(
        &ctx.actor,
        "intercept.enabled",
        "",
        if body.enabled { "enabled" } else { "disabled" },
    );
    Ok(StatusCode::OK)
}

/// Replaces the intercept rules.
#[utoipa::path(
    put,
    path = "/api/v1/intercept/rules",
    responses(
        (status = 200, description = "Rules replaced and persisted"),
        (status = 400, description = "Unknown rule spelling")
    )
)]
pub async fn put_rules(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
    Json(body): Json<RulesDto>,
) -> ApiResult<StatusCode> {
    ctx.scopes.require(Scope::Admin)?;
    let rules = body.into_rules()?;
    // Serialize the normalized rules before the swap, so a serialize
    // failure cannot leave the live rules changed but unpersisted.
    let serialized = serde_json::to_string(&RulesDto::from(rules.clone()))
        .map_err(|e| ApiError::internal(format!("serializing the rules: {e}")))?;
    state.intercept.set_rules(rules);
    let _ = state.store.audit(&ctx.actor, "intercept.rules", "", "ok");
    // Persist them so a restart loads them (the server reads this same
    // setting at startup). The on/off state is deliberately not persisted.
    let persisted = state
        .control
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .setting_put(SETTING_INTERCEPT_RULES, &serialized);
    if let Err(e) = persisted {
        tracing::warn!(key = SETTING_INTERCEPT_RULES, error = %e, "intercept rules applied but not persisted; they will revert on restart");
    }
    Ok(StatusCode::OK)
}

/// Maps an intercept error to an API error.
fn map_err(e: InterceptError) -> ApiError {
    match e {
        InterceptError::NotHeld => {
            ApiError::not_found("not_held", "no request is held with that id")
        }
        InterceptError::NotEditable => {
            ApiError::conflict("not_editable", "the request body was not buffered")
        }
        InterceptError::Edit(err) => ApiError::unprocessable(
            "edit_invalid",
            format!("edited request does not parse: {err}"),
        ),
        InterceptError::NoStatus => {
            ApiError::unprocessable("edit_invalid", "edited response head has no status line")
        }
        InterceptError::NotARequest => ApiError::bad_request(
            "not_a_request",
            "only a held request can ask for its response to be held",
        ),
        _ => ApiError::internal("intercept error"),
    }
}

/// Forwards a held request or response, unchanged or with edited bytes.
#[utoipa::path(
    post,
    path = "/api/v1/intercept/held/{id}/forward",
    responses(
        (status = 200, description = "Forwarded"),
        (status = 400, description = "intercept_response on a held response"),
        (status = 404, description = "Not held"),
        (status = 409, description = "Not editable"),
        (status = 422, description = "Edited bytes do not parse")
    )
)]
pub async fn forward_held(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
    Path(id): Path<String>,
    Json(body): Json<ForwardBody>,
) -> ApiResult<StatusCode> {
    ctx.scopes.require(Scope::Send)?;
    let id = parse_ulid(&id)?;
    let edited = match (body.head, body.body) {
        (Some(head), body) => {
            let head = STANDARD
                .decode(head)
                .map_err(|_| ApiError::bad_request("bad_base64", "head is not valid base64"))?;
            let body = match body {
                Some(b) => Some(Bytes::from(STANDARD.decode(b).map_err(|_| {
                    ApiError::bad_request("bad_base64", "body is not valid base64")
                })?)),
                None => None,
            };
            Some(EditedBytes {
                head: Bytes::from(head),
                body,
            })
        }
        (None, Some(_)) => {
            return Err(ApiError::unprocessable(
                "head_required",
                "an edited body requires an edited head",
            ))
        }
        (None, None) => None,
    };
    state
        .intercept
        .forward(id, edited, body.intercept_response.unwrap_or(false))
        .map_err(map_err)?;
    Ok(StatusCode::OK)
}

/// Returns a held request's original `head` or `body` bytes, so the UI can do
/// byte-exact edit-and-forward and send-to-repeater-from-held. Mirrors
/// `GET /exchanges/{id}/body/{side}`: raw `application/octet-stream` with an
/// `x-crosswire-length` header. Held bodies are stored whole up to the hold
/// limit (over-limit bodies are not buffered at all, so there is no partial
/// body and no truncation marker to report).
#[utoipa::path(
    get,
    path = "/api/v1/intercept/held/{id}/{part}",
    responses(
        (status = 200, description = "The held request bytes", content_type = "application/octet-stream"),
        (status = 400, description = "The part is not head or body"),
        (status = 404, description = "Not held, or (for body) no buffered body")
    )
)]
pub async fn get_held_bytes(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
    Path((id, part)): Path<(String, String)>,
) -> ApiResult<impl IntoResponse> {
    ctx.scopes.require(Scope::Read)?;
    let id = parse_ulid(&id)?;
    let held = state
        .intercept
        .held_bytes(id)
        .ok_or_else(|| ApiError::not_found("not_held", "no request is held with that id"))?;
    let bytes = match part.as_str() {
        "head" => held.head,
        "body" => held.body.ok_or_else(|| {
            ApiError::not_found("not_found", "the held request has no buffered body")
        })?,
        _ => {
            return Err(ApiError::bad_request(
                "bad_part",
                "part must be head or body",
            ))
        }
    };
    let mut headers = http::HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/octet-stream".parse().unwrap());
    headers.insert(
        "x-crosswire-length",
        bytes.len().to_string().parse().unwrap(),
    );
    Ok((StatusCode::OK, headers, bytes))
}

/// Drops a held request or response, closing its client connection.
#[utoipa::path(
    post,
    path = "/api/v1/intercept/held/{id}/drop",
    responses(
        (status = 200, description = "Dropped"),
        (status = 404, description = "Not held")
    )
)]
pub async fn drop_held(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    ctx.scopes.require(Scope::Send)?;
    let id = parse_ulid(&id)?;
    // `Intercept::drop` shares a name with `Drop::drop`; call it fully
    // qualified to avoid the method-resolution trap.
    Intercept::drop(&state.intercept, id).map_err(map_err)?;
    Ok(StatusCode::OK)
}

/// Forwards every held request and response unchanged.
#[utoipa::path(
    post,
    path = "/api/v1/intercept/forward-all",
    responses((status = 200, description = "All forwarded"))
)]
pub async fn forward_all(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthCtx>,
) -> ApiResult<StatusCode> {
    ctx.scopes.require(Scope::Send)?;
    state.intercept.forward_all();
    Ok(StatusCode::OK)
}
