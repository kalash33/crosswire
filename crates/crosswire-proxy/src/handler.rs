//! The hook interface the relay calls as requests and responses pass
//! through.
//!
//! The request path is asynchronous: the relay hands the parsed head (and,
//! when the body fit under `intercept_hold`, a buffered copy of it) to
//! [`Handler::on_request`] and awaits the [`Decision`]. The service behind
//! the handler may hold the request indefinitely (an operator intercept)
//! before resolving the future. The response path mirrors it:
//! [`Handler::holds_response`] decides from the response head whether to
//! hold, and [`Handler::on_response`] awaits the decision. Both sides of one
//! exchange carry the same [`ExchangeTag`].

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use crosswire_core::Change;
use crosswire_h1::RawMessage;
use crosswire_model::{ConnectionInfo, ScopeState};

/// A boxed future, so [`Handler`] stays object-safe. Mirrors
/// `crosswire_client::BoxFuture`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the relay should do with a request or a response.
///
/// `#[non_exhaustive]` so new variants are not a breaking change.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Decision {
    /// Pass it on unchanged (the buffered body, if any, is written first).
    Forward,
    /// Drop the exchange and close both connections.
    Drop,
    /// Forward edited bytes instead of the original: `head` and optional
    /// `body` go upstream, and `changes` are recorded on the request's
    /// diffs. Only produced for an editable (buffered) request.
    Modify {
        /// The request head to send upstream and record as canonical.
        head: Bytes,
        /// The request body to send upstream, if any.
        body: Option<Bytes>,
        /// The edits from the original request to the forwarded bytes.
        changes: Vec<Change>,
    },
    /// Answer the client with a proxy-generated 504 (a hold timed out).
    /// Requests only: never produced for a response.
    Respond504,
}

/// Identifies one exchange (a request and its response) within the proxy
/// process, so a handler can tie a response hold to the request that asked
/// for it. Relay-generated from a process-wide counter; it never leaves the
/// process and is never recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExchangeTag(u64);

impl ExchangeTag {
    /// The next tag. Unique for the life of the process.
    pub(crate) fn next() -> ExchangeTag {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        ExchangeTag(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// A request held for a handler decision.
///
/// Borrows the parsed head, the client connection facts, and — when the
/// body fit under `intercept_hold` and was buffered — the body bytes. The
/// future returned by [`Handler::on_request`] must not outlive these
/// borrows.
pub struct HeldRequest<'a> {
    /// The request head as the client sent it.
    pub head: &'a RawMessage,
    /// The request body, present only when it was buffered (fit under
    /// `intercept_hold` and the request is [`editable`](Self::editable)).
    pub body: Option<&'a Bytes>,
    /// The client-side connection facts.
    pub conn: &'a ConnectionInfo,
    /// The scope verdict for this exchange.
    pub scope_state: ScopeState,
    /// Whether the body was fully buffered, so the request may be edited.
    pub editable: bool,
    /// The exchange this request starts; the response hooks get the same tag.
    pub tag: ExchangeTag,
    /// Whether the upstream connection speaks TLS.
    pub tls: bool,
    /// The upstream port the request goes to.
    pub port: u16,
}

/// A response held for a handler decision, the response-side counterpart
/// of [`HeldRequest`]. The future returned by [`Handler::on_response`] must
/// not outlive these borrows.
pub struct HeldResponse<'a> {
    /// The final response head as received from upstream.
    pub head: &'a RawMessage,
    /// The head of the request this response answers.
    pub req_head: &'a RawMessage,
    /// The response body, present only when it was buffered (the response
    /// is [`editable`](Self::editable)).
    pub body: Option<&'a Bytes>,
    /// The exchange, as tagged on its request.
    pub tag: ExchangeTag,
    /// The scope verdict for this exchange.
    pub scope_state: ScopeState,
    /// Whether the body was fully buffered, so the response may be edited.
    pub editable: bool,
}

/// Observes and steers traffic through the proxy.
pub trait Handler: Send + Sync {
    /// Whether this request will be held, decided from the head alone
    /// (cheap and synchronous). When it returns `true` the relay buffers
    /// the body (up to `intercept_hold`) so it can be edited before calling
    /// [`on_request`](Handler::on_request); when it returns `false` the body
    /// streams through unbuffered. The default never holds, so a forwarding
    /// handler keeps the relay's streaming behaviour.
    fn holds(&self, _head: &RawMessage, _conn: &ConnectionInfo, _scope_state: ScopeState) -> bool {
        false
    }
    /// Called once the request head (and, when `editable`, its body) is
    /// ready, before it is forwarded. May await an operator decision.
    fn on_request<'a>(&'a self, req: HeldRequest<'a>) -> BoxFuture<'a, Decision>;
    /// Whether this response will be held, decided from the final response
    /// head, the request head and the exchange's tag (cheap and
    /// synchronous). Only when it returns `true` does the relay call
    /// [`on_response`](Handler::on_response) before forwarding the response.
    /// The default never holds, so responses stream through.
    fn holds_response(
        &self,
        _tag: ExchangeTag,
        _resp: &RawMessage,
        _req: &RawMessage,
        _scope_state: ScopeState,
    ) -> bool {
        false
    }
    /// Called for a response [`holds_response`](Handler::holds_response)
    /// chose to hold, before anything of it is forwarded. May await an
    /// operator decision. The default forwards.
    fn on_response<'a>(&'a self, _resp: HeldResponse<'a>) -> BoxFuture<'a, Decision> {
        Box::pin(async { Decision::Forward })
    }
}

/// A [`Handler`] that forwards everything.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopHandler;

impl Handler for NoopHandler {
    fn on_request<'a>(&'a self, _req: HeldRequest<'a>) -> BoxFuture<'a, Decision> {
        Box::pin(async { Decision::Forward })
    }
}
