//! Compiling a [`RuleSet`]: regexes under fixed limits, a per-target index,
//! the fast-path [`TargetMask`] and per-rule counters.
//!
//! # Limits (D11)
//!
//! Every rule, literal or regex, compiles to a `regex::bytes::Regex` (linear
//! time: no backtracking, look-around or backreferences) with `size_limit`
//! 1 MiB, `dfa_size_limit` 2 MiB and `nest_limit` 64. The product spec's
//! single-regex figure (10 MiB) times 256 rules would be 2.5 GiB, so the
//! enabled rules of a set are also capped together at 16 MiB.
//!
//! The `regex` crate does not report a compiled size, so each rule is charged
//! the smallest power of two from 4 KiB up to 1 MiB that it compiles under:
//! an upper bound within twice its real size. A literal costs 4 KiB, so 256
//! of them use 1 MiB; one Unicode `\w` costs about 64 KiB. Disabled rules are
//! compiled to report their errors but are not charged.

use core::ops::{BitOr, BitOrAssign};
use core::sync::atomic::{AtomicU64, Ordering};

use crosswire_model::ScopeState;
use regex::bytes::{Regex, RegexBuilder};
use ulid::Ulid;

use crate::model::{AppliesTo, Matcher, Part, RuleSet, Side, Target};
use crate::template::Template;
use crate::validate::{check_count, check_rules, ErrorCode, RuleError, RuleLimits};

/// The first step of the compiled-size ladder a rule is charged against;
/// each further step doubles, up to the per-rule limit.
const FIRST_CHARGE: usize = 4 << 10;

pub(crate) enum BuildError {
    Invalid(String),
    TooBig,
}

/// Builds the regex for a matcher and returns it with its set charge.
pub(crate) fn build_regex(
    matcher: &Matcher,
    limits: &RuleLimits,
) -> Result<(Regex, usize), BuildError> {
    let (pattern, unicode, ci) = match matcher {
        Matcher::Literal {
            text,
            case_insensitive,
        } => (literal_pattern(text), false, *case_insensitive),
        Matcher::Regex {
            pattern,
            case_insensitive,
        } => (pattern.clone(), true, *case_insensitive),
        Matcher::Unsupported { .. } => {
            return Err(BuildError::Invalid("unsupported match type".to_owned()))
        }
    };
    let max = limits.regex_size_limit;
    let steps = core::iter::successors(Some(FIRST_CHARGE.min(max)), |s| {
        (*s < max).then(|| s.saturating_mul(2).min(max))
    });
    for size in steps {
        let built = RegexBuilder::new(&pattern)
            .unicode(unicode)
            .case_insensitive(ci)
            .size_limit(size)
            .dfa_size_limit(limits.regex_dfa_size_limit)
            .nest_limit(limits.regex_nest_limit)
            .build();
        match built {
            Ok(regex) => return Ok((regex, size)),
            Err(regex::Error::CompiledTooBig(_)) => continue,
            Err(e) => return Err(BuildError::Invalid(e.to_string())),
        }
    }
    Err(BuildError::TooBig)
}

/// A literal as a pattern: ASCII bytes escaped, every other byte as `\xHH`.
/// Compiled with Unicode off, so case-insensitivity folds ASCII letters only
/// and the match is on the text's exact UTF-8 bytes.
fn literal_pattern(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    let mut buf = [0u8; 4];
    for b in text.bytes() {
        if b.is_ascii() {
            out.push_str(&regex::escape(char::from(b).encode_utf8(&mut buf)));
        } else {
            out.push_str(&format!("\\x{b:02X}"));
        }
    }
    out
}

/// Which parts of one side's messages some rule wants, for the fast path.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TargetMask(u8);

impl TargetMask {
    /// No rule applies.
    pub const EMPTY: TargetMask = TargetMask(0);
    /// A start-line rule applies.
    pub const FIRST_LINE: TargetMask = TargetMask(1);
    /// A header rule applies.
    pub const HEADER: TargetMask = TargetMask(2);
    /// A body rule applies.
    pub const BODY: TargetMask = TargetMask(4);

    /// The bit for a message part.
    pub const fn of(part: Part) -> TargetMask {
        match part {
            Part::FirstLine => Self::FIRST_LINE,
            Part::Header => Self::HEADER,
            Part::Body => Self::BODY,
        }
    }

    /// Whether no rule applies.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Whether every bit of `other` is set.
    pub const fn contains(self, other: TargetMask) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether a start-line or header rule applies.
    pub const fn wants_head(self) -> bool {
        self.0 & (Self::FIRST_LINE.0 | Self::HEADER.0) != 0
    }

    /// Whether a body rule applies.
    pub const fn wants_body(self) -> bool {
        self.0 & Self::BODY.0 != 0
    }
}

impl BitOr for TargetMask {
    type Output = TargetMask;
    fn bitor(self, rhs: TargetMask) -> TargetMask {
        TargetMask(self.0 | rhs.0)
    }
}

impl BitOrAssign for TargetMask {
    fn bitor_assign(&mut self, rhs: TargetMask) {
        self.0 |= rhs.0;
    }
}

/// Why a rule did not run on a message (spec §3.4).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum SkipReason {
    /// The body is larger than the buffer limit, or spilled past it.
    TooLarge,
    /// The body has a `Content-Encoding` other than `identity` (D3).
    Encoded,
    /// The body streams (chunked request, event stream, multipart-replace).
    Streaming,
    /// The request waits for `100 Continue`.
    ExpectContinue,
    /// The in-flight budget refused the buffer.
    Budget,
}

/// Per-rule counters since the set was compiled (spec §4.4). Not persisted;
/// a recompile starts them again at zero.
#[derive(Debug, Default)]
pub struct RuleStats {
    hits: AtomicU64,
    messages: AtomicU64,
    failed: AtomicU64,
    capped: AtomicU64,
    skipped: [AtomicU64; 5],
}

/// Skip counts by reason.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SkippedCounts {
    /// [`SkipReason::TooLarge`].
    pub too_large: u64,
    /// [`SkipReason::Encoded`].
    pub encoded: u64,
    /// [`SkipReason::Streaming`].
    pub streaming: u64,
    /// [`SkipReason::ExpectContinue`].
    pub expect_continue: u64,
    /// [`SkipReason::Budget`].
    pub budget: u64,
}

/// A point-in-time copy of a rule's [`RuleStats`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct StatsSnapshot {
    /// Replacements made, over every message.
    pub hits: u64,
    /// Messages the rule changed.
    pub messages: u64,
    /// Messages where the rule's output was discarded (did not re-parse).
    pub failed: u64,
    /// Messages where the rule hit a cap and left the input unchanged.
    pub capped: u64,
    /// Messages the rule did not run on, by reason.
    pub skipped: SkippedCounts,
}

impl RuleStats {
    /// The rule changed one message with `hits` replacements.
    pub fn record_applied(&self, hits: u32) {
        self.hits.fetch_add(u64::from(hits), Ordering::Relaxed);
        self.messages.fetch_add(1, Ordering::Relaxed);
    }

    /// The rule's output on one message was discarded.
    pub fn record_failed(&self) {
        self.failed.fetch_add(1, Ordering::Relaxed);
    }

    /// The rule hit a cap on one message.
    pub fn record_capped(&self) {
        self.capped.fetch_add(1, Ordering::Relaxed);
    }

    /// The rule did not run on one message.
    pub fn record_skipped(&self, reason: SkipReason) {
        let i = match reason {
            SkipReason::TooLarge => 0,
            SkipReason::Encoded => 1,
            SkipReason::Streaming => 2,
            SkipReason::ExpectContinue => 3,
            SkipReason::Budget => 4,
        };
        self.skipped[i].fetch_add(1, Ordering::Relaxed);
    }

    /// Reads every counter.
    pub fn snapshot(&self) -> StatsSnapshot {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        StatsSnapshot {
            hits: get(&self.hits),
            messages: get(&self.messages),
            failed: get(&self.failed),
            capped: get(&self.capped),
            skipped: SkippedCounts {
                too_large: get(&self.skipped[0]),
                encoded: get(&self.skipped[1]),
                streaming: get(&self.skipped[2]),
                expect_continue: get(&self.skipped[3]),
                budget: get(&self.skipped[4]),
            },
        }
    }
}

/// One enabled, supported rule, ready to run.
#[derive(Debug)]
pub struct CompiledRule {
    id: Ulid,
    target: Target,
    applies_to: AppliesTo,
    regex: Regex,
    template: Template,
    stats: RuleStats,
}

impl CompiledRule {
    /// The rule's id.
    pub fn id(&self) -> Ulid {
        self.id
    }

    /// What the rule rewrites (never [`Target::Unsupported`]).
    pub fn target(&self) -> &Target {
        &self.target
    }

    /// Which exchanges the rule applies to.
    pub fn applies_to(&self) -> AppliesTo {
        self.applies_to
    }

    /// The compiled matcher (a literal is compiled as an escaped pattern).
    pub fn regex(&self) -> &Regex {
        &self.regex
    }

    /// The parsed replacement.
    pub fn template(&self) -> &Template {
        &self.template
    }

    /// The rule's counters.
    pub fn stats(&self) -> &RuleStats {
        &self.stats
    }
}

/// A compiled [`RuleSet`]. Immutable once built and `Send + Sync`; the relay
/// shares it behind an `Arc` and swaps in a new one on every change.
#[derive(Debug, Default)]
pub struct Compiled {
    enabled: bool,
    rules: Vec<CompiledRule>,
    /// Indexes into `rules` per supported target, in list order.
    index: [Vec<usize>; 6],
    /// Per side: parts wanted by any rule (scope `In` or `Empty`).
    in_scope: [TargetMask; 2],
    /// Per side: parts wanted by `applies_to: all` rules (any other scope).
    any_scope: [TargetMask; 2],
    /// Per side: the compiled-size charges of the body rules, summed.
    body_charge: [usize; 2],
    /// The limits the set was compiled under; apply-time caps come from here.
    limits: RuleLimits,
}

impl RuleSet {
    /// Validates and compiles the set. Every error is reported, in document
    /// order; nothing is returned unless the whole set is valid.
    pub fn compile(&self, limits: &RuleLimits) -> Result<Compiled, Vec<RuleError>> {
        check_count(self, limits).map_err(|e| vec![e])?;
        let mut errors = Vec::new();
        let checked = check_rules(self, limits, &mut errors);

        let mut charged = 0usize;
        let mut out = Compiled {
            enabled: self.enabled,
            limits: limits.clone(),
            ..Compiled::default()
        };
        for (rule, checked) in self.rules.iter().zip(checked) {
            let Some(checked) = checked else { continue };
            if !rule.enabled {
                continue;
            }
            charged = charged.saturating_add(checked.charge);
            if charged > limits.set_size_limit {
                errors.push(RuleError {
                    rule_id: Some(rule.id),
                    field: "match.pattern",
                    code: ErrorCode::RegexTooBig,
                    message: format!(
                        "the enabled rules' patterns compile past the {} MiB set limit",
                        limits.set_size_limit >> 20
                    ),
                });
                continue;
            }
            let (Some(side), Some(part), Some(slot)) =
                (rule.target.side(), rule.target.part(), rule.target.index())
            else {
                continue;
            };
            let bit = TargetMask::of(part);
            out.in_scope[side.index()] |= bit;
            if rule.applies_to == AppliesTo::All {
                out.any_scope[side.index()] |= bit;
            }
            if part == Part::Body {
                let c = &mut out.body_charge[side.index()];
                *c = c.saturating_add(checked.charge);
            }
            out.index[slot].push(out.rules.len());
            out.rules.push(CompiledRule {
                id: rule.id,
                target: rule.target.clone(),
                applies_to: rule.applies_to,
                regex: checked.regex,
                template: checked.template,
                stats: RuleStats::default(),
            });
        }
        if errors.is_empty() {
            Ok(out)
        } else {
            Err(errors)
        }
    }
}

impl Compiled {
    /// The master switch.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The limits the set was compiled under (hit and body-growth caps
    /// apply at apply time).
    pub fn limits(&self) -> &RuleLimits {
        &self.limits
    }

    /// Which parts of a message on `side` with scope state `scope` some rule
    /// wants. Empty when the master switch is off. This is the relay's fast
    /// path: an empty mask means the message runs today's code.
    ///
    /// D14: an `in-scope` rule covers `In` and `Empty`; `Out`,
    /// `HostMismatch` and `Unknown` see only `all` rules.
    pub fn wants(&self, side: Side, scope: ScopeState) -> TargetMask {
        if !self.enabled {
            return TargetMask::EMPTY;
        }
        if AppliesTo::InScope.matches(scope) {
            self.in_scope[side.index()]
        } else {
            self.any_scope[side.index()]
        }
    }

    /// The compiled-size charges of the enabled body rules on `side`,
    /// summed (each rule is charged the smallest power of two from 4 KiB it
    /// compiles under; see the module docs).
    ///
    /// It bounds how much automaton a body pass may have to walk per byte:
    /// `regex` stays linear, but a large automaton (a counted repetition such
    /// as `a{4096}`) can make its lazy DFA give up and fall back to a
    /// simulation that costs about the automaton's size per byte, some
    /// hundreds of milliseconds on a 16 KiB body. The relay runs a body pass
    /// inline only while this charge is small (spec §3.4).
    pub fn body_charge(&self, side: Side) -> usize {
        self.body_charge[side.index()]
    }

    /// The enabled rules for one target, in list order (whatever their
    /// `applies_to`; callers filter with [`AppliesTo::matches`]).
    pub fn rules_for<'a>(&'a self, target: &Target) -> impl Iterator<Item = &'a CompiledRule> {
        let slots: &[usize] = match target.index() {
            Some(i) => &self.index[i],
            None => &[],
        };
        slots.iter().map(move |&i| &self.rules[i])
    }

    /// Every compiled rule, in list order.
    pub fn rules(&self) -> &[CompiledRule] {
        &self.rules
    }

    /// The counters of an enabled rule, or `None` for an unknown or disabled id.
    pub fn stats_of(&self, id: Ulid) -> Option<StatsSnapshot> {
        self.rules
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.stats.snapshot())
    }
}
