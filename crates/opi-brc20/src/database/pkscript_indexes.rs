//! The btree indexes that key a pkScript by its sha256. A script can be
//! longer than a btree key (2704 bytes, and the hex text columns hold twice
//! the bytes), so an index on the raw value fails the write of such a
//! script. Lookups match the hash, then the value.
//!
//! - `brc20_current_balances`: unique `(sha256(pkscript), tick)`, the balance
//!   upsert's conflict key and a wallet's balances.
//! - `brc20_historic_balances`: `(sha256(pkscript), tick, block_height DESC,
//!   id DESC)`, a wallet's latest balance of a ticker (the indexer's balance
//!   reads), its balances over every ticker, at a height, and its history.
//!   The snapshot indexes are in [`snapshot_indexes`].
//! - `brc20_event_parties`: unique `(sha256(pkscript), event_id)`, a wallet's
//!   events newest first and the parties' deletes.
//! - `brc20_unused_txes`: `sha256(current_holder_pkscript)`, a holder's
//!   unused transfers.
//!
//! The text columns hash their hex text as bytes (`pkscript::bytea`). The
//! indexes are in db_init.sql. On an existing database the start builds each
//! missing one with `CREATE INDEX CONCURRENTLY` before indexing, so writes go
//! on during the build, waiting for one another session is building, then
//! drops the raw-value indexes they replace.
//!
//! [`snapshot_indexes`]: super::snapshot_indexes

use {
    super::snapshot_indexes::{State, state},
    sqlx::{Pool, Postgres},
    std::time::{Duration, Instant},
};

/// The indexes by name with their `CREATE` statements, as in db_init.sql.
pub const INDEXES: [(&str, &str); 4] = [
    (
        "brc20_current_balances_pkscript_sha256_tick_idx",
        "CREATE UNIQUE INDEX IF NOT EXISTS brc20_current_balances_pkscript_sha256_tick_idx ON public.brc20_current_balances USING btree (sha256((pkscript)::bytea), tick)",
    ),
    (
        "brc20_historic_balances_pkscript_sha256_tick_height_id_idx",
        "CREATE INDEX IF NOT EXISTS brc20_historic_balances_pkscript_sha256_tick_height_id_idx ON public.brc20_historic_balances USING btree (sha256((pkscript)::bytea), tick, block_height DESC, id DESC)",
    ),
    (
        "brc20_event_parties_pkscript_sha256_event_id_idx",
        "CREATE UNIQUE INDEX IF NOT EXISTS brc20_event_parties_pkscript_sha256_event_id_idx ON public.brc20_event_parties USING btree (sha256(pkscript), event_id)",
    ),
    (
        "brc20_unused_txes_pkscript_sha256_idx",
        "CREATE INDEX IF NOT EXISTS brc20_unused_txes_pkscript_sha256_idx ON public.brc20_unused_txes USING btree (sha256((current_holder_pkscript)::bytea))",
    ),
];

/// The raw-value indexes the hashed ones replace, dropped once those are
/// valid. `brc20_event_parties_pk` is the primary key constraint of that
/// name.
pub const RAW: [&str; 4] = [
    "brc20_current_balances_pkscript_tick_idx",
    "brc20_historic_balances_pkscript_tick_block_height_idx",
    "brc20_event_parties_pk",
    "brc20_unused_txes_pkscript_idx",
];

/// How often a start waiting on another session's build looks again.
const BUILD_POLL: Duration = Duration::from_secs(10);

/// Builds each missing index, then drops the raw ones. An invalid index left
/// by a build that ended is dropped and built again.
pub async fn ensure(pool: &Pool<Postgres>) -> Result<(), sqlx::Error> {
    for (name, sql) in INDEXES {
        loop {
            match state(pool, name).await? {
                State::Valid => break,
                State::Building => {
                    tracing::info!("Waiting for another session's build of index {name}");
                    tokio::time::sleep(BUILD_POLL).await;
                }
                State::Invalid => {
                    tracing::warn!("Dropping invalid index {name} to build it again");
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "DROP INDEX CONCURRENTLY IF EXISTS public.{name}"
                    )))
                    .execute(pool)
                    .await?;
                }
                State::Missing => {
                    tracing::info!("Building index {name}; writes go on meanwhile");
                    let started = Instant::now();
                    let concurrently = sql.replacen(" INDEX ", " INDEX CONCURRENTLY ", 1);
                    sqlx::query(sqlx::AssertSqlSafe(concurrently))
                        .execute(pool)
                        .await?;
                    tracing::info!(
                        "Built index {name} in {} seconds",
                        started.elapsed().as_secs()
                    );
                }
            }
        }
    }
    for name in RAW {
        let sql = if name == "brc20_event_parties_pk" {
            format!("ALTER TABLE public.brc20_event_parties DROP CONSTRAINT IF EXISTS {name}")
        } else {
            format!("DROP INDEX CONCURRENTLY IF EXISTS public.{name}")
        };
        sqlx::query(sqlx::AssertSqlSafe(sql)).execute(pool).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_init_creates_the_hashed_indexes_and_not_the_raw_ones() {
        let init = crate::database::brc20_database::SqlFiles::get_sql_file("db_init.sql").unwrap();
        for (name, sql) in INDEXES {
            assert!(init.contains(&format!("{sql};")), "{name}");
            assert!(sql.contains(name), "{name}");
        }
        for name in RAW {
            assert!(!init.contains(&format!("{name} ")), "{name}");
        }
    }
}

/// Postgres-backed tests on a throwaway database. They skip unless
/// `OPI_TEST_PG=1`.
#[cfg(test)]
mod db_tests {
    use {
        super::*,
        sqlx::{Connection, postgres::PgConnectOptions},
    };

    /// `len` bytes that do not compress, so Postgres stores them at full
    /// size in an index tuple.
    fn incompressible(len: usize) -> Vec<u8> {
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    /// The names of the indexes and constraints on the four tables that
    /// mention a pkScript column.
    async fn pkscript_indexes(pool: &Pool<Postgres>) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT indexname::text FROM pg_indexes
             WHERE tablename IN ('brc20_current_balances', 'brc20_historic_balances',
                                 'brc20_event_parties', 'brc20_unused_txes')
               AND indexdef ILIKE '%pkscript%'
             ORDER BY 1",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// Runs `test` on a fresh database with db_init.sql applied.
    async fn with_database<F, Fut>(label: &str, test: F)
    where
        F: FnOnce(Pool<Postgres>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        if std::env::var("OPI_TEST_PG").as_deref() != Ok("1") {
            eprintln!("OPI_TEST_PG is not 1; skipping");
            return;
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("opi_brc20_{label}_{}_{nanos}", std::process::id());
        let admin = PgConnectOptions::new()
            .host("127.0.0.1")
            .port(5432)
            .username(&std::env::var("USER").unwrap())
            .database("postgres");
        let mut root = sqlx::PgConnection::connect_with(&admin).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&mut root)
            .await
            .unwrap();
        let pool = Pool::<Postgres>::connect_lazy_with(admin.clone().database(&name));
        let result = tokio::spawn({
            let pool = pool.clone();
            async move {
                sqlx::raw_sql(sqlx::AssertSqlSafe(
                    crate::database::brc20_database::SqlFiles::get_sql_file("db_init.sql").unwrap(),
                ))
                .execute(&pool)
                .await
                .unwrap();
                test(pool).await;
            }
        })
        .await;
        pool.close().await;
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

    /// Every table that indexes a pkScript takes one longer than a btree
    /// key, and the balance upsert finds its row again.
    #[tokio::test]
    async fn a_script_longer_than_a_btree_key_is_indexed() {
        with_database("long_script", |pool| async move {
            let script = incompressible(10_000);
            let hex = hex::encode(&script);
            sqlx::query(
                "INSERT INTO brc20_historic_balances
                     (pkscript, wallet, tick, overall_balance, available_balance, block_height)
                 VALUES ($1, '', 'ordi', 5, 5, 1)",
            )
            .bind(&hex)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO brc20_unused_txes (inscription_id, tick, amount,
                     current_holder_pkscript, current_holder_wallet, event_id, block_height)
                 VALUES ('i0', 'ordi', 1, $1, '', 1, 1)",
            )
            .bind(&hex)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO brc20_event_parties (pkscript, event_id) VALUES ($1, 1)")
                .bind(&script)
                .execute(&pool)
                .await
                .unwrap();
            for balance in [5, 7] {
                sqlx::query(
                    "INSERT INTO brc20_current_balances
                         (pkscript, wallet, tick, overall_balance, available_balance, block_height)
                     VALUES ($1, '', 'ordi', $2, $2, 1)
                     ON CONFLICT (sha256((pkscript)::bytea), tick)
                     DO UPDATE SET overall_balance = excluded.overall_balance",
                )
                .bind(&hex)
                .bind(balance)
                .execute(&pool)
                .await
                .unwrap();
            }
            let balance: String = sqlx::query_scalar(
                "SELECT overall_balance::text FROM brc20_current_balances
                 WHERE sha256((pkscript)::bytea) = sha256(($1::text)::bytea) AND pkscript = $1",
            )
            .bind(&hex)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(balance, "7");
        })
        .await;
    }

    /// A database with the raw-value indexes and primary key has only the
    /// hashed ones after a start, and a second start changes nothing.
    #[tokio::test]
    async fn a_start_replaces_the_raw_indexes_with_hashed_ones() {
        with_database("raw_pkscript", |pool| async move {
            let hashed: Vec<String> = {
                let mut names: Vec<String> = pkscript_indexes(&pool).await;
                names.sort();
                names
            };
            let mut raw = String::new();
            for (name, _) in INDEXES {
                raw.push_str(&format!("DROP INDEX {name};"));
            }
            raw.push_str(
                "CREATE UNIQUE INDEX brc20_current_balances_pkscript_tick_idx
                     ON public.brc20_current_balances (pkscript, tick);
                 CREATE INDEX brc20_historic_balances_pkscript_tick_block_height_idx
                     ON public.brc20_historic_balances (pkscript, tick, block_height);
                 ALTER TABLE public.brc20_event_parties
                     ADD CONSTRAINT brc20_event_parties_pk PRIMARY KEY (pkscript, event_id);
                 CREATE INDEX brc20_unused_txes_pkscript_idx
                     ON public.brc20_unused_txes (current_holder_pkscript);
                 INSERT INTO brc20_event_parties (pkscript, event_id) VALUES ('\\x0014', 1);",
            );
            sqlx::raw_sql(sqlx::AssertSqlSafe(raw))
                .execute(&pool)
                .await
                .unwrap();
            ensure(&pool).await.unwrap();
            assert_eq!(pkscript_indexes(&pool).await, hashed);
            for (name, _) in INDEXES {
                assert!(hashed.iter().any(|n| n == name), "{name}");
            }
            ensure(&pool).await.unwrap();
            assert_eq!(pkscript_indexes(&pool).await, hashed);
        })
        .await;
    }
}
