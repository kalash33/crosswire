//! Engine micro-benchmarks (spec §6): 20 header rules on a 1 KiB head
//! (< 25 µs), 5 regex body rules on 64 KiB (< 1 ms), and pathological
//! patterns on 1 and 4 MiB (< 250 ms at 4 MiB, time(4 MiB)/time(1 MiB) ≤ 5).
#![allow(missing_docs)]
use std::hint::black_box;

use bytes::Bytes;
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion};
use crosswire_h1::{Parser, ParserConfig, Progress, RawMessage};
use crosswire_model::ScopeState;
use crosswire_rules::{
    AppliesTo, Compiled, Matcher, Rule, RuleLimits, RuleOutcome, RuleSet, Side, Target,
};
use ulid::Ulid;

fn rule(n: u128, target: Target, matcher: Matcher, replace: &str) -> Rule {
    Rule {
        id: Ulid(n),
        name: String::new(),
        enabled: true,
        target,
        matcher,
        replace: replace.to_owned(),
        applies_to: AppliesTo::InScope,
        comment: String::new(),
    }
}

fn literal(text: &str) -> Matcher {
    Matcher::Literal {
        text: text.to_owned(),
        case_insensitive: false,
    }
}

fn regex(pattern: &str) -> Matcher {
    Matcher::Regex {
        pattern: pattern.to_owned(),
        case_insensitive: false,
    }
}

fn compile(rules: Vec<Rule>) -> Compiled {
    RuleSet {
        enabled: true,
        rules,
    }
    .compile(&RuleLimits::default())
    .expect("bench set compiles")
}

/// A browser-like request head of about 1 KiB.
fn head_1k() -> RawMessage {
    let mut head = String::from(
        "GET /app/search?q=rust&page=2 HTTP/1.1\r\n\
         Host: www.example.com\r\n\
         User-Agent: Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36\r\n\
         Accept: text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8\r\n\
         Accept-Language: en-US,en;q=0.9\r\n\
         Accept-Encoding: gzip, deflate, br\r\n\
         Connection: keep-alive\r\n\
         Referer: https://www.example.com/app/home\r\n\
         Cookie: session=0123456789abcdef0123456789abcdef; theme=dark; consent=yes; tracking=off\r\n\
         Upgrade-Insecure-Requests: 1\r\n\
         Sec-Fetch-Dest: document\r\n\
         Sec-Fetch-Mode: navigate\r\n\
         Sec-Fetch-Site: same-origin\r\n\
         Sec-Fetch-User: ?1\r\n\
         Cache-Control: max-age=0\r\n\
         Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.c2lnbmF0dXJl\r\n\
         X-Requested-With: XMLHttpRequest\r\n",
    );
    while head.len() < 1000 {
        head.push_str("X-Pad: padding-padding-padding\r\n");
    }
    head.push_str("\r\n");
    let bytes = head.into_bytes();
    let step = Parser::request(&ParserConfig::default())
        .feed(&bytes)
        .expect("head parses");
    match step.event {
        Progress::Head(m) => m,
        _ => panic!("no head"),
    }
}

/// Twenty header rules, literal and regex; six of them hit (one adds a line).
fn header_rules() -> Vec<Rule> {
    let t = || Target::RequestHeader;
    vec![
        rule(1, t(), literal("Chrome/126.0.0.0"), "Chrome/127.0.0.0"),
        rule(
            2,
            t(),
            regex(r"^Cookie: .*tracking=off"),
            "Cookie: tracking=on",
        ),
        rule(3, t(), literal("X-Not-Present"), "x"),
        rule(4, t(), regex(r"(?i)^x-forwarded-for:.*$"), ""),
        rule(5, t(), literal("theme=light"), "theme=dark"),
        rule(
            6,
            t(),
            regex(r"^Sec-Fetch-Site: (\S+)$"),
            "Sec-Fetch-Site: none",
        ),
        rule(7, t(), literal("Proxy-Connection"), "x"),
        rule(8, t(), regex(r"^Authorization: Basic .*$"), ""),
        rule(9, t(), literal("If-None-Match"), "x"),
        rule(10, t(), regex(r"^Origin: https?://evil\."), "x"),
        rule(11, t(), literal("gzip, deflate, br"), "identity"),
        rule(12, t(), regex(r"(?i)^dnt: 1$"), ""),
        rule(13, t(), literal("X-Debug"), "x"),
        rule(14, t(), regex(r"^X-Api-Key: [0-9a-f]{32}$"), ""),
        rule(15, t(), literal("Pragma: no-cache"), ""),
        rule(
            16,
            t(),
            regex(r"^Accept-Language: (\w+)-\w+"),
            "Accept-Language: $1",
        ),
        rule(17, t(), literal("Range: bytes"), "x"),
        rule(18, t(), regex(r"^If-Modified-Since: .*$"), ""),
        rule(19, t(), literal("TE: trailers"), ""),
        rule(20, t(), literal(""), "X-Added: 1"),
    ]
}

/// Five regex body rules over HTML-ish text.
fn body_rules() -> Vec<Rule> {
    let t = || Target::ResponseBody;
    vec![
        rule(1, t(), regex(r#"(?i)<script[^>]*src="[^"]*""#), "<script"),
        rule(2, t(), regex(r#"integrity="sha\d+-[A-Za-z0-9+/=]+""#), ""),
        rule(
            3,
            t(),
            regex(r"\bapi\.example\.com\b"),
            "api.staging.example.com",
        ),
        rule(4, t(), regex(r#""isAdmin":\s*false"#), r#""isAdmin": true"#),
        rule(5, t(), regex(r"(?i)nonce-[a-z0-9]{16}"), "nonce-0"),
    ]
}

fn body_64k() -> Bytes {
    let chunk = r#"<div class="item"><a href="https://api.example.com/v1/items/42">item</a> <script src="/static/app.js" integrity="sha384-AbCdEf0123456789+/=="></script> {"isAdmin": false, "nonce": "nonce-abcdef0123456789"} lorem ipsum dolor sit amet</div>
"#;
    let mut s = String::with_capacity(64 * 1024 + chunk.len());
    while s.len() < 64 * 1024 {
        s.push_str(chunk);
    }
    s.truncate(64 * 1024);
    Bytes::from(s)
}

fn bench(c: &mut Criterion) {
    let cfg = ParserConfig::default();

    let head = head_1k();
    assert!((1000..1200).contains(&head.bytes().len()));
    let heads = compile(header_rules());
    let out = heads.apply_head(&head, Side::Request, ScopeState::In, &cfg, None);
    let applied = out
        .per_rule
        .iter()
        .filter(|r| matches!(r.outcome, RuleOutcome::Applied { .. }))
        .count();
    assert_eq!(out.per_rule.len(), 20);
    assert_eq!(applied, 6, "{:?}", out.per_rule);
    c.bench_function("head: 20 header rules, 1 KiB head", |b| {
        b.iter(|| {
            black_box(heads.apply_head(black_box(&head), Side::Request, ScopeState::In, &cfg, None))
        })
    });

    let body = body_64k();
    let bodies = compile(body_rules());
    let out = bodies.apply_body(&body, Side::Response, ScopeState::In, 4 << 20);
    assert!(out
        .per_rule
        .iter()
        .all(|r| matches!(r.outcome, RuleOutcome::Applied { .. })));
    c.bench_function("body: 5 regex rules, 64 KiB", |b| {
        b.iter(|| {
            black_box(bodies.apply_body(black_box(&body), Side::Response, ScopeState::In, 4 << 20))
        })
    });

    let mut group = c.benchmark_group("pathological");
    group.sample_size(10);
    for pattern in ["(a|aa)*c", ".*.*.*=", "x*"] {
        let set = compile(vec![rule(1, Target::ResponseBody, regex(pattern), "-")]);
        for mib in [1usize, 4] {
            let input = Bytes::from(vec![b'a'; mib << 20]);
            group.bench_with_input(
                BenchmarkId::new(pattern, format!("{mib} MiB")),
                &input,
                |b, input| {
                    b.iter(|| {
                        black_box(set.apply_body(
                            black_box(input),
                            Side::Response,
                            ScopeState::In,
                            4 << 20,
                        ))
                    })
                },
            );
        }
    }
    group.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
