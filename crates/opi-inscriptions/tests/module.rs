use std::future::Future;
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

use opi_core::{BlockView, History, InscriptionFeed, InscriptionGenesis, InscriptionMove, Module};
use opi_inscriptions::{
    CATCH_UP_GAP, ChainHeight, DB_VERSION, INDEXER_VERSION, InscriptionsConfig, InscriptionsModule,
    LOCATION_ONLY_DEPTH, address,
};
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, PgConnection, Row};

fn admin() -> PgConnectOptions {
    PgConnectOptions::new()
        .host("127.0.0.1")
        .port(5432)
        .username("alper")
        .database("postgres")
}

fn config(database: &str) -> InscriptionsConfig {
    InscriptionsConfig {
        db_user: "alper".into(),
        db_host: "127.0.0.1".into(),
        db_port: 5432,
        db_database: database.into(),
        db_password: None,
        db_ssl: false,
        network_type: "regtest".into(),
        history: History::Full,
    }
}

fn window_config(database: &str) -> InscriptionsConfig {
    InscriptionsConfig {
        history: History::Window,
        ..config(database)
    }
}

async fn connect(database: &str) -> PgConnection {
    PgConnection::connect_with(
        &PgConnectOptions::new()
            .host("127.0.0.1")
            .username("alper")
            .database(database),
    )
    .await
    .unwrap()
}

/// Runs `body` against a fresh database that is dropped afterwards, on
/// failure too.
async fn with_database<F, Fut>(prefix: &str, body: F)
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    if std::env::var("OPI_TEST_PG").as_deref() != Ok("1") {
        eprintln!("OPI_TEST_PG is not 1; skipping");
        return;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("opi_inscriptions_{prefix}_{}_{nanos}", std::process::id());
    let mut root = PgConnection::connect_with(&admin()).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut root)
        .await
        .unwrap();
    let result = tokio::spawn(body(name.clone())).await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(&mut root)
    .await
    .unwrap();
    if let Err(error) = result {
        std::panic::resume_unwind(error.into_panic());
    }
}

fn txid(byte: &str) -> String {
    byte.repeat(32)
}

fn id(byte: &str) -> String {
    format!("{}i0", txid(byte))
}

fn satpoint(byte: &str, vout: u32, offset: u64) -> String {
    format!("{}:{vout}:{offset}", txid(byte))
}

fn pk1() -> Vec<u8> {
    hex::decode(format!("0014{}", "11".repeat(20))).unwrap()
}

fn pk2() -> Vec<u8> {
    hex::decode(format!("5120{}", "22".repeat(32))).unwrap()
}

fn op_return() -> Vec<u8> {
    vec![0x6a]
}

fn create(byte: &str, seq: u32, number: i32, content_type: &[u8], at: String) -> InscriptionMove {
    InscriptionMove {
        inscription_id: id(byte),
        sequence_number: seq,
        genesis: Some(InscriptionGenesis {
            number,
            charms: 0,
            content_type: Some(content_type.to_vec()),
        }),
        satpoint: at,
        pkscript: pk1(),
    }
}

fn transfer(byte: &str, seq: u32, to: String, pkscript: Vec<u8>) -> InscriptionMove {
    InscriptionMove {
        inscription_id: id(byte),
        sequence_number: seq,
        genesis: None,
        satpoint: to,
        pkscript,
    }
}

fn view(height: u32, moves: Vec<InscriptionMove>) -> BlockView {
    BlockView {
        height,
        hash: format!("hash{height}"),
        time: 1_700_000_000 + height,
        inscriptions: InscriptionFeed {
            records: Vec::new(),
            infos: Default::default(),
        },
        runes: Default::default(),
        inscription_moves: moves,
    }
}

/// (inscription_id, outpoint, offset, address, last_moved_height) of every
/// entry, by sequence number, the address derived from the stored pkScript.
async fn entries(conn: &mut PgConnection) -> Vec<(String, String, i64, Option<String>, i32)> {
    sqlx::query(
        "SELECT inscription_id, encode(txid, 'hex') || ':' || vout, \"offset\", pkscript, \
         last_moved_height FROM inscriptions_entries ORDER BY sequence_number",
    )
    .fetch_all(conn)
    .await
    .unwrap()
    .into_iter()
    .map(|row| {
        let pkscript: Vec<u8> = row.get(3);
        (
            row.get(0),
            row.get(1),
            row.get(2),
            addr(&pkscript),
            row.get(4),
        )
    })
    .collect()
}

fn addr(pkscript: &[u8]) -> Option<String> {
    address(pkscript, "regtest")
}

/// Height 1 creates A and B; height 2 moves A twice and burns B; height 3
/// creates C and moves A again.
async fn three_blocks(module: &mut InscriptionsModule) {
    module
        .apply(&view(
            1,
            vec![
                create(
                    "aa",
                    0,
                    0,
                    b"text/plain;charset=utf-8",
                    satpoint("aa", 0, 0),
                ),
                create("bb", 1, -1, b"Image/PNG", satpoint("bb", 0, 0)),
            ],
        ))
        .await
        .unwrap();
    module
        .apply(&view(
            2,
            vec![
                transfer("aa", 0, satpoint("cc", 1, 5), pk2()),
                transfer("aa", 0, satpoint("dd", 0, 0), pk2()),
                transfer("bb", 1, satpoint("ee", 0, 0), op_return()),
            ],
        ))
        .await
        .unwrap();
    module
        .apply(&view(
            3,
            vec![
                create("ff", 2, 1, b"application/json", satpoint("ff", 0, 0)),
                transfer("aa", 0, satpoint("a1", 0, 330), pk1()),
            ],
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn lost_inscriptions_sit_at_the_null_outpoint() {
    with_database("lost", |name| async move {
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        let lost = |offset| format!("{}:4294967295:{offset}", txid("00"));
        let mut created = create("aa", 0, 0, b"text/plain", lost(7));
        created.pkscript = Vec::new();
        module
            .apply(&view(
                1,
                vec![
                    created,
                    create("bb", 1, 1, b"text/plain", satpoint("bb", 0, 0)),
                ],
            ))
            .await
            .unwrap();
        module
            .apply(&view(2, vec![transfer("bb", 1, lost(9), Vec::new())]))
            .await
            .unwrap();
        let mut conn = connect(&name).await;
        let rows: Vec<(String, i32, i64)> = sqlx::query_as(
            "SELECT inscription_id, vout, \"offset\" FROM inscriptions_entries \
             ORDER BY sequence_number",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(rows, vec![(id("aa"), -1, 7), (id("bb"), -1, 9)]);
    })
    .await;
}

#[tokio::test]
async fn moves_set_the_current_location_and_owner() {
    with_database("apply", |name| async move {
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        three_blocks(&mut module).await;
        let mut conn = connect(&name).await;
        assert_eq!(
            entries(&mut conn).await,
            vec![
                (id("aa"), format!("{}:0", txid("a1")), 330, addr(&pk1()), 3),
                (id("bb"), format!("{}:0", txid("ee")), 0, None, 2),
                (id("ff"), format!("{}:0", txid("ff")), 0, addr(&pk1()), 3),
            ]
        );
        let types: Vec<(Option<String>, Option<String>, i64, i32)> = sqlx::query_as(
            "SELECT content_type, media_type, \"number\", genesis_height \
             FROM inscriptions_entries ORDER BY sequence_number",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            types,
            vec![
                (
                    Some("text/plain;charset=utf-8".into()),
                    Some("text/plain".into()),
                    0,
                    1
                ),
                (Some("Image/PNG".into()), Some("image/png".into()), -1, 1),
                (
                    Some("application/json".into()),
                    Some("application/json".into()),
                    1,
                    3
                ),
            ]
        );
        let events: Vec<(i64, Option<i64>, String, String)> = sqlx::query_as(
            "SELECT id, prev_id, encode(txid, 'hex') || ':' || vout, encode(pkscript, 'hex') \
             FROM inscriptions_events ORDER BY id",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let ids: Vec<i64> = events.iter().map(|e| e.0).collect();
        assert_eq!(
            ids,
            vec![
                1 << 32,
                (1 << 32) + 1,
                2 << 32,
                (2 << 32) + 1,
                (2 << 32) + 2,
                3 << 32,
                (3 << 32) + 1
            ]
        );
        // A creation has no previous event; each transfer names the one it
        // moved the inscription from, in the same block or an earlier one.
        assert_eq!(events[0].1, None);
        assert_eq!(events[2].1, Some(1 << 32));
        assert_eq!(events[3].1, Some(2 << 32));
        assert_eq!(events[4].1, Some((1 << 32) + 1));
        assert_eq!(events[6].1, Some((2 << 32) + 1));
        assert_eq!(events[2].2, format!("{}:1", txid("cc")));
        assert_eq!(events[2].3, hex::encode(pk2()));
    })
    .await;
}

#[tokio::test]
async fn rollback_restores_the_prior_locations() {
    with_database("rollback", |name| async move {
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        three_blocks(&mut module).await;
        let mut conn = connect(&name).await;

        module.rollback_to(2).await.unwrap();
        assert_eq!(
            entries(&mut conn).await,
            vec![
                (id("aa"), format!("{}:0", txid("dd")), 0, addr(&pk2()), 2),
                (id("bb"), format!("{}:0", txid("ee")), 0, None, 2),
            ]
        );

        module.rollback_to(1).await.unwrap();
        assert_eq!(
            entries(&mut conn).await,
            vec![
                (id("aa"), format!("{}:0", txid("aa")), 0, addr(&pk1()), 1),
                (id("bb"), format!("{}:0", txid("bb")), 0, addr(&pk1()), 1),
            ]
        );
        assert_eq!(module.cursor().await.unwrap().unwrap().height, 1);
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM inscriptions_events")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(events, 2);

        // The replaced blocks apply again on top.
        module
            .apply(&view(
                2,
                vec![transfer("bb", 1, satpoint("b1", 0, 0), pk2())],
            ))
            .await
            .unwrap();
        assert_eq!(
            entries(&mut conn).await,
            vec![
                (id("aa"), format!("{}:0", txid("aa")), 0, addr(&pk1()), 1),
                (id("bb"), format!("{}:0", txid("b1")), 0, addr(&pk2()), 2),
            ]
        );
    })
    .await;
}

#[tokio::test]
async fn a_transfer_of_an_unknown_inscription_fails_the_block() {
    with_database("unknown", |name| async move {
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        let block = view(
            1,
            vec![
                create("aa", 0, 0, b"text/plain", satpoint("aa", 0, 0)),
                transfer("bb", 1, satpoint("cc", 0, 0), pk2()),
            ],
        );
        let error = module.apply(&block).await.unwrap_err();
        assert!(format!("{error:#}").contains("not stored"), "{error:#}");
        let mut conn = connect(&name).await;
        assert!(entries(&mut conn).await.is_empty());
        assert!(module.cursor().await.unwrap().is_none());
    })
    .await;
}

#[tokio::test]
async fn a_creation_moved_in_its_own_block_is_stored_at_its_last_location() {
    with_database("same_block", |name| async move {
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        module
            .apply(&view(
                1,
                vec![
                    create("aa", 0, 0, b"text/plain", satpoint("aa", 0, 0)),
                    transfer("aa", 0, satpoint("bb", 2, 7), pk2()),
                ],
            ))
            .await
            .unwrap();
        let mut conn = connect(&name).await;
        assert_eq!(
            entries(&mut conn).await,
            vec![(id("aa"), format!("{}:2", txid("bb")), 7, addr(&pk2()), 1)]
        );
        module.rollback_to(0).await.unwrap();
        assert!(entries(&mut conn).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn prune_keeps_every_event_and_drops_old_block_hashes() {
    with_database("prune", |name| async move {
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        three_blocks(&mut module).await;
        let mut conn = connect(&name).await;
        let before = event_ids(&mut conn).await;
        module.prune_below(3).await.unwrap();
        assert_eq!(event_ids(&mut conn).await, before);
        assert_eq!(module.cursor().await.unwrap().unwrap().height, 3);
        assert_eq!(module.block_hash(2).await.unwrap(), None);

        module
            .apply(&view(
                4,
                vec![transfer("bb", 1, satpoint("b1", 0, 0), pk2())],
            ))
            .await
            .unwrap();
        module.prune_below(4).await.unwrap();
        assert_eq!(event_ids(&mut conn).await.len(), before.len() + 1);

        // A rollback restores a location whose event lies below the pruned
        // window: B's burn at height 2.
        module.rollback_to(3).await.unwrap();
        assert_eq!(
            entries(&mut conn).await,
            vec![
                (id("aa"), format!("{}:0", txid("a1")), 330, addr(&pk1()), 3),
                (id("bb"), format!("{}:0", txid("ee")), 0, None, 2),
                (id("ff"), format!("{}:0", txid("ff")), 0, addr(&pk1()), 3),
            ]
        );
    })
    .await;
}

async fn event_ids(conn: &mut PgConnection) -> Vec<i64> {
    sqlx::query_scalar("SELECT id FROM inscriptions_events ORDER BY id")
        .fetch_all(conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_restart_drops_rows_above_the_cursor_and_refuses_another_network() {
    with_database("restart", |name| async move {
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        three_blocks(&mut module).await;
        let mut conn = connect(&name).await;
        sqlx::query("DELETE FROM inscriptions_block_hashes WHERE block_height = 3")
            .execute(&mut conn)
            .await
            .unwrap();
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        assert_eq!(module.cursor().await.unwrap().unwrap().height, 2);
        assert_eq!(entries(&mut conn).await.len(), 2);

        let mut other = config(&name);
        other.network_type = "signet".into();
        let error = InscriptionsModule::new(other, None).await.err().unwrap();
        assert!(
            format!("{error:#}").contains("holds network regtest"),
            "{error:#}"
        );
    })
    .await;
}

/// The event ids of the inscription with `seq`, oldest first.
async fn events_of(conn: &mut PgConnection, seq: i64) -> Vec<i64> {
    sqlx::query_scalar("SELECT id FROM inscriptions_events WHERE sequence_number = $1 ORDER BY id")
        .bind(seq)
        .fetch_all(conn)
        .await
        .unwrap()
}

/// Applies blocks `from..=to` without moves.
async fn empty_blocks(module: &mut InscriptionsModule, from: u32, to: u32) {
    for height in from..=to {
        module.apply(&view(height, Vec::new())).await.unwrap();
    }
}

/// Height 1 creates text A, image B and JSON C; height 2 moves all three;
/// height 3 moves A and B.
async fn mixed_blocks(module: &mut InscriptionsModule) {
    module
        .apply(&view(
            1,
            vec![
                create(
                    "aa",
                    0,
                    0,
                    b"text/plain;charset=utf-8",
                    satpoint("aa", 0, 0),
                ),
                create("bb", 1, 1, b"image/png", satpoint("bb", 0, 0)),
                create("cc", 2, 2, b"application/json", satpoint("cc", 0, 0)),
            ],
        ))
        .await
        .unwrap();
    module
        .apply(&view(
            2,
            vec![
                transfer("aa", 0, satpoint("a2", 0, 0), pk2()),
                transfer("bb", 1, satpoint("b2", 0, 0), pk2()),
                transfer("cc", 2, satpoint("c2", 0, 0), pk2()),
            ],
        ))
        .await
        .unwrap();
    module
        .apply(&view(
            3,
            vec![
                transfer("aa", 0, satpoint("a3", 0, 0), pk1()),
                transfer("bb", 1, satpoint("b3", 0, 0), pk1()),
            ],
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn text_and_json_transfers_leave_the_history_below_the_rollback_depth() {
    with_database("location_only", |name| async move {
        assert_eq!(LOCATION_ONLY_DEPTH, 1000);
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        mixed_blocks(&mut module).await;
        empty_blocks(&mut module, 4, 1002).await;
        let mut conn = connect(&name).await;
        // Height 1002 prunes height 2, whose transfers moved from creations.
        assert_eq!(
            events_of(&mut conn, 0).await,
            vec![1 << 32, 2 << 32, 3 << 32]
        );

        // Height 1003 prunes the text transfer that A's height 3 transfer
        // moved from; the image keeps every transfer.
        empty_blocks(&mut module, 1003, 1003).await;
        assert_eq!(events_of(&mut conn, 0).await, vec![1 << 32, 3 << 32]);
        assert_eq!(
            events_of(&mut conn, 1).await,
            vec![(1 << 32) + 1, (2 << 32) + 1, (3 << 32) + 1]
        );
        assert_eq!(
            events_of(&mut conn, 2).await,
            vec![(1 << 32) + 2, (2 << 32) + 2]
        );

        // A rollback within the depth finds the event a transfer moved from.
        module
            .apply(&view(
                1004,
                vec![transfer("aa", 0, satpoint("a4", 0, 0), pk2())],
            ))
            .await
            .unwrap();
        empty_blocks(&mut module, 1005, 2003).await;
        assert_eq!(
            events_of(&mut conn, 0).await,
            vec![1 << 32, 3 << 32, 1004 << 32]
        );
        module.rollback_to(1003).await.unwrap();
        assert_eq!(
            entries(&mut conn).await[0],
            (id("aa"), format!("{}:0", txid("a3")), 0, addr(&pk1()), 3)
        );

        // Once the transfer after it is that deep, the event goes.
        module
            .apply(&view(
                1004,
                vec![transfer("aa", 0, satpoint("a4", 0, 0), pk2())],
            ))
            .await
            .unwrap();
        empty_blocks(&mut module, 1005, 2004).await;
        assert_eq!(events_of(&mut conn, 0).await, vec![1 << 32, 1004 << 32]);
    })
    .await;
}

#[tokio::test]
async fn a_window_keeps_every_inscriptions_creation_and_latest_event() {
    with_database("window", |name| async move {
        let mut module = InscriptionsModule::new(window_config(&name), None)
            .await
            .unwrap();
        mixed_blocks(&mut module).await;
        empty_blocks(&mut module, 4, 1003).await;
        let mut conn = connect(&name).await;
        // The image loses its height 2 transfer like the text does.
        assert_eq!(events_of(&mut conn, 0).await, vec![1 << 32, 3 << 32]);
        assert_eq!(
            events_of(&mut conn, 1).await,
            vec![(1 << 32) + 1, (3 << 32) + 1]
        );
        assert_eq!(
            events_of(&mut conn, 2).await,
            vec![(1 << 32) + 2, (2 << 32) + 2]
        );

        // A rollback within the window finds the event a transfer moved from.
        module
            .apply(&view(
                1004,
                vec![transfer("bb", 1, satpoint("b4", 0, 0), pk2())],
            ))
            .await
            .unwrap();
        module.rollback_to(1003).await.unwrap();
        assert_eq!(
            entries(&mut conn).await[1],
            (id("bb"), format!("{}:0", txid("b3")), 0, addr(&pk1()), 3)
        );
    })
    .await;
}

#[tokio::test]
async fn a_full_database_switches_to_a_window_and_not_back() {
    with_database("to_window", |name| async move {
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        mixed_blocks(&mut module).await;
        empty_blocks(&mut module, 4, 1003).await;
        let mut conn = connect(&name).await;
        assert_eq!(events_of(&mut conn, 1).await.len(), 3);

        let mut module = InscriptionsModule::new(window_config(&name), None)
            .await
            .unwrap();
        assert_eq!(events_of(&mut conn, 0).await, vec![1 << 32, 3 << 32]);
        assert_eq!(
            events_of(&mut conn, 1).await,
            vec![(1 << 32) + 1, (3 << 32) + 1]
        );
        assert_eq!(
            events_of(&mut conn, 2).await,
            vec![(1 << 32) + 2, (2 << 32) + 2]
        );
        assert_eq!(secondary_indexes(&mut conn).await, ALL_SECONDARY);
        module
            .apply(&view(
                1004,
                vec![transfer("bb", 1, satpoint("b4", 0, 0), pk2())],
            ))
            .await
            .unwrap();
        module.rollback_to(1003).await.unwrap();
        assert_eq!(
            entries(&mut conn).await[1],
            (id("bb"), format!("{}:0", txid("b3")), 0, addr(&pk1()), 3)
        );

        // The history below the window is gone, so full history is refused.
        let error = InscriptionsModule::new(config(&name), None)
            .await
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("window"), "{error:#}");
    })
    .await;
}

#[tokio::test]
async fn a_full_history_database_migrates_to_location_only_text_and_json() {
    with_database("migrate", |name| async move {
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        mixed_blocks(&mut module).await;
        module
            .apply(&view(
                1002,
                vec![transfer("cc", 2, satpoint("c9", 0, 0), pk1())],
            ))
            .await
            .unwrap();
        let mut conn = connect(&name).await;
        // A db_version 2 database holds every event: the cursor moves to
        // 1004 without the blocks that would have pruned heights 3 and 4.
        for statement in [
            "INSERT INTO inscriptions_block_hashes (block_height, block_hash, block_time) \
             VALUES (1003, 'hash1003', now()), (1004, 'hash1004', now())",
            "UPDATE inscriptions_indexer_version \
             SET indexer_version = 'opi-inscriptions v2.0.0', db_version = 2",
        ] {
            sqlx::query(statement).execute(&mut conn).await.unwrap();
        }
        assert_eq!(event_ids(&mut conn).await.len(), 9);

        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        // A's height 2 transfer is gone, its height 3 one is the latest; C's
        // height 2 transfer is what its height 1002 transfer moved from.
        assert_eq!(events_of(&mut conn, 0).await, vec![1 << 32, 3 << 32]);
        assert_eq!(
            events_of(&mut conn, 1).await,
            vec![(1 << 32) + 1, (2 << 32) + 1, (3 << 32) + 1]
        );
        assert_eq!(
            events_of(&mut conn, 2).await,
            vec![(1 << 32) + 2, (2 << 32) + 2, 1002 << 32]
        );
        let version: (String, i32) =
            sqlx::query_as("SELECT indexer_version, db_version FROM inscriptions_indexer_version")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(version, (INDEXER_VERSION.to_string(), DB_VERSION));
        assert_eq!(secondary_indexes(&mut conn).await, ALL_SECONDARY);
        let pk: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'inscriptions_events_pk')",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert!(pk);

        // The module goes on from the migrated database.
        module
            .apply(&view(
                1005,
                vec![transfer("aa", 0, satpoint("a5", 0, 0), pk2())],
            ))
            .await
            .unwrap();
        assert_eq!(
            events_of(&mut conn, 0).await,
            vec![1 << 32, 3 << 32, 1005 << 32]
        );
    })
    .await;
}

/// A chain whose height the test sets.
struct Chain(AtomicU32);

#[async_trait::async_trait]
impl ChainHeight for Chain {
    async fn height(&self) -> anyhow::Result<u32> {
        Ok(self.0.load(Ordering::SeqCst))
    }
}

fn chain(height: u32) -> Arc<Chain> {
    Arc::new(Chain(AtomicU32::new(height)))
}

/// The five location and history indexes the module drops while it catches
/// up, those of them the database holds.
async fn secondary_indexes(conn: &mut PgConnection) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT indexname::text FROM pg_indexes WHERE indexname IN \
         ('inscriptions_entries_outpoint_idx', 'inscriptions_entries_pkscript_sha256_seq_idx', \
          'inscriptions_entries_pkscript_sha256_media_seq_idx', \
          'inscriptions_events_sequence_number_id_idx', 'inscriptions_events_pkscript_sha256_id_idx') \
         ORDER BY indexname",
    )
    .fetch_all(conn)
    .await
    .unwrap()
}

const ALL_SECONDARY: [&str; 5] = [
    "inscriptions_entries_outpoint_idx",
    "inscriptions_entries_pkscript_sha256_media_seq_idx",
    "inscriptions_entries_pkscript_sha256_seq_idx",
    "inscriptions_events_pkscript_sha256_id_idx",
    "inscriptions_events_sequence_number_id_idx",
];

/// A pkScript of `len` bytes that Postgres cannot compress below the btree
/// key limit (2704 bytes), as mainnet block 978560 holds.
fn incompressible_script(len: usize) -> Vec<u8> {
    let mut state: u32 = 0x9e37_79b9;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect()
}

#[tokio::test]
async fn a_move_to_a_script_longer_than_a_btree_key_is_indexed() {
    with_database("long_script", |name| async move {
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        let mut conn = connect(&name).await;
        assert_eq!(secondary_indexes(&mut conn).await, ALL_SECONDARY);
        let long = incompressible_script(10_000);
        module
            .apply(&view(
                1,
                vec![
                    create("aa", 0, 0, b"image/png", satpoint("aa", 0, 0)),
                    transfer("aa", 0, satpoint("bb", 0, 0), long.clone()),
                ],
            ))
            .await
            .unwrap();
        let stored: Vec<u8> = sqlx::query_scalar(
            "SELECT pkscript FROM inscriptions_entries WHERE sequence_number = 0",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(stored, long);
        let received: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM inscriptions_events \
             WHERE sha256(pkscript) = sha256($1) AND pkscript = $1",
        )
        .bind(&long)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(received, 1);
    })
    .await;
}

#[tokio::test]
async fn a_media_type_longer_than_a_btree_key_is_indexed() {
    with_database("long_media_type", |name| async move {
        let mut module = InscriptionsModule::new(config(&name), None).await.unwrap();
        let mut conn = connect(&name).await;
        assert_eq!(secondary_indexes(&mut conn).await, ALL_SECONDARY);
        // lowercase hex of incompressible bytes: a media type Postgres
        // cannot compress below the btree key limit
        let long = hex::encode(incompressible_script(5_000)).into_bytes();
        module
            .apply(&view(
                1,
                vec![create("aa", 0, 0, &long, satpoint("aa", 0, 0))],
            ))
            .await
            .unwrap();
        let stored: i32 = sqlx::query_scalar(
            "SELECT length(media_type) FROM inscriptions_entries WHERE sequence_number = 0",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(stored, 10_000);
    })
    .await;
}

#[tokio::test]
async fn connecting_builds_the_media_type_index_an_existing_database_lacks() {
    with_database("media_reindex", |name| async move {
        drop(InscriptionsModule::new(config(&name), None).await.unwrap());
        let mut conn = connect(&name).await;
        sqlx::raw_sql("DROP INDEX inscriptions_entries_pkscript_sha256_media_seq_idx;")
            .execute(&mut conn)
            .await
            .unwrap();
        assert!(
            !secondary_indexes(&mut conn)
                .await
                .contains(&"inscriptions_entries_pkscript_sha256_media_seq_idx".to_string())
        );

        drop(InscriptionsModule::new(config(&name), None).await.unwrap());
        assert_eq!(secondary_indexes(&mut conn).await, ALL_SECONDARY);
        let definition: String = sqlx::query_scalar(
            "SELECT indexdef FROM pg_indexes \
             WHERE indexname = 'inscriptions_entries_pkscript_sha256_media_seq_idx'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert!(
            definition.ends_with("(sha256(pkscript), \"left\"(media_type, 256), sequence_number)"),
            "{definition}"
        );
    })
    .await;
}

#[tokio::test]
async fn connecting_replaces_the_raw_pkscript_indexes_with_hashed_ones() {
    with_database("pkscript_reindex", |name| async move {
        drop(InscriptionsModule::new(config(&name), None).await.unwrap());
        let mut conn = connect(&name).await;
        sqlx::raw_sql(
            "DROP INDEX inscriptions_entries_pkscript_sha256_seq_idx; \
             DROP INDEX inscriptions_events_pkscript_sha256_id_idx; \
             CREATE INDEX inscriptions_entries_pkscript_seq_idx \
                 ON public.inscriptions_entries USING btree (pkscript, sequence_number); \
             CREATE INDEX inscriptions_events_pkscript_id_idx \
                 ON public.inscriptions_events USING btree (pkscript, id);",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        drop(InscriptionsModule::new(config(&name), None).await.unwrap());
        assert_eq!(secondary_indexes(&mut conn).await, ALL_SECONDARY);
        let raw: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_indexes WHERE indexname IN \
             ('inscriptions_entries_pkscript_seq_idx', 'inscriptions_events_pkscript_id_idx')",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(raw, 0);
    })
    .await;
}

#[tokio::test]
async fn a_module_far_behind_the_chain_indexes_without_the_secondary_indexes() {
    with_database("catch_up", |name| async move {
        let tip = CATCH_UP_GAP + 5;
        let mut module = InscriptionsModule::new(config(&name), Some(chain(tip)))
            .await
            .unwrap();
        let mut conn = connect(&name).await;
        assert!(secondary_indexes(&mut conn).await.is_empty());

        // Moves and rollbacks read only primary keys.
        three_blocks(&mut module).await;
        assert!(secondary_indexes(&mut conn).await.is_empty());
        module.rollback_to(2).await.unwrap();
        assert_eq!(
            entries(&mut conn).await,
            vec![
                (id("aa"), format!("{}:0", txid("dd")), 0, addr(&pk2()), 2),
                (id("bb"), format!("{}:0", txid("ee")), 0, None, 2),
            ]
        );

        // A block within the rollback depth of the chain's tip builds them
        // before it is written.
        let near = tip - 999;
        module
            .apply(&view(
                near,
                vec![transfer("aa", 0, satpoint("a2", 0, 0), pk1())],
            ))
            .await
            .unwrap();
        assert_eq!(secondary_indexes(&mut conn).await, ALL_SECONDARY);
        assert_eq!(
            entries(&mut conn).await[0],
            (
                id("aa"),
                format!("{}:0", txid("a2")),
                0,
                addr(&pk1()),
                near as i32
            )
        );
    })
    .await;
}

#[tokio::test]
async fn a_restart_near_the_chain_tip_builds_the_missing_indexes() {
    with_database("catch_up_restart", |name| async move {
        let far = chain(CATCH_UP_GAP + 5);
        let mut module = InscriptionsModule::new(config(&name), Some(far.clone()))
            .await
            .unwrap();
        three_blocks(&mut module).await;
        let mut conn = connect(&name).await;
        assert!(secondary_indexes(&mut conn).await.is_empty());

        // Still far behind: a restart leaves them dropped.
        InscriptionsModule::new(config(&name), Some(far.clone()))
            .await
            .unwrap();
        assert!(secondary_indexes(&mut conn).await.is_empty());

        far.0.store(3 + CATCH_UP_GAP, Ordering::SeqCst);
        InscriptionsModule::new(config(&name), Some(far))
            .await
            .unwrap();
        assert_eq!(secondary_indexes(&mut conn).await, ALL_SECONDARY);
    })
    .await;
}

#[tokio::test]
async fn a_module_without_a_chain_keeps_every_index() {
    with_database("no_chain", |name| async move {
        let far = chain(CATCH_UP_GAP + 5);
        let mut module = InscriptionsModule::new(config(&name), Some(far))
            .await
            .unwrap();
        three_blocks(&mut module).await;
        InscriptionsModule::new(config(&name), None).await.unwrap();
        let mut conn = connect(&name).await;
        assert_eq!(secondary_indexes(&mut conn).await, ALL_SECONDARY);
    })
    .await;
}
