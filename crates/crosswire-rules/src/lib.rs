//! Match-and-replace rules for Crosswire: ordered, scoped, individually
//! switchable rules that rewrite request and response start lines, header
//! lines and bodies in the proxy.
//!
//! This crate is pure: no I/O and no async runtime. It holds
//!
//! - the rule model ([`RuleSet`], [`Rule`], [`Target`], [`Matcher`],
//!   [`AppliesTo`]);
//! - the persisted v1 document ([`parse_document`], [`document_to_string`]),
//!   which is both the project's `match_replace` setting and the
//!   import/export file;
//! - the Burp Suite import ([`from_burp`], [`is_burp_options`]), which maps
//!   a Burp options file's `proxy.match_replace_rules` onto native rules;
//! - the replacement [`Template`] (`$$`, `$N`, `${N}`; `${ident}` is reserved
//!   for variables, D6);
//! - validation ([`validate`], [`RuleLimits`], [`ErrorCode`]) and compilation
//!   ([`RuleSet::compile`] into a [`Compiled`] set with a per-target index, the
//!   fast-path [`TargetMask`] and per-rule [`RuleStats`]);
//! - applying a compiled set ([`Compiled::apply_head`],
//!   [`Compiled::apply_body`]) under hit and output caps, with the framing
//!   fix-ups ([`content_length_fixup`], [`rechunk_single`]) and the diff
//!   replay contract ([`replay_forward`], [`undo_reverse`]);
//! - a dry run of every stage on one whole message ([`Compiled::preview`]),
//!   the engine behind the rule-test endpoint.
//!
//! Regexes are `regex::bytes` (linear time) built under fixed limits: 1 MiB
//! compiled size, 2 MiB lazy-DFA cache and nesting depth 64 per rule, 16 MiB
//! for the enabled rules together (D11).

mod apply;
mod burp;
mod compile;
mod document;
mod fixup;
mod model;
mod preview;
mod template;
mod validate;

pub use apply::{
    body_rules_apply, is_diffs_truncated, offset_changes, replay_forward, undo_reverse, BodyOut,
    RuleOutcome, RuleReport, StageOut, DIFFS_TRUNCATED, MAX_POSITION_ONLY_CHANGES,
};
pub use burp::{from_burp, is_burp_options, BurpImport, BurpSkip};
pub use compile::{
    Compiled, CompiledRule, RuleStats, SkipReason, SkippedCounts, StatsSnapshot, TargetMask,
};
pub use document::{
    document_to_string, parse_document, DocumentError, DOCUMENT_FORMAT, DOCUMENT_VERSION,
};
pub use fixup::{content_length_fixup, rechunk_single};
pub use model::{AppliesTo, Matcher, Part, Rule, RuleSet, Side, Target};
pub use preview::{Preview, PreviewError, PreviewInput};
pub use template::{Piece, Template, TemplateError, MAX_GROUP};
pub use validate::{validate, ErrorCode, RuleError, RuleLimits};
