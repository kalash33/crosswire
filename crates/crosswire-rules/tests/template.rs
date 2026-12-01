//! The replacement template parser (D6): `$$`, `$N`, `${N}` (0-99),
//! `${ident}` reserved, any other `$` literal.

use crosswire_rules::{Piece, Template, TemplateError};

fn pieces(s: &str) -> Vec<Piece> {
    Template::parse(s).expect("parses").pieces().to_vec()
}

fn lit(s: &str) -> Piece {
    Piece::Literal(s.as_bytes().to_vec())
}

#[test]
fn dollar_dollar_is_a_literal_dollar() {
    assert_eq!(pieces("a$$b"), vec![lit("a$b")]);
    assert_eq!(pieces("$$1"), vec![lit("$1")]);
}

#[test]
fn dollar_digit_is_a_group() {
    assert_eq!(pieces("x$1y"), vec![lit("x"), Piece::Group(1), lit("y")]);
    assert_eq!(pieces("$0"), vec![Piece::Group(0)]);
}

#[test]
fn bare_group_takes_at_most_two_digits() {
    assert_eq!(pieces("$12"), vec![Piece::Group(12)]);
    assert_eq!(pieces("$123"), vec![Piece::Group(12), lit("3")]);
}

#[test]
fn braced_group() {
    assert_eq!(pieces("${12}0"), vec![Piece::Group(12), lit("0")]);
    assert_eq!(pieces("${99}"), vec![Piece::Group(99)]);
    assert_eq!(Template::parse("${12}").unwrap().max_group(), Some(12));
}

#[test]
fn braced_group_above_99_is_refused() {
    assert_eq!(
        Template::parse("${100}"),
        Err(TemplateError::GroupOutOfRange { group: 100 })
    );
}

#[test]
fn braced_ident_is_reserved_for_variables() {
    assert_eq!(
        Template::parse("a${x}b"),
        Err(TemplateError::VariablesNotSupported {
            name: "x".to_owned()
        })
    );
    assert!(matches!(
        Template::parse("${session_token}"),
        Err(TemplateError::VariablesNotSupported { .. })
    ));
}

#[test]
fn trailing_dollar_is_literal() {
    assert_eq!(pieces("cost$"), vec![lit("cost$")]);
    assert_eq!(pieces("$"), vec![lit("$")]);
}

#[test]
fn dollar_before_a_non_digit_is_literal() {
    assert_eq!(pieces("$a"), vec![lit("$a")]);
    assert_eq!(pieces("${"), vec![lit("${")]);
    assert_eq!(pieces("${x"), vec![lit("${x")]);
    assert_eq!(pieces("${x-y}"), vec![lit("${x-y}")]);
    assert_eq!(pieces("${}"), vec![lit("${}")]);
}

#[test]
fn empty_template_has_no_pieces() {
    let t = Template::parse("").unwrap();
    assert!(t.is_empty());
    assert_eq!(t.max_group(), None);
}

#[test]
fn expand_substitutes_groups() {
    let re = regex::bytes::Regex::new(r"(\w+)=(\w+)").unwrap();
    let caps = re.captures(b"k=v").unwrap();
    let mut out = Vec::new();
    Template::parse("$2=$1;$$;${0};$9")
        .unwrap()
        .expand(&caps, &mut out);
    assert_eq!(out, b"v=k;$;k=v;");
}
