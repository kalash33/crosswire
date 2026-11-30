//! The intercept service: holds requests and responses for an operator to
//! forward (unchanged or edited), drop, or release in bulk.
//!
//! [`Intercept`] implements [`Handler`]: the relay calls
//! [`Intercept::on_request`] for every request and
//! [`Intercept::on_response`] for every response
//! [`holds_response`](Handler::holds_response) chose, and the API calls
//! [`forward`](Intercept::forward), [`drop`](Intercept::drop) and
//! [`forward_all`](Intercept::forward_all) to resolve the held futures.
//! Requests and responses share one queue and one queue limit. The service
//! is constructed by the server and shared, behind an `Arc`, with both the
//! proxy (as the handler) and the API.
//!
//! A response is held by rule ([`InterceptRules::hold_responses`]) or on
//! demand: forwarding a held request with `intercept_response` holds the
//! response to exactly that request, once (keyed by its [`ExchangeTag`]).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use crosswire_core::{Change, ChangeOp, ChangeReason, Span};
use crosswire_h1::{
    EditError, ParseError, Parser, ParserConfig, Progress, RawMessage, ResponseContext, StartLine,
};
use crosswire_model::{ConnectionInfo, ExchangeSink, ScopeState};
use crosswire_scope::Compiled;
use tokio::sync::{oneshot, watch};
use ulid::Ulid;

use crate::capture::Budget;
use crate::handler::{BoxFuture, Decision, ExchangeTag, Handler, HeldRequest, HeldResponse};
use crate::ProxyLimits;

/// What to do with the oldest/newest held request when the queue is full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Overflow {
    /// Forward the incoming (newest) request without holding it.
    ForwardNewest,
    /// Forward the oldest held request to make room for the newest.
    ForwardOldest,
}

/// What to do when a held request's hold timeout elapses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnTimeout {
    /// Forward the request unchanged.
    Forward,
    /// Answer the client with a proxy-generated 504.
    Respond504,
}

/// What to do when a held response's hold timeout elapses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResponseOnTimeout {
    /// Forward the response unchanged.
    Forward,
    /// Drop it: the client connection closes.
    Drop,
}

/// Whether a held entry is a request or a response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldKind {
    /// A request, before it goes upstream.
    Request,
    /// A response, before it goes to the client.
    Response,
}

/// Which requests and responses to skip (forward without holding) and how
/// to behave when the hold queue is full or a hold times out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterceptRules {
    /// Path extensions (without the dot) never held, e.g. `png`, `css`.
    pub skip_extensions: Vec<String>,
    /// Skip requests (and their responses) the scope marks out of scope.
    pub skip_out_of_scope: bool,
    /// What to do when the hold queue is full.
    pub overflow: Overflow,
    /// What to do when a request hold times out.
    pub on_timeout: OnTimeout,
    /// Response media types never held by rule: a prefix of the
    /// `Content-Type` media type, matched without case (`image/` skips
    /// `IMAGE/PNG; q=1`).
    pub skip_mime_types: Vec<String>,
    /// Hold every response that is not skipped, not only those asked for
    /// with `intercept_response`. Off by default.
    pub hold_responses: bool,
    /// What to do when a response hold times out.
    pub response_on_timeout: ResponseOnTimeout,
}

impl Default for InterceptRules {
    fn default() -> InterceptRules {
        InterceptRules {
            skip_extensions: [
                "png", "jpg", "jpeg", "gif", "webp", "svg", "ico", "woff", "woff2", "ttf", "css",
                "js", "map",
            ]
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
            // Spec §4.6: out-of-scope traffic is never intercepted. A no-op
            // under an empty scope, where every exchange is `Empty`, not `Out`.
            skip_out_of_scope: true,
            overflow: Overflow::ForwardNewest,
            on_timeout: OnTimeout::Forward,
            skip_mime_types: [
                "image/",
                "font/",
                "audio/",
                "video/",
                "text/css",
                "text/javascript",
                "application/javascript",
            ]
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
            hold_responses: false,
            response_on_timeout: ResponseOnTimeout::Forward,
        }
    }
}

/// Edited bytes supplied when forwarding a held request or response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditedBytes {
    /// The replacement head.
    pub head: Bytes,
    /// The replacement body (for a response, the payload; the relay frames
    /// it by the edited head), if any.
    pub body: Option<Bytes>,
}

/// The buffered bytes of a held entry, the baseline the UI edits for
/// edit-and-forward and send-to-repeater-from-held.
#[derive(Clone, Debug)]
pub struct HeldBytes {
    /// The head: a request's upstream form (origin-form, proxy headers
    /// removed), a response's head as received.
    pub head: Bytes,
    /// The body bytes (a response's de-chunked payload), or `None` when the
    /// body was not buffered because it exceeded the hold limit (an
    /// `editable: false` entry).
    pub body: Option<Bytes>,
}

/// A summary of one held request or response, for the operator's queue
/// view. A response carries the method, host and path of its request.
#[derive(Clone, Debug)]
pub struct HeldSummary {
    /// The hold id.
    pub id: Ulid,
    /// Whether this is a request or a response.
    pub kind: HeldKind,
    /// The `Host` (or connection target) the request addresses.
    pub host: String,
    /// The request method.
    pub method: String,
    /// The request target (path).
    pub path: String,
    /// A response's status code; `None` for a request.
    pub status: Option<u16>,
    /// A response's `Content-Encoding` value, when it has one.
    pub content_encoding: Option<String>,
    /// The buffered body size in bytes (0 when none was buffered).
    pub size: usize,
    /// Whether the entry may be edited (its body was buffered).
    pub editable: bool,
    /// When the request was first held.
    pub held_since: Instant,
    /// Whether the upstream connection speaks TLS.
    pub tls: bool,
    /// The upstream port the request goes to.
    pub port: u16,
}

/// Why a [`forward`](Intercept::forward) or [`drop`](Intercept::drop) call
/// failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum InterceptError {
    /// Nothing is held with that id (already forwarded, dropped, timed
    /// out, or its client left).
    NotHeld,
    /// The body was not buffered, so it cannot be edited.
    NotEditable,
    /// The edited head does not parse (as a request, or a response).
    Edit(EditError),
    /// `intercept_response` was asked for on a held response.
    NotARequest,
    /// The edited response head has no valid status line.
    NoStatus,
}

impl std::fmt::Display for InterceptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InterceptError::NotHeld => f.write_str("nothing is held with that id"),
            InterceptError::NotEditable => {
                f.write_str("the body was not buffered, so it cannot be edited")
            }
            InterceptError::Edit(e) => write!(f, "edited head does not parse: {e}"),
            InterceptError::NotARequest => {
                f.write_str("only a held request can ask for its response to be held")
            }
            InterceptError::NoStatus => f.write_str("edited response head has no status line"),
        }
    }
}

impl std::error::Error for InterceptError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            InterceptError::Edit(e) => Some(e),
            _ => None,
        }
    }
}

/// Most exchanges flagged for a response hold at once; past it the oldest
/// flag is forgotten (its response is then not held). A flag is cleared when
/// its response head arrives, so only exchanges that never get one linger.
const MAX_FLAGGED: usize = 1024;

/// One request or response held in the queue.
struct Held {
    id: Ulid,
    kind: HeldKind,
    tag: ExchangeTag,
    status: Option<u16>,
    content_encoding: Option<String>,
    host: String,
    method: String,
    path: String,
    size: usize,
    editable: bool,
    held_since: Instant,
    tls: bool,
    port: u16,
    /// The head bytes shown (the baseline for an edit diff).
    head: Bytes,
    /// The body bytes, if buffered (the baseline for an edit diff).
    body: Option<Bytes>,
    /// Resolves the awaiting [`Intercept::on_request`] or
    /// [`Intercept::on_response`] future.
    tx: oneshot::Sender<Decision>,
}

impl Held {
    fn summary(&self) -> HeldSummary {
        HeldSummary {
            id: self.id,
            kind: self.kind,
            host: self.host.clone(),
            method: self.method.clone(),
            path: self.path.clone(),
            status: self.status,
            content_encoding: self.content_encoding.clone(),
            size: self.size,
            editable: self.editable,
            held_since: self.held_since,
            tls: self.tls,
            port: self.port,
        }
    }
}

/// The intercept service.
pub struct Intercept {
    enabled: AtomicBool,
    rules: RwLock<InterceptRules>,
    /// Shared with the proxy's scope; kept for the API and future use.
    scope: Arc<RwLock<Compiled>>,
    /// The in-flight body budget held copies are charged to (shared with
    /// the proxy in the server wiring).
    budget: Arc<Budget>,
    /// Where the API records intercept actions (unused by the relay path).
    sink: Arc<dyn ExchangeSink>,
    queue: Mutex<Vec<Held>>,
    /// Exchanges whose response the operator asked to hold, oldest first.
    flagged: Mutex<VecDeque<ExchangeTag>>,
    /// `flagged.len()`, read without the lock on every response.
    flagged_len: AtomicUsize,
    depth: usize,
    hold_timeout: Duration,
    parse: ParserConfig,
    version: watch::Sender<u64>,
}

impl std::fmt::Debug for Intercept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Intercept")
            .field("enabled", &self.enabled.load(Ordering::Relaxed))
            .field("depth", &self.depth)
            .field("held", &self.queue.lock().map(|q| q.len()).unwrap_or(0))
            .finish_non_exhaustive()
    }
}

impl Intercept {
    /// Builds the service from the proxy limits, the shared scope, the
    /// starting rules, the shared budget and the sink.
    #[must_use]
    pub fn new(
        limits: &ProxyLimits,
        scope: Arc<RwLock<Compiled>>,
        rules: InterceptRules,
        budget: Arc<Budget>,
        sink: Arc<dyn ExchangeSink>,
    ) -> Intercept {
        let (version, _) = watch::channel(0);
        Intercept {
            enabled: AtomicBool::new(false),
            rules: RwLock::new(rules),
            scope,
            budget,
            sink,
            queue: Mutex::new(Vec::new()),
            flagged: Mutex::new(VecDeque::new()),
            flagged_len: AtomicUsize::new(0),
            depth: limits.intercept_queue.max(1),
            hold_timeout: limits.intercept_hold_timeout,
            parse: limits.parse,
            version,
        }
    }

    /// Whether intercept is holding requests and responses.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Turns intercept on or off. The caller audits the change.
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Release);
    }

    /// The current rules.
    #[must_use]
    pub fn rules(&self) -> InterceptRules {
        self.rules
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Replaces the rules.
    pub fn set_rules(&self, rules: InterceptRules) {
        *self.rules.write().unwrap_or_else(PoisonError::into_inner) = rules;
    }

    /// The scope shared with the proxy.
    #[must_use]
    pub fn scope(&self) -> &Arc<RwLock<Compiled>> {
        &self.scope
    }

    /// The budget shared with the proxy.
    #[must_use]
    pub fn budget(&self) -> &Arc<Budget> {
        &self.budget
    }

    /// The sink intercept actions are recorded to.
    #[must_use]
    pub fn sink(&self) -> &Arc<dyn ExchangeSink> {
        &self.sink
    }

    /// A snapshot of the held requests and responses, oldest first.
    #[must_use]
    pub fn held(&self) -> Vec<HeldSummary> {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(Held::summary)
            .collect()
    }

    /// The head and body bytes of the held entry `id` (see [`HeldBytes`]),
    /// cloned out from under the queue lock (the clone is the only work done
    /// while holding it; there is no `.await`). The body is `None` when it
    /// was not buffered because it exceeded the hold limit. Returns `None`
    /// when nothing is held with that id.
    #[must_use]
    pub fn held_bytes(&self, id: Ulid) -> Option<HeldBytes> {
        let queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        let held = queue.iter().find(|h| h.id == id)?;
        Some(HeldBytes {
            head: held.head.clone(),
            body: held.body.clone(),
        })
    }

    /// A receiver that observes the held-count version: it changes whenever
    /// the held set does.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    /// Forwards the held entry `id`, unchanged (`edited` is `None`) or
    /// with edited bytes. For a request, `intercept_response` also holds the
    /// response to it (once, whatever the rules say about responses, unless
    /// intercept is off by then).
    ///
    /// # Errors
    /// [`InterceptError::NotHeld`] when `id` is not held,
    /// [`InterceptError::NotARequest`] when `intercept_response` is asked
    /// for on a response, [`InterceptError::NotEditable`] when edited bytes
    /// are given for an entry whose body was not buffered, and
    /// [`InterceptError::Edit`] when the edited head does not parse. On any
    /// error the entry stays held.
    pub fn forward(
        &self,
        id: Ulid,
        edited: Option<EditedBytes>,
        intercept_response: bool,
    ) -> Result<(), InterceptError> {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        let pos = queue
            .iter()
            .position(|h| h.id == id)
            .ok_or(InterceptError::NotHeld)?;
        if intercept_response && queue[pos].kind != HeldKind::Request {
            return Err(InterceptError::NotARequest);
        }
        let decision = match edited {
            None => Decision::Forward,
            Some(edited) => {
                if !queue[pos].editable {
                    return Err(InterceptError::NotEditable);
                }
                let changes = self.changes_for(&queue[pos], &edited)?;
                Decision::Modify {
                    head: edited.head,
                    body: edited.body,
                    changes,
                }
            }
        };
        let held = queue.remove(pos);
        drop(queue);
        // Flagged before the request is released, so its response head
        // cannot arrive first.
        if intercept_response {
            self.flag(held.tag);
        }
        let _ = held.tx.send(decision);
        self.bump();
        Ok(())
    }

    /// Drops the held entry `id`, closing its client connection.
    ///
    /// # Errors
    /// [`InterceptError::NotHeld`] when `id` is not held.
    pub fn drop(&self, id: Ulid) -> Result<(), InterceptError> {
        let held = self.take(id).ok_or(InterceptError::NotHeld)?;
        let _ = held.tx.send(Decision::Drop);
        self.bump();
        Ok(())
    }

    /// Forwards every held request and response unchanged.
    pub fn forward_all(&self) {
        let drained: Vec<Held> = {
            let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *queue)
        };
        if drained.is_empty() {
            return;
        }
        for held in drained {
            let _ = held.tx.send(Decision::Forward);
        }
        self.bump();
    }

    /// Validates the edited head and computes the changes against the held
    /// entry's bytes.
    fn changes_for(
        &self,
        held: &Held,
        edited: &EditedBytes,
    ) -> Result<Vec<Change>, InterceptError> {
        match held.kind {
            HeldKind::Request => {
                validate_request_head(&self.parse, &edited.head).map_err(InterceptError::Edit)?;
            }
            HeldKind::Response => validate_response_head(&self.parse, &edited.head)?,
        }
        let mut changes = Vec::new();
        if edited.head != held.head {
            changes.push(Change::new(
                ChangeOp::Replace,
                whole_span(edited.head.len()),
                held.head.clone(),
                edited.head.clone(),
                ChangeReason::InterceptEdit,
            ));
        }
        let old_body = held.body.clone().unwrap_or_default();
        let new_body = edited.body.clone().unwrap_or_default();
        if new_body != old_body {
            changes.push(Change::new(
                ChangeOp::Replace,
                whole_span(new_body.len()),
                old_body,
                new_body,
                ChangeReason::InterceptEdit,
            ));
        }
        Ok(changes)
    }

    /// Asks for the response of exchange `tag` to be held.
    fn flag(&self, tag: ExchangeTag) {
        let mut flagged = self.flagged.lock().unwrap_or_else(PoisonError::into_inner);
        if flagged.len() >= MAX_FLAGGED {
            flagged.pop_front();
        }
        flagged.push_back(tag);
        self.flagged_len.store(flagged.len(), Ordering::Release);
    }

    /// Clears the flag of exchange `tag`; whether it was set. Lock-free when
    /// nothing is flagged.
    fn unflag(&self, tag: ExchangeTag) -> bool {
        if self.flagged_len.load(Ordering::Acquire) == 0 {
            return false;
        }
        let mut flagged = self.flagged.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pos) = flagged.iter().position(|t| *t == tag) else {
            return false;
        };
        flagged.remove(pos);
        self.flagged_len.store(flagged.len(), Ordering::Release);
        true
    }

    /// Queues `held` under the overflow policy and waits for its decision,
    /// for at most the hold timeout (then `on_timeout`). The entry is
    /// withdrawn if this future is dropped first (the relay saw the client
    /// leave).
    async fn hold(
        &self,
        held: Held,
        rx: oneshot::Receiver<Decision>,
        overflow: Overflow,
        on_timeout: Decision,
    ) -> Decision {
        let id = held.id;
        {
            let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if queue.len() >= self.depth {
                match overflow {
                    Overflow::ForwardNewest => return Decision::Forward,
                    Overflow::ForwardOldest => {
                        if !queue.is_empty() {
                            let oldest = queue.remove(0);
                            let _ = oldest.tx.send(Decision::Forward);
                        }
                    }
                }
            }
            queue.push(held);
        }
        self.bump();
        // The relay stops waiting (drops this future) when the client
        // leaves: the entry is withdrawn then, so it cannot be forwarded.
        let _withdraw = Withdraw { svc: self, id };
        match tokio::time::timeout(self.hold_timeout, rx).await {
            // Forward/drop/modify arrived; the entry was already removed by
            // the API call that sent it.
            Ok(Ok(decision)) => decision,
            // The sender was dropped without a decision: forward safely.
            Ok(Err(_)) => Decision::Forward,
            Err(_) => {
                // The hold timed out; drop our own entry and act per rule.
                if self.take(id).is_some() {
                    self.bump();
                }
                on_timeout
            }
        }
    }

    /// Removes and returns the held entry `id`.
    fn take(&self, id: Ulid) -> Option<Held> {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        let pos = queue.iter().position(|h| h.id == id)?;
        Some(queue.remove(pos))
    }

    /// Bumps the held-count version.
    fn bump(&self) {
        self.version.send_modify(|v| *v = v.wrapping_add(1));
    }
}

impl Handler for Intercept {
    fn holds(&self, head: &RawMessage, conn: &ConnectionInfo, scope_state: ScopeState) -> bool {
        if !self.enabled() {
            return false;
        }
        let _ = conn;
        let path = head
            .head()
            .start_target_range()
            .map(|r| String::from_utf8_lossy(&head.bytes()[r]).into_owned())
            .unwrap_or_default();
        // Decide under the read guard so the extension list is never cloned.
        let r = self.rules.read().unwrap_or_else(PoisonError::into_inner);
        if r.skip_out_of_scope && scope_state == ScopeState::Out {
            return false;
        }
        !skipped_by_extension(&path, &r.skip_extensions)
    }

    fn on_request<'a>(&'a self, req: HeldRequest<'a>) -> BoxFuture<'a, Decision> {
        Box::pin(async move {
            if !self.enabled() {
                return Decision::Forward;
            }
            let (method, host, path) = summarize(&req);
            // Decide skips under the read guard (no clone of the extension
            // list); keep only the two Copy settings needed after the await.
            let (overflow, on_timeout) = {
                let r = self.rules.read().unwrap_or_else(PoisonError::into_inner);
                if (r.skip_out_of_scope && req.scope_state == ScopeState::Out)
                    || skipped_by_extension(&path, &r.skip_extensions)
                {
                    return Decision::Forward;
                }
                (r.overflow, r.on_timeout)
            };
            let (tx, rx) = oneshot::channel();
            let held = Held {
                id: Ulid::generate(),
                kind: HeldKind::Request,
                tag: req.tag,
                status: None,
                content_encoding: None,
                host,
                method,
                path,
                size: req.body.map_or(0, Bytes::len),
                editable: req.editable,
                held_since: Instant::now(),
                tls: req.tls,
                port: req.port,
                head: req.head.bytes().clone(),
                body: req.body.cloned(),
                tx,
            };
            let on_timeout = match on_timeout {
                OnTimeout::Respond504 => Decision::Respond504,
                OnTimeout::Forward => Decision::Forward,
            };
            self.hold(held, rx, overflow, on_timeout).await
        })
    }

    fn holds_response(
        &self,
        tag: ExchangeTag,
        resp: &RawMessage,
        _req: &RawMessage,
        scope_state: ScopeState,
    ) -> bool {
        // The flag is cleared whatever is decided: it holds one response.
        let flagged = self.unflag(tag);
        if !self.enabled() {
            return false;
        }
        let status = resp.head().status_code(resp.bytes());
        if matches!(status, None | Some(100..=199)) {
            return false;
        }
        let r = self.rules.read().unwrap_or_else(PoisonError::into_inner);
        if !(flagged || r.hold_responses) {
            return false;
        }
        if r.skip_out_of_scope && scope_state == ScopeState::Out {
            return false;
        }
        !header_value(resp, "Content-Type")
            .is_some_and(|ct| skipped_by_mime(ct, &r.skip_mime_types))
    }

    fn on_response<'a>(&'a self, resp: HeldResponse<'a>) -> BoxFuture<'a, Decision> {
        Box::pin(async move {
            if !self.enabled() {
                return Decision::Forward;
            }
            let (method, host, path) = summarize_head(resp.req_head, resp.conn);
            let (overflow, on_timeout) = {
                let r = self.rules.read().unwrap_or_else(PoisonError::into_inner);
                (r.overflow, r.response_on_timeout)
            };
            let (tx, rx) = oneshot::channel();
            let held = Held {
                id: Ulid::generate(),
                kind: HeldKind::Response,
                tag: resp.tag,
                status: resp.head.head().status_code(resp.head.bytes()),
                content_encoding: header_value(resp.head, "Content-Encoding")
                    .map(|v| String::from_utf8_lossy(v).into_owned()),
                host,
                method,
                path,
                size: resp.body.map_or(0, Bytes::len),
                editable: resp.editable,
                held_since: Instant::now(),
                tls: resp.tls,
                port: resp.port,
                head: resp.head.bytes().clone(),
                body: resp.body.cloned(),
                tx,
            };
            let on_timeout = match on_timeout {
                ResponseOnTimeout::Drop => Decision::Drop,
                ResponseOnTimeout::Forward => Decision::Forward,
            };
            self.hold(held, rx, overflow, on_timeout).await
        })
    }
}

/// Takes a held entry out of the queue when its waiting future ends without
/// a decision having removed it (the future was dropped).
struct Withdraw<'a> {
    svc: &'a Intercept,
    id: Ulid,
}

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        if self.svc.take(self.id).is_some() {
            self.svc.bump();
        }
    }
}

/// The method, host and path of a held request, for the summary and rules.
fn summarize(req: &HeldRequest<'_>) -> (String, String, String) {
    summarize_head(req.head, req.conn)
}

/// The method, `Host` (or else the connection target) and path of a request
/// head; an absolute-form target is reduced to its path.
fn summarize_head(head: &RawMessage, conn: &ConnectionInfo) -> (String, String, String) {
    let buf = head.bytes();
    let method = match head.head().start() {
        StartLine::Request { method, .. } => {
            String::from_utf8_lossy(&buf[method.range()]).into_owned()
        }
        _ => String::new(),
    };
    let path = head
        .head()
        .start_target_range()
        .map(|r| origin_path(&String::from_utf8_lossy(&buf[r])).to_owned())
        .unwrap_or_default();
    let host = head
        .head()
        .header(buf, "Host")
        .map(|s| String::from_utf8_lossy(&buf[s.range()]).trim().to_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| conn.target_addr().to_owned());
    (method, host, path)
}

/// The path of a request target: an absolute-form target from its first
/// `/` after the authority (`/` when it has none); anything else as is.
fn origin_path(target: &str) -> &str {
    match target.find("://") {
        Some(pos) if !target.starts_with('/') => {
            let after = &target[pos + 3..];
            after.find('/').map_or("/", |i| &after[i..])
        }
        _ => target,
    }
}

/// The trimmed value of the first `name` header.
fn header_value<'a>(head: &'a RawMessage, name: &str) -> Option<&'a [u8]> {
    let buf = head.bytes();
    head.head()
        .header(buf, name)
        .and_then(|s| buf.get(s.range()))
        .map(<[u8]>::trim_ascii)
}

/// Whether the media type of `content_type` (before any `;` parameters)
/// starts with one of `prefixes`, ignoring ASCII case.
fn skipped_by_mime(content_type: &[u8], prefixes: &[String]) -> bool {
    let media = content_type
        .split(|&b| b == b';')
        .next()
        .unwrap_or_default()
        .trim_ascii();
    prefixes.iter().any(|p| {
        let p = p.as_bytes();
        !p.is_empty() && media.len() >= p.len() && media[..p.len()].eq_ignore_ascii_case(p)
    })
}

/// Whether `path`'s extension is in `exts` (case-insensitive, after
/// stripping any query string).
fn skipped_by_extension(path: &str, exts: &[String]) -> bool {
    let no_query = path.split(['?', '#']).next().unwrap_or(path);
    let last = no_query.rsplit('/').next().unwrap_or(no_query);
    let Some(dot) = last.rfind('.') else {
        return false;
    };
    let ext = &last[dot + 1..];
    !ext.is_empty() && exts.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

/// An after-coordinate span `[0, len)` for a whole-head or whole-body
/// replacement (a precise byte diff is not available from `EditedBytes`).
fn whole_span(len: usize) -> Span {
    Span::new(0, u32::try_from(len).unwrap_or(u32::MAX))
}

/// Confirms `bytes` parse as a complete request head.
fn validate_request_head(cfg: &ParserConfig, bytes: &[u8]) -> Result<(), EditError> {
    validate_head(Parser::request(cfg), bytes)
}

/// Confirms `bytes` parse as a complete response head with a status code
/// (the parser alone is tolerant of any first line).
fn validate_response_head(cfg: &ParserConfig, bytes: &[u8]) -> Result<(), InterceptError> {
    let head = parse_head(
        Parser::response(cfg, ResponseContext::for_method(b"GET")),
        bytes,
    )
    .map_err(InterceptError::Edit)?;
    match head.head().status_code(head.bytes()) {
        Some(_) => Ok(()),
        None => Err(InterceptError::NoStatus),
    }
}

fn validate_head(parser: Parser, bytes: &[u8]) -> Result<(), EditError> {
    parse_head(parser, bytes).map(|_| ())
}

fn parse_head(mut parser: Parser, bytes: &[u8]) -> Result<RawMessage, EditError> {
    match parser.feed(bytes) {
        Ok(step) => match step.event {
            Progress::Head(head) => Ok(head),
            _ => Err(EditError::Reparse(
                parser.feed_eof().err().unwrap_or(ParseError::UnexpectedEof),
            )),
        },
        Err(e) => Err(EditError::Reparse(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_response_head_accepts_valid_and_rejects_garbage() {
        let cfg = ParserConfig::default();
        assert!(
            validate_response_head(&cfg, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n").is_ok()
        );
        assert!(validate_response_head(&cfg, b"HTTP/1.1 418 Teapot\r\n\r\n").is_ok());
        for bad in [
            &b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n",
            b"not a response at all",
            b"",
        ] {
            assert!(
                validate_response_head(&cfg, bad).is_err(),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn skipped_by_mime_matches_prefix_case_and_params() {
        let rules = InterceptRules::default();
        let skip = |ct: &[u8]| skipped_by_mime(ct, &rules.skip_mime_types);
        assert!(skip(b"IMAGE/PNG; charset=x"));
        assert!(skip(b"image/svg+xml"));
        assert!(skip(b"  font/woff2 "));
        assert!(skip(b"text/css;charset=utf-8"));
        assert!(skip(b"Application/JavaScript"));
        assert!(!skip(b"text/html; charset=utf-8"));
        assert!(!skip(b"application/json"));
        assert!(
            !skip(b"text/plain; type=image/png"),
            "parameters are not the media type"
        );
        assert!(!skip(b""));
        assert!(
            !skipped_by_mime(b"image/png", &[String::new()]),
            "an empty prefix skips nothing"
        );
    }

    #[test]
    fn origin_path_reduces_absolute_form() {
        assert_eq!(origin_path("http://u.test:8080/a?b"), "/a?b");
        assert_eq!(origin_path("http://u.test"), "/");
        assert_eq!(origin_path("/x?u=http://y/z"), "/x?u=http://y/z");
        assert_eq!(origin_path("*"), "*");
    }
}
