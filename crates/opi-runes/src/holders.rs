//! Current balances and holder counts per rune, and the indexes of the
//! API's rune routes.
//!
//! - `runes_current_balances` holds, per rune and pkScript (bytes), the sum
//!   of the pkScript's unspent outpoints' balances of the rune. Only
//!   positive sums have a row.
//! - `runes_holders` holds, per rune, `holders`: the pkScripts with a row in
//!   `runes_current_balances`, so the distinct owners with a positive
//!   balance over unspent outpoints. Only positive counts have a row.
//!
//! Both tables change by deltas, in the transaction of the write that
//! changes the outpoints: a block adds the balances of the outpoints it
//! creates and subtracts those of the outpoints it spends, and a rollback
//! subtracts the unspent outpoints it removes and adds back those it
//! unspends. One statement upserts each changed (rune, pkScript) balance
//! and moves the rune's count by one for each balance that turns positive
//! or reaches zero, so a block costs in proportion to its own balance
//! changes. Only the start fill counts from scratch. Nothing here feeds an
//! event, hash or report.
//!
//! The tables and indexes are created at start when missing, and a new
//! table pair is filled from the unspent outpoints in the transaction that
//! creates it. The same statements are in db_init.sql.

use sqlx::{PgPool, Postgres, Transaction};

use crate::rules::OutpointColumns;

/// The tables, also in db_init.sql.
pub const TABLES_SQL: &str = "CREATE TABLE IF NOT EXISTS public.runes_current_balances (
	rune_id text NOT NULL,
	pkscript bytea NOT NULL,
	balance numeric(40) NOT NULL
);
CREATE TABLE IF NOT EXISTS public.runes_holders (
	rune_id text NOT NULL,
	holders int8 NOT NULL DEFAULT 0,
	CONSTRAINT runes_holders_pk PRIMARY KEY (rune_id)
);
";

/// The indexes by name, each created at start when missing, and in
/// db_init.sql.
///
/// pkScripts are keyed by `sha256(pkscript)`, since a script can be longer
/// than a btree key (2704 bytes); a lookup matches the hash and then the
/// script.
///
/// - The unique `(sha256(pkscript), rune_id)` is the balance upsert's
///   conflict key and serves a wallet's balances, an address resolved to its
///   pkScript.
/// - `(rune_id, balance, sha256(pkscript))` serves a rune's holders by
///   balance, walked backwards from a cursor.
/// - `sha256(pkscript)` on `runes_outpoint_to_balances` serves a wallet's
///   outpoints.
/// - `rune_name text_pattern_ops` serves the name prefix search, and
///   `number` the etchings list and the lists ordered by rune number.
/// - `(rune_id, id)` and `(sha256(pkscript), id)` on `runes_events` serve
///   the rune and wallet event feeds, newest first.
pub const INDEXES: [(&str, &str); 7] = [
    (
        "runes_current_balances_pkscript_sha256_rune_id_idx",
        "CREATE UNIQUE INDEX IF NOT EXISTS runes_current_balances_pkscript_sha256_rune_id_idx ON public.runes_current_balances USING btree (sha256(pkscript), rune_id)",
    ),
    (
        "runes_current_balances_rune_id_balance_sha256_idx",
        "CREATE INDEX IF NOT EXISTS runes_current_balances_rune_id_balance_sha256_idx ON public.runes_current_balances USING btree (rune_id, balance, sha256(pkscript))",
    ),
    (
        "runes_outpoint_to_balances_pkscript_sha256_idx",
        "CREATE INDEX IF NOT EXISTS runes_outpoint_to_balances_pkscript_sha256_idx ON public.runes_outpoint_to_balances USING btree (sha256(pkscript))",
    ),
    (
        "runes_id_to_entry_rune_name_pattern_idx",
        "CREATE INDEX IF NOT EXISTS runes_id_to_entry_rune_name_pattern_idx ON public.runes_id_to_entry USING btree (rune_name text_pattern_ops)",
    ),
    (
        "runes_id_to_entry_number_idx",
        "CREATE INDEX IF NOT EXISTS runes_id_to_entry_number_idx ON public.runes_id_to_entry USING btree (\"number\")",
    ),
    (
        "runes_events_rune_id_id_idx",
        "CREATE INDEX IF NOT EXISTS runes_events_rune_id_id_idx ON public.runes_events USING btree (rune_id, id)",
    ),
    (
        "runes_events_pkscript_sha256_id_idx",
        "CREATE INDEX IF NOT EXISTS runes_events_pkscript_sha256_id_idx ON public.runes_events USING btree (sha256(pkscript), id)",
    ),
];

/// The indexes on the raw pkScript bytes that the hashed ones replace,
/// dropped at start once those exist. `runes_current_balances_pk` is the
/// primary key constraint of that name.
pub const RAW_PKSCRIPT_INDEXES: [&str; 5] = [
    "runes_current_balances_pk",
    "runes_current_balances_rune_id_balance_idx",
    "runes_outpoint_to_balances_pkscript_idx",
    "runes_events_pkscript_id_idx",
    "runes_events_pkscript_idx",
];

/// The single-column event index the `(rune_id, id)` one extends, and the
/// raw pkScript indexes, dropped at start once their replacements exist.
pub const SUPERSEDED: [&str; 6] = [
    "runes_events_rune_id_idx",
    RAW_PKSCRIPT_INDEXES[0],
    RAW_PKSCRIPT_INDEXES[1],
    RAW_PKSCRIPT_INDEXES[2],
    RAW_PKSCRIPT_INDEXES[3],
    RAW_PKSCRIPT_INDEXES[4],
];

/// The balances of the unspent outpoints of `filter`'s rows, per rune and
/// pkScript.
macro_rules! unspent_sums {
    ($filter:literal) => {
        concat!(
            "INSERT INTO runes_current_balances (rune_id, pkscript, balance) \
             SELECT u.rune_id, o.pkscript, sum(u.balance) \
             FROM runes_outpoint_to_balances o, unnest(o.rune_ids, o.balances) AS u(rune_id, balance) \
             WHERE o.spent_block_height IS NULL",
            $filter,
            " GROUP BY u.rune_id, o.pkscript HAVING sum(u.balance) > 0"
        )
    };
}

async fn index_exists(pool: &PgPool, name: &str) -> Result<bool, sqlx::Error> {
    Ok(
        sqlx::query("SELECT 1 FROM pg_indexes WHERE schemaname = 'public' AND indexname = $1")
            .bind(name)
            .fetch_optional(pool)
            .await?
            .is_some(),
    )
}

/// Creates the tables when either is missing, filled from the unspent
/// outpoints in the transaction that creates them, then each missing index,
/// and drops the superseded event indexes. Returns whether it filled the
/// tables.
pub async fn create_if_missing(pool: &PgPool) -> Result<bool, sqlx::Error> {
    let missing: bool = sqlx::query_scalar(
        "SELECT to_regclass('public.runes_current_balances') IS NULL \
         OR to_regclass('public.runes_holders') IS NULL",
    )
    .fetch_one(pool)
    .await?;
    if missing {
        tracing::info!("Filling runes_current_balances and runes_holders");
        let mut tx = pool.begin().await?;
        sqlx::raw_sql(
            "DROP TABLE IF EXISTS public.runes_current_balances; \
             DROP TABLE IF EXISTS public.runes_holders;",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::raw_sql(TABLES_SQL).execute(&mut *tx).await?;
        sqlx::query(unspent_sums!("")).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO runes_holders (rune_id, holders) \
             SELECT rune_id, count(*) FROM runes_current_balances GROUP BY rune_id",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    // The lookup comes first, so a start that finds the index never waits
    // on the table lock. The builds share one connection with a larger
    // maintenance_work_mem, which a sort of every event needs.
    let mut missing_indexes = Vec::new();
    for (name, sql) in INDEXES {
        if !index_exists(pool, name).await? {
            missing_indexes.push((name, sql));
        }
    }
    if !missing_indexes.is_empty() {
        let mut conn = pool.acquire().await?;
        sqlx::query("SET maintenance_work_mem = '1GB'")
            .execute(&mut *conn)
            .await?;
        let mut announced = false;
        for (name, sql) in missing_indexes {
            if (name.starts_with("runes_events_") || name.starts_with("runes_outpoint_"))
                && !announced
            {
                tracing::info!(
                    "building runes event and outpoint indexes, this can take minutes (once, on the first start of this version)"
                );
                announced = true;
            }
            tracing::info!("Creating index {name}");
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&mut *conn)
                .await?;
        }
        sqlx::query("RESET maintenance_work_mem")
            .execute(&mut *conn)
            .await?;
    }
    for name in SUPERSEDED {
        if index_exists(pool, name).await? {
            tracing::info!("Dropping index {name}");
            let sql = if name == RAW_PKSCRIPT_INDEXES[0] {
                format!(
                    "ALTER TABLE public.runes_current_balances DROP CONSTRAINT IF EXISTS {name}"
                )
            } else {
                format!("DROP INDEX CONCURRENTLY IF EXISTS public.{name}")
            };
            sqlx::query(sqlx::AssertSqlSafe(sql)).execute(pool).await?;
        }
    }
    Ok(missing)
}

/// The statement that applies the balance changes a `changed` CTE lists as
/// `(rune_id, pkscript, delta)`. It nets them per rune and pkScript,
/// upserts each balance, and moves each rune's count by +1 for a balance
/// that turns positive and -1 for one that reaches zero. The upsert answers
/// each new balance, and the old one is the new less the delta (0 for an
/// inserted row), so no statement looks balances up. It answers the pairs
/// and runes left at zero or below, which the caller deletes:
/// `('b', rune_id, pkscript, balance)` and `('h', rune_id, '', holders)`.
macro_rules! apply_deltas {
    ($changed:literal) => {
        concat!(
            "WITH changed AS (",
            $changed,
            "), net AS ( \
                 SELECT rune_id, pkscript, sum(delta) AS delta \
                 FROM changed GROUP BY rune_id, pkscript HAVING sum(delta) <> 0 \
             ), balances AS ( \
                 INSERT INTO runes_current_balances AS c (rune_id, pkscript, balance) \
                 SELECT rune_id, pkscript, delta FROM net \
                 ON CONFLICT (sha256(pkscript), rune_id) DO UPDATE SET balance = c.balance + excluded.balance \
                 RETURNING c.rune_id, c.pkscript, c.balance \
             ), moves AS ( \
                 SELECT b.rune_id, \
                        sum(CASE WHEN b.balance - n.delta <= 0 AND b.balance > 0 THEN 1 \
                                 WHEN b.balance - n.delta > 0 AND b.balance <= 0 THEN -1 \
                                 ELSE 0 END)::int8 AS moved \
                 FROM balances b JOIN net n ON n.rune_id = b.rune_id AND n.pkscript = b.pkscript \
                 GROUP BY b.rune_id \
             ), counts AS ( \
                 INSERT INTO runes_holders AS h (rune_id, holders) \
                 SELECT rune_id, moved FROM moves WHERE moved <> 0 \
                 ON CONFLICT (rune_id) DO UPDATE SET holders = h.holders + excluded.holders \
                 RETURNING h.rune_id, h.holders \
             ) \
             SELECT 'b'::text, rune_id, pkscript, balance::text FROM balances WHERE balance <= 0 \
             UNION ALL \
             SELECT 'h'::text, rune_id, ''::bytea, holders::text FROM counts WHERE holders <= 0"
        )
    };
}

/// Deletes the balances and counts [`apply_deltas`] left at zero or below.
/// One below zero means the tables drifted from the outpoints (a balance
/// subtracted that was never added): it is logged as an error and deleted
/// like the rest. The block goes on, since these tables only serve the API.
async fn drop_emptied(
    tx: &mut Transaction<'_, Postgres>,
    emptied: Vec<(String, String, Vec<u8>, String)>,
) -> Result<(), sqlx::Error> {
    let mut runes = Vec::new();
    let mut pkscripts = Vec::new();
    let mut counted = Vec::new();
    for (kind, rune_id, pkscript, value) in emptied {
        if value.starts_with('-') {
            if kind == "b" {
                tracing::error!(
                    "runes_current_balances drifted: rune {rune_id} pkscript {} balance {value}; the row is deleted",
                    hex::encode(&pkscript)
                );
            } else {
                tracing::error!(
                    "runes_holders drifted: rune {rune_id} holders {value}; the row is deleted"
                );
            }
        }
        if kind == "b" {
            runes.push(rune_id);
            pkscripts.push(pkscript);
        } else {
            counted.push(rune_id);
        }
    }
    if !runes.is_empty() {
        sqlx::query(
            "DELETE FROM runes_current_balances c \
             USING UNNEST($1::text[], $2::bytea[]) AS e(rune_id, pkscript) \
             WHERE sha256(c.pkscript) = sha256(e.pkscript) AND c.rune_id = e.rune_id \
             AND c.pkscript = e.pkscript AND c.balance <= 0",
        )
        .bind(&runes)
        .bind(&pkscripts)
        .execute(&mut **tx)
        .await?;
    }
    if !counted.is_empty() {
        sqlx::query("DELETE FROM runes_holders WHERE rune_id = ANY($1) AND holders <= 0")
            .bind(&counted)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Applies block `height`'s balance changes: the outpoints it creates add,
/// and those it spends (`spent`) subtract. Runs after the block's outpoints
/// are written and spent.
pub async fn apply_block(
    tx: &mut Transaction<'_, Postgres>,
    height: i32,
    spent: &OutpointColumns,
) -> Result<(), sqlx::Error> {
    let emptied = sqlx::query_as(apply_deltas!(
        "SELECT u.rune_id, o.pkscript, u.balance AS delta \
         FROM runes_outpoint_to_balances o, unnest(o.rune_ids, o.balances) AS u(rune_id, balance) \
         WHERE o.block_height = $1 \
         UNION ALL \
         SELECT u.rune_id, o.pkscript, -u.balance \
         FROM UNNEST($2::bytea[], $3::int4[]) AS s(txid, vout) \
         JOIN runes_outpoint_to_balances o ON o.txid = s.txid AND o.vout = s.vout, \
         unnest(o.rune_ids, o.balances) AS u(rune_id, balance)"
    ))
    .bind(height)
    .bind(&spent.txids)
    .bind(&spent.vouts)
    .fetch_all(&mut **tx)
    .await?;
    drop_emptied(tx, emptied).await
}

/// Reverts the balance changes of every block above `height`, read before
/// the rollback changes the outpoints: the unspent outpoints it removes
/// subtract, and the outpoints it unspends (found through the input events
/// above `height`) add back. An outpoint created and spent above `height`
/// holds no current balance and changes nothing.
pub async fn rollback(tx: &mut Transaction<'_, Postgres>, height: i64) -> Result<(), sqlx::Error> {
    let emptied = sqlx::query_as(apply_deltas!(
        "SELECT u.rune_id, o.pkscript, -u.balance AS delta \
         FROM runes_outpoint_to_balances o, unnest(o.rune_ids, o.balances) AS u(rune_id, balance) \
         WHERE o.block_height > $1 AND o.spent_block_height IS NULL \
         UNION ALL \
         SELECT u.rune_id, o.pkscript, u.balance \
         FROM runes_outpoint_to_balances o, unnest(o.rune_ids, o.balances) AS u(rune_id, balance) \
         WHERE (o.txid, o.vout) IN (SELECT outpoint_txid, outpoint_vout FROM runes_events \
                                    WHERE block_height > $1 AND event_type = 0) \
         AND o.block_height <= $1 AND o.spent_block_height > $1"
    ))
    .bind(height)
    .fetch_all(&mut **tx)
    .await?;
    drop_emptied(tx, emptied).await
}

/// Empties both tables, for a rollback that drops every block.
pub async fn clear(tx: &mut Transaction<'_, Postgres>) -> Result<(), sqlx::Error> {
    sqlx::raw_sql("DELETE FROM runes_current_balances; DELETE FROM runes_holders;")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_init_creates_the_tables_and_indexes() {
        let init = include_str!("db_init.sql");
        assert!(init.contains(TABLES_SQL));
        for (name, sql) in INDEXES {
            assert!(init.contains(&format!("{sql};")), "{name}");
            assert!(sql.contains(name), "{name}");
        }
        for name in SUPERSEDED {
            assert!(!init.contains(&format!("{name} ")), "{name}");
        }
    }
}
