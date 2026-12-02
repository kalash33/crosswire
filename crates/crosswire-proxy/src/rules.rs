//! The live match-and-replace rule set the relay reads on every exchange.

use std::sync::{Arc, PoisonError, RwLock};

use bytes::Bytes;
use crosswire_model::ScopeState;
use crosswire_rules::{BodyOut, Compiled, Side};

use crate::buffer;

/// Body rule passes over more bytes than this run on the blocking pool, so
/// a large regex pass never holds a reactor thread (spec §3.4).
const INLINE_BODY_RULES: usize = 64 * 1024;

/// A body pass runs inline only while the side's body rules together are
/// charged less than this ([`Compiled::body_charge`]). Plain patterns are
/// charged 4 KiB each, so up to 15 of them stay inline (each measured at
/// about half a millisecond or less on 64 KiB in release builds); a single
/// large automaton, such as a counted repetition `a{1024}` or more, always
/// goes to the blocking pool, whatever the body size, because its pass can
/// cost hundreds of milliseconds even on 16 KiB.
const INLINE_BODY_CHARGE: usize = 64 * 1024;

/// The compiled rule set shared by the proxy and whoever edits the rules
/// (the API, from Task 9). Each exchange takes one [`load`](Self::load)
/// (an uncontended read lock and an `Arc` clone) and then works on that
/// snapshot, so a swap never changes the rules under a message in flight.
///
/// A `std` lock around an `Arc` rather than an atomic swap: no new crate,
/// and the lock is held only for the clone.
#[derive(Debug, Default)]
pub struct RulesHandle {
    current: RwLock<Arc<Compiled>>,
}

impl RulesHandle {
    /// A handle holding `compiled`.
    #[must_use]
    pub fn new(compiled: Compiled) -> RulesHandle {
        RulesHandle {
            current: RwLock::new(Arc::new(compiled)),
        }
    }

    /// A handle with no rules and the master switch off: every exchange
    /// takes the fast path.
    #[must_use]
    pub fn empty() -> RulesHandle {
        RulesHandle::default()
    }

    /// The current set.
    #[must_use]
    pub fn load(&self) -> Arc<Compiled> {
        Arc::clone(&self.current.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Replaces the current set; exchanges already in flight keep the one
    /// they loaded. Returns the previous set.
    pub fn store(&self, compiled: Compiled) -> Arc<Compiled> {
        let mut slot = self.current.write().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut *slot, Arc::new(compiled))
    }
}

/// The rules crate's skip reason for a body the buffer would not take.
pub(crate) fn skip_reason(r: buffer::SkipReason) -> crosswire_rules::SkipReason {
    use crosswire_rules::SkipReason as R;
    match r {
        buffer::SkipReason::TooLarge => R::TooLarge,
        buffer::SkipReason::ExpectContinue => R::ExpectContinue,
        buffer::SkipReason::Streaming => R::Streaming,
        buffer::SkipReason::Encoded => R::Encoded,
        buffer::SkipReason::Budget => R::Budget,
    }
}

/// Runs the body rules of `side` on a whole body: inline for a small body
/// under cheap rules, on the blocking pool past [`INLINE_BODY_RULES`] or
/// when the rules' compiled charge reaches [`INLINE_BODY_CHARGE`]. A pass
/// that panics leaves the body unchanged (fail-open).
pub(crate) async fn apply_body(
    rules: &Arc<Compiled>,
    body: Bytes,
    side: Side,
    scope: ScopeState,
    hold_limit: u64,
) -> BodyOut {
    let limit = usize::try_from(hold_limit).unwrap_or(usize::MAX);
    if body.len() <= INLINE_BODY_RULES && rules.body_charge(side) < INLINE_BODY_CHARGE {
        return rules.apply_body(&body, side, scope, limit);
    }
    let set = Arc::clone(rules);
    let input = body.clone();
    match tokio::task::spawn_blocking(move || set.apply_body(&input, side, scope, limit)).await {
        Ok(out) => out,
        Err(e) => {
            tracing::debug!(error = %e, "body rule pass did not complete");
            BodyOut {
                body,
                changes: Vec::new(),
                per_rule: Vec::new(),
            }
        }
    }
}
