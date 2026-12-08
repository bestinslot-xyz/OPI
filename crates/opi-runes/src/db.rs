use std::collections::HashMap;

use anyhow::{Context, anyhow, bail};
use opi_core::{
    BATCH_BYTES, BlockRef, BlockView, History, MAX_ROLLBACK_DEPTH, ROW_BYTES, RuneCounter,
    RuneEvent, RuneEventKind, byte_chunks, metrics::PoolStats,
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use sqlx::{PgPool, Postgres, Row, Transaction};

use crate::RunesConfig;
use crate::holders;
use crate::report::{DB_VERSION, INDEXER_VERSION};
use crate::rules::{
    OutpointColumns, OutpointRow, block_event_hash, complete_events, counters, cumulative_hash,
    event_str, js_safe, outpoint_columns, outpoint_rows, spent_outpoints, symbol_hex, txid_bytes,
};

const DB_INIT: &str = include_str!("db_init.sql");

/// The finished hashes of one block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockHashes {
    pub block_event_hash: String,
    pub cumulative_event_hash: String,
}

pub struct Db {
    pool: PgPool,
    history: History,
}

impl Db {
    /// Connects, creates the schema and network row on an empty database and
    /// requires `runes_indexer_version.db_version` and `runes_network_type` to
    /// match otherwise. A database that holds blocks under another
    /// `indexer_version` is refused; otherwise the stored `indexer_version` is
    /// set to the reported `INDEXER_VERSION`. It then creates and fills the
    /// holder tables and builds the API indexes when they are missing
    /// ([`holders::create_if_missing`]). A full-history database switches to
    /// `config.history`'s window; a windowed one refuses full history.
    pub async fn connect(config: &RunesConfig) -> anyhow::Result<Db> {
        let mut options = PgConnectOptions::new()
            .host(&config.db_host)
            .port(config.db_port)
            .username(&config.db_user)
            .database(&config.db_database)
            .ssl_mode(if config.db_ssl {
                PgSslMode::Require
            } else {
                PgSslMode::Prefer
            });
        if let Some(password) = &config.db_password {
            options = options.password(password);
        }
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .context("connecting to the runes database")?;
        let db = Db {
            pool,
            history: config.history,
        };
        db.ensure_schema(&config.network_type).await?;
        db.ensure_history().await?;
        holders::create_if_missing(&db.pool)
            .await
            .context("creating the runes holder tables and API indexes")?;
        Ok(db)
    }

    /// Reads the history the database keeps from `runes_history` (none is
    /// full history), switches a full one to a window when the config asks
    /// for it and refuses full history on a windowed one.
    async fn ensure_history(&self) -> anyhow::Result<()> {
        sqlx::query("CREATE TABLE IF NOT EXISTS runes_history (history text NOT NULL)")
            .execute(&self.pool)
            .await?;
        let stored: Option<String> =
            sqlx::query_scalar("SELECT history FROM runes_history LIMIT 1")
                .fetch_optional(&self.pool)
                .await?;
        match (stored.as_deref(), self.history) {
            (Some("window"), History::Window) | (None | Some("full"), History::Full) => Ok(()),
            (Some("window"), History::Full) => bail!(
                "the runes database keeps a history window; RUNES_HISTORY=full needs the \
                 database recreated"
            ),
            (None | Some("full"), History::Window) => self.switch_to_window().await,
            (Some(other), _) => bail!("runes_history holds unknown history {other}"),
        }
    }

    /// Deletes, in one transaction, the history a window leaves out below
    /// the cursor: the events and spent outpoints of the heights more than
    /// `MAX_ROLLBACK_DEPTH` blocks deep, and the entry changes there but
    /// each rune's latest. The kept rows of the two large tables move
    /// through temporary tables and back after a truncate, which frees the
    /// disk at once.
    async fn switch_to_window(&self) -> anyhow::Result<()> {
        tracing::info!(module = "runes", "switching to a history window");
        let started = std::time::Instant::now();
        let cursor: Option<i32> =
            sqlx::query_scalar("SELECT max(block_height) FROM runes_block_hashes")
                .fetch_one(&self.pool)
                .await?;
        // the lowest height a window keeps
        let window = cursor.map_or(0, |cursor| {
            (i64::from(cursor) + 1 - i64::from(MAX_ROLLBACK_DEPTH)).max(0)
        });
        let mut tx = self.pool.begin().await?;
        for statement in [
            "CREATE TEMPORARY TABLE runes_events_kept ON COMMIT DROP AS \
             SELECT * FROM runes_events WHERE block_height >= $1",
            "CREATE TEMPORARY TABLE runes_outpoints_kept ON COMMIT DROP AS \
             SELECT * FROM runes_outpoint_to_balances \
             WHERE spent_block_height IS NULL OR spent_block_height >= $1",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(
                statement.replace("$1", &window.to_string()),
            ))
            .execute(&mut *tx)
            .await?;
        }
        for statement in [
            "TRUNCATE runes_events",
            "INSERT INTO runes_events SELECT * FROM runes_events_kept",
            "TRUNCATE runes_outpoint_to_balances",
            "INSERT INTO runes_outpoint_to_balances SELECT * FROM runes_outpoints_kept",
            "DELETE FROM runes_history",
            "INSERT INTO runes_history (history) VALUES ('window')",
        ] {
            sqlx::query(statement).execute(&mut *tx).await?;
        }
        prune_entry_changes(&mut tx, window).await?;
        tx.commit().await?;
        tracing::info!(
            module = "runes",
            window,
            secs = started.elapsed().as_secs(),
            "switched to a history window"
        );
        Ok(())
    }

    /// The pool's open and idle connections.
    pub fn pool_stats(&self) -> PoolStats {
        PoolStats::new(self.pool.size(), self.pool.num_idle())
    }

    async fn ensure_schema(&self, network_type: &str) -> anyhow::Result<()> {
        let exists: bool =
            sqlx::query_scalar("SELECT to_regclass('public.runes_indexer_version') IS NOT NULL")
                .fetch_one(&self.pool)
                .await?;
        if !exists {
            let mut tx = self.pool.begin().await?;
            sqlx::raw_sql(DB_INIT).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO runes_network_type (network_type) VALUES ($1)")
                .bind(network_type)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        let version: Option<i32> =
            sqlx::query_scalar("SELECT db_version FROM runes_indexer_version LIMIT 1")
                .fetch_optional(&self.pool)
                .await?;
        match version {
            Some(DB_VERSION) => {}
            Some(other) => bail!(
                "runes db_version {other} is not {DB_VERSION}; the database must be recreated"
            ),
            None => bail!("runes_indexer_version is empty; the database must be recreated"),
        }
        let stored: Option<String> =
            sqlx::query_scalar("SELECT network_type FROM runes_network_type LIMIT 1")
                .fetch_optional(&self.pool)
                .await?;
        match stored {
            Some(stored) if stored == network_type => {}
            Some(stored) => bail!(
                "the runes database holds network {stored}, NETWORK_TYPE is {network_type}; \
                 the database must be recreated"
            ),
            None => bail!("runes_network_type is empty; the database must be recreated"),
        }
        let indexer_version: String =
            sqlx::query_scalar("SELECT indexer_version FROM runes_indexer_version LIMIT 1")
                .fetch_one(&self.pool)
                .await?;
        if indexer_version != INDEXER_VERSION {
            let has_blocks: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM runes_block_hashes)")
                    .fetch_one(&self.pool)
                    .await?;
            if has_blocks {
                bail!(
                    "the runes database was written by another indexer ({indexer_version}); \
                     opi-runes needs a fresh database, so point RUNES_DB_DATABASE at a new one"
                );
            }
        }
        sqlx::query("UPDATE runes_indexer_version SET indexer_version = $1")
            .bind(INDEXER_VERSION)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Inserts mainnet's `1:0` (UNCOMMON•GOODS) entry when it is missing. ord
    /// creates that rune at index init, so it has no etching record but does
    /// get mints.
    pub async fn ensure_mainnet_seed(&self) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO runes_id_to_entry (rune_id, rune_block, burned, divisibility, etching, \
             terms_amount, terms_cap, terms_height_l, terms_height_h, terms_offset_l, \
             terms_offset_h, mints, \"number\", premine, rune_name, spacers, symbol, \
             \"timestamp\", turbo, genesis_height, last_updated_block_height) \
             SELECT '1:0', 1, 0, 0, repeat('0', 64), 1, \
             340282366920938463463374607431768211455, 840000, 1050000, NULL, NULL, 0, 0, 0, \
             'UNCOMMONGOODS', 128, '⧉', to_timestamp(0), true, 1, 1 \
             WHERE NOT EXISTS (SELECT 1 FROM runes_id_to_entry WHERE rune_id = '1:0')",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn cursor(&self) -> anyhow::Result<Option<BlockRef>> {
        let row = sqlx::query(
            "SELECT block_height, block_hash FROM runes_block_hashes \
             ORDER BY block_height DESC LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| BlockRef {
            height: row.get::<i32, _>(0) as u32,
            hash: row.get(1),
        }))
    }

    pub async fn block_hash(&self, height: u32) -> anyhow::Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT block_hash FROM runes_block_hashes WHERE block_height = $1")
                .bind(height as i32)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// Highest block height any runes table refers to, if any row exists. A
    /// spend is written in the same transaction as its block's input events,
    /// so `runes_events` covers `spent_block_height`.
    pub async fn max_row_height(&self) -> anyhow::Result<Option<u32>> {
        let height: Option<i32> = sqlx::query_scalar(
            "SELECT GREATEST( \
             (SELECT max(block_height) FROM runes_outpoint_to_balances), \
             (SELECT max(block_height) FROM runes_events), \
             (SELECT max(last_updated_block_height) FROM runes_id_to_entry), \
             (SELECT max(block_height) FROM runes_id_to_entry_changes), \
             (SELECT max(block_height) FROM runes_cumulative_event_hashes))",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(height.map(|h| h as u32))
    }

    /// Drops every block above `height` in one transaction, or every block
    /// when `height` is `None`: rows created above it are deleted, outpoints
    /// that input events above it spend are unspent, each entry updated
    /// above it gets the totals of its latest change at or below `height` (0,
    /// 0 and its genesis height without one), and the current balances and
    /// holder counts follow the outpoints.
    pub async fn rollback_to(&self, height: Option<u32>) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let height = height.map_or(-1, i64::from);
        // the deltas read the outpoints as they are before the rollback
        if height < 0 {
            holders::clear(&mut tx).await?;
        } else {
            holders::rollback(&mut tx, height).await?;
        }
        for statement in [
            "DELETE FROM runes_outpoint_to_balances WHERE block_height > $1",
            "UPDATE runes_outpoint_to_balances SET spent_block_height = NULL \
             WHERE (txid, vout) IN (SELECT outpoint_txid, outpoint_vout FROM runes_events \
                                    WHERE block_height > $1 AND event_type = 0) \
             AND spent_block_height > $1",
            "DELETE FROM runes_events WHERE block_height > $1",
            "DELETE FROM runes_id_to_entry WHERE genesis_height > $1",
            "DELETE FROM runes_id_to_entry_changes WHERE block_height > $1",
            "UPDATE runes_id_to_entry e \
             SET burned = coalesce(c.burned, 0), mints = coalesce(c.mints, 0), \
             last_updated_block_height = coalesce(c.block_height, e.genesis_height) \
             FROM (SELECT stale.id, latest.burned, latest.mints, latest.block_height \
                   FROM runes_id_to_entry stale \
                   LEFT JOIN LATERAL (SELECT burned, mints, block_height \
                                      FROM runes_id_to_entry_changes \
                                      WHERE rune_id = stale.rune_id AND block_height <= $1 \
                                      ORDER BY block_height DESC LIMIT 1) latest ON true \
                   WHERE stale.last_updated_block_height > $1) c \
             WHERE e.id = c.id",
            "DELETE FROM runes_cumulative_event_hashes WHERE block_height > $1",
            "DELETE FROM runes_block_hashes WHERE block_height > $1",
        ] {
            sqlx::query(statement)
                .bind(height)
                .execute(&mut *tx)
                .await?;
        }
        for reset_sequence in [
            "SELECT setval('runes_id_to_entry_id_seq', max(id)) FROM runes_id_to_entry",
            "SELECT setval('runes_id_to_entry_changes_id_seq', max(id)) \
             FROM runes_id_to_entry_changes",
            "SELECT setval('runes_cumulative_event_hashes_id_seq', max(id)) \
             FROM runes_cumulative_event_hashes",
            "SELECT setval('runes_block_hashes_id_seq', max(id)) FROM runes_block_hashes",
        ] {
            sqlx::query(reset_sequence).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Deletes, in one transaction, the block hashes below `height`, which
    /// the API reads only the highest of, and every entry change below
    /// `height` but the latest of its rune there, which is all a rollback to
    /// `height` or above reads. No API route reads entry changes.
    pub async fn prune_below(&self, height: u32) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM runes_block_hashes WHERE block_height < $1")
            .bind(height as i32)
            .execute(&mut *tx)
            .await?;
        prune_entry_changes(&mut tx, i64::from(height)).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Writes one block atomically: etched entries, output outpoints, spends,
    /// counters, events, the event hashes when `hashed`, and the block hash.
    /// Returns the event hashes when `hashed`.
    pub async fn write_block(
        &self,
        block: &BlockView,
        hashed: bool,
    ) -> anyhow::Result<Option<BlockHashes>> {
        let height = block.height as i32;
        let mut tx = self.pool.begin().await?;
        insert_entries(&mut tx, block).await?;
        insert_outpoints(&mut tx, &block.runes.events, height).await?;
        let events = complete_block_events(&mut tx, block).await?;
        let spent = spend_outpoints(&mut tx, &events, height).await?;
        holders::apply_block(&mut tx, height, &spent).await?;
        let counters = block_counters(&mut tx, &events).await?;
        apply_counters(&mut tx, &counters, height).await?;
        insert_events(&mut tx, &events, height).await?;
        if self.history == History::Window
            && let Some(deep) = block.height.checked_sub(MAX_ROLLBACK_DEPTH)
        {
            prune_window(&mut tx, deep as i32).await?;
        }

        let hashes = if hashed {
            let previous: Option<String> = sqlx::query_scalar(
                "SELECT cumulative_event_hash FROM runes_cumulative_event_hashes \
                 WHERE block_height = $1",
            )
            .bind(height - 1)
            .fetch_optional(&mut *tx)
            .await?;
            let events: Vec<String> = events.iter().map(event_str).collect();
            let block_event_hash = block_event_hash(&events);
            let cumulative_event_hash = cumulative_hash(previous.as_deref(), &block_event_hash);
            sqlx::query(
                "INSERT INTO runes_cumulative_event_hashes \
                 (block_height, block_event_hash, cumulative_event_hash) VALUES ($1, $2, $3)",
            )
            .bind(height)
            .bind(&block_event_hash)
            .bind(&cumulative_event_hash)
            .execute(&mut *tx)
            .await?;
            Some(BlockHashes {
                block_event_hash,
                cumulative_event_hash,
            })
        } else {
            None
        };

        sqlx::query(
            "INSERT INTO runes_block_hashes (block_height, block_hash, block_time) \
             VALUES ($1, $2, to_timestamp($3))",
        )
        .bind(height)
        .bind(&block.hash)
        .bind(i64::from(block.time))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(hashes)
    }
}

/// Deletes every entry change below `height` but the latest of its rune
/// there, which is all a rollback to `height` or above reads.
async fn prune_entry_changes(
    tx: &mut Transaction<'_, Postgres>,
    height: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        "DELETE FROM runes_id_to_entry_changes c \
         WHERE c.block_height < $1 AND EXISTS ( \
             SELECT 1 FROM runes_id_to_entry_changes later \
             WHERE later.rune_id = c.rune_id \
             AND later.block_height > c.block_height AND later.block_height < $1)",
    )
    .bind(height as i32)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Deletes the history of block `height` that a window leaves out once the
/// block is `MAX_ROLLBACK_DEPTH` deep: the outpoints its input events spent,
/// its events, and the entry changes of the runes it changed that it makes
/// stale.
async fn prune_window(tx: &mut Transaction<'_, Postgres>, height: i32) -> anyhow::Result<()> {
    for statement in [
        "DELETE FROM runes_outpoint_to_balances o USING runes_events e \
         WHERE e.block_height = $1 AND e.event_type = 0 \
         AND o.txid = e.outpoint_txid AND o.vout = e.outpoint_vout \
         AND o.spent_block_height = $1",
        "DELETE FROM runes_events WHERE block_height = $1",
        "DELETE FROM runes_id_to_entry_changes old USING runes_id_to_entry_changes cur \
         WHERE cur.block_height = $1 AND old.rune_id = cur.rune_id \
         AND old.block_height < $1",
    ] {
        sqlx::query(statement)
            .bind(height)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

async fn insert_entries(
    tx: &mut Transaction<'_, Postgres>,
    block: &BlockView,
) -> anyhow::Result<()> {
    let etchings = &block.runes.etchings;
    if etchings.is_empty() {
        return Ok(());
    }
    let mut rune_id = Vec::new();
    let mut rune_block = Vec::new();
    let mut divisibility = Vec::new();
    let mut etching = Vec::new();
    let mut terms_amount = Vec::new();
    let mut terms_cap = Vec::new();
    let mut height_l = Vec::new();
    let mut height_h = Vec::new();
    let mut offset_l = Vec::new();
    let mut offset_h = Vec::new();
    let mut number = Vec::new();
    let mut premine = Vec::new();
    let mut rune_name = Vec::new();
    let mut spacers = Vec::new();
    let mut symbol = Vec::new();
    let mut timestamp = Vec::new();
    let mut turbo = Vec::new();
    for entry in etchings {
        rune_id.push(entry.rune_id.clone());
        rune_block.push(
            i32::try_from(entry.block)
                .map_err(|_| anyhow!("rune {} has block {}", entry.rune_id, entry.block))?,
        );
        divisibility.push(i32::from(entry.divisibility));
        etching.push(entry.etching.clone());
        let terms = entry.terms.as_ref();
        terms_amount.push(terms.and_then(|t| t.amount).map(|v| v.to_string()));
        terms_cap.push(terms.and_then(|t| t.cap).map(|v| v.to_string()));
        height_l.push(terms.and_then(|t| t.height.0).map(js_safe));
        height_h.push(terms.and_then(|t| t.height.1).map(js_safe));
        offset_l.push(terms.and_then(|t| t.offset.0).map(js_safe));
        offset_h.push(terms.and_then(|t| t.offset.1).map(js_safe));
        number.push(entry.number.to_string());
        premine.push(entry.premine.to_string());
        rune_name.push(entry.rune.clone());
        spacers.push(i64::from(entry.spacers));
        symbol.push(entry.symbol.map(symbol_hex));
        timestamp
            .push(i64::try_from(entry.timestamp).map_err(|_| {
                anyhow!("rune {} has timestamp {}", entry.rune_id, entry.timestamp)
            })?);
        turbo.push(entry.turbo);
    }
    sqlx::query(
        "INSERT INTO runes_id_to_entry (rune_id, rune_block, burned, divisibility, etching, \
         terms_amount, terms_cap, terms_height_l, terms_height_h, terms_offset_l, terms_offset_h, \
         mints, \"number\", premine, rune_name, spacers, symbol, \"timestamp\", turbo, \
         genesis_height, last_updated_block_height) \
         SELECT rune_id, rune_block, 0, divisibility, etching, terms_amount::numeric, \
         terms_cap::numeric, height_l, height_h, offset_l, offset_h, 0, number::numeric, \
         premine::numeric, rune_name, spacers, symbol, to_timestamp(ts), turbo, $18, $18 \
         FROM UNNEST($1::text[], $2::int4[], $3::int4[], $4::text[], $5::text[], $6::text[], \
         $7::int8[], $8::int8[], $9::int8[], $10::int8[], $11::text[], $12::text[], $13::text[], \
         $14::int8[], $15::text[], $16::int8[], $17::bool[]) WITH ORDINALITY \
         AS u(rune_id, rune_block, divisibility, etching, terms_amount, terms_cap, height_l, \
         height_h, offset_l, offset_h, number, premine, rune_name, spacers, symbol, ts, turbo, ord) \
         ORDER BY ord",
    )
    .bind(rune_id)
    .bind(rune_block)
    .bind(divisibility)
    .bind(etching)
    .bind(terms_amount)
    .bind(terms_cap)
    .bind(height_l)
    .bind(height_h)
    .bind(offset_l)
    .bind(offset_h)
    .bind(number)
    .bind(premine)
    .bind(rune_name)
    .bind(spacers)
    .bind(symbol)
    .bind(timestamp)
    .bind(turbo)
    .bind(block.height as i32)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// One row per output outpoint, in statements of at most [`BATCH_BYTES`].
/// `rune_ids` and `balances` travel as comma-joined text, since a rune id
/// (`block:tx`) and a decimal amount hold no comma.
async fn insert_outpoints(
    tx: &mut Transaction<'_, Postgres>,
    events: &[RuneEvent],
    height: i32,
) -> anyhow::Result<()> {
    let rows = outpoint_rows(events)?;
    // a rune id and a u128 balance take at most 60 bytes of text
    let row_bytes = |row: &OutpointRow| ROW_BYTES + row.pkscript.len() + 60 * row.rune_ids.len();
    for chunk in byte_chunks(&rows, BATCH_BYTES, row_bytes) {
        insert_outpoint_rows(tx, chunk, height).await?;
    }
    Ok(())
}

async fn insert_outpoint_rows(
    tx: &mut Transaction<'_, Postgres>,
    rows: &[OutpointRow],
    height: i32,
) -> anyhow::Result<()> {
    let mut txid = Vec::new();
    let mut vout = Vec::new();
    let mut pkscript = Vec::new();
    let mut rune_ids = Vec::new();
    let mut balances = Vec::new();
    for row in rows {
        let (row_txid, row_vout) = outpoint_columns(&row.outpoint)?;
        txid.push(row_txid);
        vout.push(row_vout);
        pkscript.push(row.pkscript.as_slice());
        rune_ids.push(row.rune_ids.join(","));
        balances.push(
            row.balances
                .iter()
                .map(u128::to_string)
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    sqlx::query(
        "INSERT INTO runes_outpoint_to_balances (txid, vout, pkscript, rune_ids, balances, \
         block_height) \
         SELECT txid, vout, pkscript, string_to_array(rune_ids, ','), \
         string_to_array(balances, ',')::numeric[], $6 \
         FROM UNNEST($1::bytea[], $2::int4[], $3::bytea[], $4::text[], $5::text[]) WITH ORDINALITY \
         AS u(txid, vout, pkscript, rune_ids, balances, ord) ORDER BY ord",
    )
    .bind(txid)
    .bind(vout)
    .bind(pkscript)
    .bind(rune_ids)
    .bind(balances)
    .bind(height)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The block's events with their input events, read from the unspent
/// outpoints the journal's spends name. The block's own outputs are stored
/// before this runs, so a transaction spending an output of an earlier one
/// in the block finds it.
async fn complete_block_events(
    tx: &mut Transaction<'_, Postgres>,
    block: &BlockView,
) -> anyhow::Result<Vec<RuneEvent>> {
    let feed = &block.runes;
    let outpoints: Vec<String> = feed
        .spent
        .iter()
        .flat_map(|spend| spend.outpoints.iter().cloned())
        .collect();
    let mut held = HashMap::new();
    if !outpoints.is_empty() {
        let spent = OutpointColumns::lookup(&outpoints);
        let rows = sqlx::query(
            "SELECT o.txid, o.vout, o.pkscript, o.rune_ids, o.balances::text[] AS balances \
             FROM UNNEST($1::bytea[], $2::int4[]) AS s(txid, vout) \
             JOIN runes_outpoint_to_balances o ON o.txid = s.txid AND o.vout = s.vout \
             WHERE o.spent_block_height IS NULL",
        )
        .bind(&spent.txids)
        .bind(&spent.vouts)
        .fetch_all(&mut **tx)
        .await?;
        for row in rows {
            let txid: Vec<u8> = row.try_get("txid")?;
            let vout: i32 = row.try_get("vout")?;
            // the form outpoint_columns read, so the spends' text finds it
            let outpoint = format!("{}:{vout}", hex::encode(txid));
            let pkscript: Vec<u8> = row.try_get("pkscript")?;
            let rune_ids: Vec<String> = row.try_get("rune_ids")?;
            let balances: Vec<String> = row.try_get("balances")?;
            let balances = rune_ids
                .into_iter()
                .zip(balances)
                .map(|(rune_id, amount)| {
                    let amount = amount
                        .parse::<u128>()
                        .with_context(|| format!("balance {amount} of {outpoint}"))?;
                    Ok((rune_id, amount))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            held.insert(outpoint, (pkscript, balances));
        }
    }
    complete_events(&feed.events, &feed.spent, &held)
        .with_context(|| format!("completing the rune events of block {}", block.height))
}

/// The counter rows of `events`, from the stored totals of the runes they
/// mint or burn. Entries etched in the block are stored before this runs.
async fn block_counters(
    tx: &mut Transaction<'_, Postgres>,
    events: &[RuneEvent],
) -> anyhow::Result<Vec<RuneCounter>> {
    let touched: Vec<&str> = events
        .iter()
        .filter(|e| matches!(e.kind, RuneEventKind::Mint | RuneEventKind::Burn))
        .map(|e| e.rune_id.as_str())
        .collect();
    let mut before = HashMap::new();
    if !touched.is_empty() {
        let rows = sqlx::query(
            "SELECT rune_id, burned::text AS burned, mints::text AS mints \
             FROM runes_id_to_entry WHERE rune_id = ANY($1)",
        )
        .bind(&touched)
        .fetch_all(&mut **tx)
        .await?;
        for row in rows {
            let rune_id: String = row.try_get("rune_id")?;
            let burned: String = row.try_get("burned")?;
            let mints: String = row.try_get("mints")?;
            before.insert(
                rune_id,
                (
                    burned.parse::<u128>().context("stored burned total")?,
                    mints.parse::<u128>().context("stored mint total")?,
                ),
            );
        }
    }
    counters(events, &before)
}

/// Marks the outpoints the block's inputs spend. Each must be stored and
/// unspent; outputs of the same block are inserted before this runs.
/// Returns the spent outpoints.
async fn spend_outpoints(
    tx: &mut Transaction<'_, Postgres>,
    events: &[RuneEvent],
    height: i32,
) -> anyhow::Result<OutpointColumns> {
    let spent = OutpointColumns::of(&spent_outpoints(events)?)?;
    if spent.txids.is_empty() {
        return Ok(spent);
    }
    let updated = sqlx::query(
        "UPDATE runes_outpoint_to_balances o SET spent_block_height = $1 \
         FROM UNNEST($2::bytea[], $3::int4[]) AS s(txid, vout) \
         WHERE o.txid = s.txid AND o.vout = s.vout AND o.spent_block_height IS NULL",
    )
    .bind(height)
    .bind(&spent.txids)
    .bind(&spent.vouts)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if updated != spent.txids.len() as u64 {
        bail!(
            "block {height} spends {} rune outpoints but {updated} are stored unspent",
            spent.txids.len(),
        );
    }
    Ok(spent)
}

/// Records each counter in `runes_id_to_entry_changes` and sets the entry's
/// totals. Every counter must reach an entry.
async fn apply_counters(
    tx: &mut Transaction<'_, Postgres>,
    counters: &[RuneCounter],
    height: i32,
) -> anyhow::Result<()> {
    if counters.is_empty() {
        return Ok(());
    }
    let rune_id: Vec<String> = counters.iter().map(|c| c.rune_id.clone()).collect();
    let burned: Vec<String> = counters.iter().map(|c| c.burned.to_string()).collect();
    let mints: Vec<String> = counters.iter().map(|c| c.mints.to_string()).collect();
    sqlx::query(
        "INSERT INTO runes_id_to_entry_changes (rune_id, burned, mints, block_height) \
         SELECT rune_id, burned::numeric, mints::numeric, $4 \
         FROM UNNEST($1::text[], $2::text[], $3::text[]) WITH ORDINALITY \
         AS u(rune_id, burned, mints, ord) ORDER BY ord",
    )
    .bind(&rune_id)
    .bind(&burned)
    .bind(&mints)
    .bind(height)
    .execute(&mut **tx)
    .await?;
    let updated = sqlx::query(
        "UPDATE runes_id_to_entry e \
         SET burned = u.burned::numeric, mints = u.mints::numeric, \
         last_updated_block_height = $4 \
         FROM UNNEST($1::text[], $2::text[], $3::text[]) AS u(rune_id, burned, mints) \
         WHERE e.rune_id = u.rune_id",
    )
    .bind(&rune_id)
    .bind(&burned)
    .bind(&mints)
    .bind(height)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if updated != counters.len() as u64 {
        bail!(
            "block {height} has {} rune counters but {updated} entries exist for them",
            counters.len(),
        );
    }
    Ok(())
}

/// Inserts the events in order with ids continuing from the highest stored
/// id (the first event gets id 0), so ids ascend in event order. The events
/// go out in statements of at most [`BATCH_BYTES`], each continuing from the
/// ids the one before stored.
async fn insert_events(
    tx: &mut Transaction<'_, Postgres>,
    events: &[RuneEvent],
    height: i32,
) -> anyhow::Result<()> {
    let row_bytes = |e: &RuneEvent| {
        ROW_BYTES
            + e.pkscript.as_ref().map_or(0, Vec::len)
            + e.rune_id.len()
            + e.outpoint.as_ref().map_or(0, String::len)
            + e.txid.len()
    };
    for chunk in byte_chunks(events, BATCH_BYTES, row_bytes) {
        insert_event_rows(tx, chunk, height).await?;
    }
    Ok(())
}

async fn insert_event_rows(
    tx: &mut Transaction<'_, Postgres>,
    events: &[RuneEvent],
    height: i32,
) -> anyhow::Result<()> {
    let event_type: Vec<i32> = events.iter().map(|e| i32::from(e.kind.id())).collect();
    let txid = events
        .iter()
        .map(|e| txid_bytes(&e.txid).ok_or_else(|| anyhow!("event txid {} is not hex", e.txid)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut outpoint_txid = Vec::with_capacity(events.len());
    let mut outpoint_vout = Vec::with_capacity(events.len());
    for event in events {
        let (txid, vout) = event
            .outpoint
            .as_deref()
            .map(outpoint_columns)
            .transpose()?
            .unzip();
        outpoint_txid.push(txid);
        outpoint_vout.push(vout);
    }
    let pkscript: Vec<Option<&[u8]>> = events.iter().map(|e| e.pkscript.as_deref()).collect();
    let rune_id: Vec<String> = events.iter().map(|e| e.rune_id.clone()).collect();
    let amount: Vec<String> = events.iter().map(|e| e.amount.to_string()).collect();
    sqlx::query(
        "INSERT INTO runes_events (id, event_type, txid, outpoint_txid, outpoint_vout, pkscript, \
         rune_id, amount, block_height) \
         SELECT base.id + u.ord, u.event_type, u.txid, u.outpoint_txid, u.outpoint_vout, \
         u.pkscript, u.rune_id, u.amount::numeric, $8 \
         FROM (SELECT coalesce(max(id), -1) AS id FROM runes_events) base, \
         UNNEST($1::int4[], $2::bytea[], $3::bytea[], $4::int4[], $5::bytea[], $6::text[], \
         $7::text[]) WITH ORDINALITY \
         AS u(event_type, txid, outpoint_txid, outpoint_vout, pkscript, rune_id, amount, ord) \
         ORDER BY u.ord",
    )
    .bind(event_type)
    .bind(txid)
    .bind(outpoint_txid)
    .bind(outpoint_vout)
    .bind(pkscript)
    .bind(rune_id)
    .bind(amount)
    .bind(height)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
