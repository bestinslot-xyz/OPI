//! The brc20 routes' response shaping. Expected values are node's output
//! for the same lines of the Node API's brc20 routes.

use {
    super::*,
    crate::{js::json_stringify, qs::parse_query},
};

/// The hash of `(pkscript, tick, overall, available)` rows, then
/// `(wallet, ticker, balance)` rows, each in the order the route reads them.
fn balances_hash(
    brc20: &[(&str, &str, &str, &str)],
    prog: &[(&str, &str, &str)],
) -> anyhow::Result<String> {
    let mut hash = BalancesHash::default();
    for &(pkscript, tick, overall, available) in brc20 {
        hash.brc20(pkscript, tick, overall, available)?;
    }
    hash.end_table();
    for &(wallet, ticker, balance) in prog {
        hash.brc20_prog(wallet, ticker, balance)?;
    }
    Ok(hash.finish())
}

#[test]
fn the_balances_hash_is_nodes() {
    // node: the route's sort, join and sha256 on these rows
    let rows = [
        ("a", "\u{e000}", "1", "1"),
        ("a", "y", "3", "3"),
        // UTF-16 order puts the surrogate pair before U+E000
        ("a", "\u{1F600}", "2", "1"),
        ("a", "\u{e9}", "00012", "7"),
        ("b", "x", "10", "5"),
        ("c", "q", "NaN", "0"),
    ];
    assert_eq!(
        balances_hash(&rows, &[]).unwrap(),
        "fa7b8d23701083f50216b744c5e0286d61be862e15da1170819ab5f47310b645"
    );
    // no rows: the hash of ''
    assert_eq!(
        balances_hash(&[], &[]).unwrap(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn the_balances_hash_appends_the_brc20_prog_balances() {
    // BRC-20 rows, then `|` and the BRC2.0 rows by wallet then ticker; the
    // first wallet sorts before the last pkscript
    assert_eq!(
        balances_hash(
            &[("a", "y", "3", "3"), ("b", "x", "10", "5")],
            &[("0xa", "usdt", "7"), ("0xb", "abc", "5")],
        )
        .unwrap(),
        "100435d1a6ce852f4abc1e58321d523ad4c57c917695e1960e0cbc6ffaa9bce6"
    );
    // BRC2.0 only: no leading separator
    assert_eq!(
        balances_hash(&[], &[("0xa", "usdt", "7")]).unwrap(),
        "b49cd8d2cc715b42ad66000db665de30b8e319041f856d519ecb1cdc69813616"
    );
}

#[test]
fn the_balances_hash_refuses_owners_out_of_order() {
    let rows = [("b", "x", "1", "1"), ("a", "x", "1", "1")];
    assert!(balances_hash(&rows, &[]).is_err());
}

#[test]
fn holders_sort_by_parsed_balance_and_drop_zeros() {
    let rows: Vec<JsObject> = [
        ("a", "5"),
        ("b", "0"),
        ("c", "12"),
        // parseInt gives the same double for both, so they keep their order
        ("d", "123456789012345678901234"),
        ("e", "123456789012345678901235"),
        ("f", "5"),
        ("g", "NaN"),
        ("h", "-3"),
    ]
    .into_iter()
    .map(|(p, balance)| js_object! { "p" => p, "overall_balance" => balance })
    .collect();
    let order: String = order_holders(rows)
        .unwrap()
        .iter()
        .map(|row| row.get("p").as_str().unwrap().to_string())
        .collect();
    // node: "decafgh"
    assert_eq!(order, "decafgh");
}

#[test]
fn event_fields_are_set_as_assignments_do() {
    let mut event = pg_json::text(oid::JSONB, Some(r#"{"tick": "x", "event_type": 9}"#)).unwrap();
    add_event_fields(&mut event, "mint-inscribe".into(), "abci0".into()).unwrap();
    // an existing key keeps its place
    assert_eq!(
        json_stringify(&event).unwrap(),
        r#"{"tick":"x","event_type":"mint-inscribe","inscription_id":"abci0"}"#
    );
    // an unknown event type is undefined, which JSON.stringify leaves out
    let mut event = pg_json::text(oid::JSONB, Some("{}")).unwrap();
    add_event_fields(&mut event, JsValue::Undefined, "abci0".into()).unwrap();
    assert_eq!(
        json_stringify(&event).unwrap(),
        r#"{"inscription_id":"abci0"}"#
    );
    // an array or a primitive is left as it is
    for (text, expected) in [("[1, 2]", "[1,2]"), (r#""s""#, r#""s""#), ("5", "5")] {
        let mut event = pg_json::text(oid::JSONB, Some(text)).unwrap();
        add_event_fields(&mut event, "x".into(), "y".into()).unwrap();
        assert_eq!(json_stringify(&event).unwrap(), expected);
    }
    // null throws, as `null.event_type = ...` does
    let mut event = pg_json::text(oid::JSONB, Some("null")).unwrap();
    let err = add_event_fields(&mut event, "x".into(), "y".into()).unwrap_err();
    assert_eq!(err.kind, "TypeError");
}

#[test]
fn event_entries_name_their_type() {
    let names = js_object! { "0" => "deploy-inscribe", "1" => "mint-inscribe" };
    let entry = event_entry(&names, Some(r#"{"a": 1}"#), 1, "ii0".into()).unwrap();
    assert_eq!(
        json_stringify(&entry).unwrap(),
        r#"{"a":1,"event_type":"mint-inscribe","inscription_id":"ii0"}"#
    );
    let entry = event_entry(&names, Some(r#"{"a": 1}"#), 7, "ii0".into()).unwrap();
    assert_eq!(
        json_stringify(&entry).unwrap(),
        r#"{"a":1,"inscription_id":"ii0"}"#
    );
}

#[test]
fn the_tokens_page_follows_the_routes_coercions() {
    let page = |query: &str| explorer_tokens_page(&parse_query(Some(query)));
    // (q, offset, ascending); node evaluated the same lines
    for (query, q, offset, ascending) in [
        ("", "", 0.0, false),
        ("q=ord&items_count=50&order=asc", "ord", 50.0, true),
        ("order=ASC", "", 0.0, true),
        ("order=up&items_count=abc", "", 0.0, false),
        ("items_count=12abc", "", 12.0, false),
        ("items_count=-5", "", -5.0, false),
        ("items_count=1e21", "", 1.0, false),
        ("items_count=-0", "", 0.0, false),
        ("items_count=", "", 0.0, false),
        // a repeated key is an array: typeof is not 'string', and
        // parseInt reads its join
        ("q=a&q=b&items_count=3&items_count=4", "", 3.0, false),
        ("order=asc&order=asc", "", 0.0, false),
        ("order[a]=asc", "", 0.0, false),
    ] {
        let (got_q, got_offset, got_ascending) = page(query).unwrap();
        assert_eq!(
            (got_q.as_str(), got_offset, got_ascending),
            (q, offset, ascending),
            "{query}"
        );
    }
    // String(x) on an object with its own toString throws
    assert!(page("order[toString]=x").is_err());
}
