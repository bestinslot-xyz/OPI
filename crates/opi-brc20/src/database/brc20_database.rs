use core::panic;
use std::{
    collections::{BTreeMap, HashMap},
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
    vec,
};

use axum::body::Bytes;
use bitcoin::Network;
use lazy_static::lazy_static;
use num_traits::ToPrimitive;
use once_cell::sync::OnceCell;
use opi_core::{History, MAX_ROLLBACK_DEPTH};
use rust_embed::Embed;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{
    AssertSqlSafe, PgConnection, Pool, Postgres, Row, postgres::PgPoolOptions, types::BigDecimal,
};
use tokio::sync::Mutex;

use super::{
    bitcoin_rpc_cache::{BitcoinRpcBuffer, BitcoinRpcCache, remove_committed, snapshot_buffer},
    block_time, event_feed_indexes, evm_addresses, history_window, pkscript_indexes, prog_balances,
    snapshot_indexes, ticker_holders,
};
use crate::{
    config::{
        Brc20IndexerConfig, EVENT_HASH_VERSION, EVENT_SEPARATOR, INDEXER_VERSION,
        LIGHT_CLIENT_VERSION,
    },
    types::{
        Ticker,
        events::{Event, MintInscribeEvent, load_event_str},
    },
};

lazy_static! {
    static ref ALL_TABLES_WITH_BLOCK_HEIGHT: Vec<&'static str> = vec![
        "brc20_tickers",
        "brc20_historic_balances",
        "brc20_events",
        "brc20_light_events",
        "brc20_cumulative_event_hashes",
        "brc20_bitcoin_rpc_result_cache",
        "brc20_block_hashes",
        "brc20_unused_txes",
        "brc20_current_balances",
        "brc20_logs",
        "brc20_prog_tickers",
        "brc20_prog_current_balances",
        "brc20_prog_historical_balances",
        "brc20_prog_transfers",
    ];
}

#[derive(Embed)]
#[folder = "src/database/sql"]
pub struct SqlFiles;

impl SqlFiles {
    pub fn get_sql_file(file_name: &str) -> Option<String> {
        let file = SqlFiles::get(file_name)?;
        let sql = String::from_utf8_lossy(&file.data);
        Some(sql.to_string())
    }
}

#[derive(Debug, Clone)]
pub enum TransferValidity {
    Valid,
    Invalid,
    Used,
}

#[derive(Debug, Clone)]
pub struct Brc20Balance {
    pub overall_balance: u128,
    pub available_balance: u128,
}

#[derive(Debug, Clone)]
pub struct TickerUpdateData {
    pub remaining_supply: u128,
    pub burned_supply: u128,
}

#[derive(Debug, Clone)]
pub struct LightEventRecord {
    pub event_id: i64,
    pub event_type_id: i32,
    pub block_height: i32,
    pub inscription_id: String,
    pub event: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct EventRecord {
    pub event_id: i64,
    pub event_type_id: i32,
    pub block_height: i32,
    pub inscription_id: String,
    pub event: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct BalanceUpdateData {
    pub ticker: String,
    pub pkscript: String,
    pub wallet: String,
    pub overall_balance: u128,
    pub available_balance: u128,
    pub block_height: i32,
}

static BRC20_DATABASE: OnceCell<Arc<Mutex<Brc20Database>>> = OnceCell::new();

/// Held by every unit test that replaces or locks the global database, so
/// those tests never see each other's database.
#[cfg(test)]
pub(crate) static BRC20_DATABASE_TEST_LOCK: Mutex<()> = Mutex::const_new(());

pub fn get_brc20_database() -> Arc<Mutex<Brc20Database>> {
    BRC20_DATABASE
        .get()
        .cloned()
        .expect("Brc20Database not initialized")
}

pub fn set_brc20_database(database: Arc<Mutex<Brc20Database>>) {
    BRC20_DATABASE
        .set(database)
        .expect("Brc20Database already initialized");
}

/// Puts `database` into the global slot, setting the slot on first use and
/// replacing its contents afterwards.
pub async fn replace_brc20_database(database: Brc20Database) {
    let mut database = Some(database);
    let slot = BRC20_DATABASE.get_or_init(|| Arc::new(Mutex::new(database.take().unwrap())));
    if let Some(database) = database {
        *slot.lock().await = database;
    }
}

#[derive(Debug)]
pub struct Brc20Database {
    pub client: Pool<Postgres>,
    pub bitcoin_rpc_cache: BitcoinRpcCache,
    pub network: Network,
    pub first_inscription_height: i32,
    pub transfer_validity_cache: HashMap<String, TransferValidity>,
    pub current_event_id: i64,
    pub tickers: HashMap<String, Ticker>,
    pub cached_events: HashMap<String, serde_json::Value>,
    pub balance_cache: HashMap<String, Brc20Balance>,

    pub new_tickers: Vec<Ticker>,
    pub ticker_updates: HashMap<String, TickerUpdateData>,
    pub light_event_inserts: Vec<LightEventRecord>,
    pub event_inserts: Vec<EventRecord>,
    pub log_timer_inserts: HashMap<i32, HashMap<String, Vec<u128>>>,
    pub block_event_strings: HashMap<i32, String>,
    pub balance_updates: Vec<BalanceUpdateData>,
    pub light_client_mode: bool,
    pub save_logs: bool,
    pub events_table: String,
    /// The history the database keeps (see [`history_window`]).
    pub history: History,
}

/// A lazily connecting Postgres pool with brc20's database settings. A pool's
/// connections belong to the runtime that first uses them. `acquire_timeout`
/// bounds how long a caller waits for a connection; `None` keeps sqlx's
/// default.
pub fn connect_pool(
    config: &Brc20IndexerConfig,
    max_connections: u32,
    acquire_timeout: Option<Duration>,
) -> Pool<Postgres> {
    let ssl_mode = if config.db_ssl {
        "?sslmode=require"
    } else {
        ""
    };
    tracing::info!(
        "Connecting to database at {}",
        &format!(
            "postgres://{}:{}@{}:{}/{}{}",
            config
                .db_user
                .replace("/", "%2F")
                .replace(":", "%3A")
                .replace("@", "%40"),
            "**********",
            config.db_host,
            config.db_port,
            config
                .db_database
                .replace("/", "%2F")
                .replace(":", "%3A")
                .replace("@", "%40"),
            ssl_mode
        )
    );
    let mut options = PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_slow_threshold(Duration::from_secs(10));
    if let Some(acquire_timeout) = acquire_timeout {
        options = options.acquire_timeout(acquire_timeout);
    }
    options
        .connect_lazy(&format!(
            "postgres://{}:{}@{}:{}/{}{}",
            config
                .db_user
                .replace("/", "%2F")
                .replace(":", "%3A")
                .replace("@", "%40"),
            config
                .db_password
                .replace("/", "%2F")
                .replace(":", "%3A")
                .replace("@", "%40"),
            config.db_host,
            config.db_port,
            config
                .db_database
                .replace("/", "%2F")
                .replace(":", "%3A")
                .replace("@", "%40"),
            ssl_mode
        ))
        .expect("Failed to connect to the database")
}

/// Writes the `brc20_event_parties` rows of the events `ids` with objects
/// `events` (one row per party pkScript, `brc20_event_party_pkscripts`).
async fn insert_parties(
    tx: &mut PgConnection,
    ids: &[i64],
    events: &[serde_json::Value],
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "INSERT INTO brc20_event_parties (pkscript, event_id)
         SELECT k, e.id
         FROM UNNEST($1::int8[], $2::jsonb[]) AS e(id, event)
         CROSS JOIN LATERAL unnest(brc20_event_party_pkscripts(e.event)) AS k",
        ids,
        events
    )
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Deletes the `brc20_event_parties` rows of the events of `events_table`
/// that `filter` (a condition on its row `e`, with `$1` bound to `bound`)
/// selects, through the parties' primary key.
async fn delete_parties(
    tx: &mut PgConnection,
    events_table: &str,
    filter: &str,
    bound: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(AssertSqlSafe(format!(
        "DELETE FROM brc20_event_parties p
         USING (SELECT e.id, k
                FROM {events_table} e
                CROSS JOIN LATERAL unnest(brc20_event_party_pkscripts(e.event)) AS k
                WHERE {filter}) d
         WHERE sha256(p.pkscript) = sha256(d.k) AND p.pkscript = d.k AND p.event_id = d.id"
    )))
    .bind(bound)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Writes the `brc20_event_parties` rows of the events of `events_table`
/// at `block_height`.
async fn insert_parties_at(
    tx: &mut PgConnection,
    events_table: &str,
    block_height: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO brc20_event_parties (pkscript, event_id)
         SELECT k, e.id
         FROM {events_table} e
         CROSS JOIN LATERAL unnest(brc20_event_party_pkscripts(e.event)) AS k
         WHERE e.block_height = $1"
    )))
    .bind(block_height)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Whether the extra tables (`brc20_current_balances`, `brc20_unused_txes`)
/// are built: either holds a row. They stay empty until indexing nears the
/// tip, where `should_index_extras` builds them whole.
pub(crate) async fn extras_built<'c, E>(executor: E) -> Result<bool, sqlx::Error>
where
    E: sqlx::Executor<'c, Database = Postgres>,
{
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM brc20_current_balances)
             OR EXISTS (SELECT 1 FROM brc20_unused_txes)",
    )
    .fetch_one(executor)
    .await
}

/// Rolls the built extra tables back to `block_height` inside a reorg's
/// transaction: the current balances changed above it are read again from
/// the history (newest row by block height, then id), their tickers'
/// holders recounted, and `brc20_unused_txes` rebuilt from `events_table`.
async fn reorg_extra_tables(
    tx: &mut PgConnection,
    events_table: &str,
    block_height: i32,
) -> Result<(), Box<dyn Error>> {
    tracing::info!("Starting reorg on extra tables");

    let to_replace_balances = sqlx::query(
        "delete from brc20_current_balances where block_height > $1 RETURNING pkscript, tick;",
    )
    .bind(block_height)
    .fetch_all(&mut *tx)
    .await?;

    for (index, row) in to_replace_balances.iter().enumerate() {
        if index % 1000 == 0 {
            tracing::info!(
                "Replacing current balances: {}/{}",
                index,
                to_replace_balances.len()
            );
        }

        let pkscript: String = row.get("pkscript");
        let tick: String = row.get("tick");

        sqlx::query!(
            "INSERT INTO brc20_current_balances (pkscript, tick, overall_balance, available_balance, wallet, block_height)
                SELECT pkscript, tick, overall_balance, available_balance, wallet, block_height
                FROM brc20_historic_balances
                WHERE tick = $2 AND sha256((pkscript)::bytea) = sha256(($1::text)::bytea)
                  AND pkscript = $1
                ORDER BY block_height DESC, id DESC LIMIT 1",
            pkscript,
            tick
        )
        .execute(&mut *tx)
        .await?;
    }
    ticker_holders::recount_brc20(
        &mut *tx,
        to_replace_balances
            .iter()
            .map(|row| row.get::<&str, _>("tick")),
    )
    .await?;

    tracing::info!("Resetting brc20_unused_txes");

    sqlx::query("truncate table brc20_unused_txes restart identity;")
        .execute(&mut *tx)
        .await?;

    tracing::info!("Inserting unused txes");

    // Rebuild brc20_unused_txes entirely inside Postgres: select every
    // transfer-inscribe event with no matching transfer-transfer event
    // (the "unused" transfers) and insert them in a single statement.
    // A single large statement can outrun a server-side statement_timeout,
    // so SET LOCAL lifts it for this transaction only.
    sqlx::query("SET LOCAL statement_timeout = 0")
        .execute(&mut *tx)
        .await?;

    sqlx::query(AssertSqlSafe(format!(
        "insert into brc20_unused_txes
                (inscription_id, tick, amount, current_holder_pkscript, current_holder_wallet, event_id, block_height)
             select t.inscription_id,
                    t.event->>'tick',
                    (t.event->>'amount')::numeric,
                    t.event->>'source_pkScript',
                    t.event->>'source_wallet',
                    t.id,
                    t.block_height
             from {events_table} t
             where t.event_type = $1
               and not exists (
                   select 1 from {events_table} t2
                   where t2.event_type = $2
                     and t2.inscription_id = t.inscription_id
               );"
    )))
    .bind(crate::types::events::TransferInscribeEvent::event_id())
    .bind(crate::types::events::TransferTransferEvent::event_id())
    .execute(&mut *tx)
    .await?;
    Ok(())
}

impl Brc20Database {
    /// The pool's open and idle connections.
    pub fn pool_stats(&self) -> opi_core::metrics::PoolStats {
        opi_core::metrics::PoolStats::new(self.client.size(), self.client.num_idle())
    }

    pub fn new(config: &Brc20IndexerConfig) -> Self {
        let client = connect_pool(config, 5, None);
        let bitcoin_rpc_cache = BitcoinRpcCache::new(
            client.clone(),
            BitcoinRpcBuffer::default(),
            config.bitcoin_rpc_cache_enabled,
            config.first_inscription_height,
        );
        Brc20Database {
            client,
            network: config.network_type,
            first_inscription_height: config.first_inscription_height,
            transfer_validity_cache: HashMap::new(),
            current_event_id: 0,
            bitcoin_rpc_cache,
            tickers: HashMap::new(),
            cached_events: HashMap::new(),
            balance_cache: HashMap::new(),

            new_tickers: Vec::new(),
            ticker_updates: HashMap::new(),
            event_inserts: Vec::new(),
            log_timer_inserts: HashMap::new(),
            light_event_inserts: Vec::new(),
            balance_updates: Vec::new(),
            block_event_strings: HashMap::new(),
            light_client_mode: config.light_client_mode,
            save_logs: config.save_logs,
            events_table: if config.light_client_mode {
                "brc20_light_events".to_string()
            } else {
                "brc20_events".to_string()
            },
            history: config.history,
        }
    }

    pub async fn init(&mut self) -> Result<(), Box<dyn Error>> {
        if let Err(sqlx::Error::RowNotFound) =
            sqlx::query!("SELECT * FROM pg_tables WHERE tablename = 'brc20_block_hashes' LIMIT 1")
                .fetch_one(&self.client)
                .await
        {
            sqlx::raw_sql(AssertSqlSafe(
                SqlFiles::get_sql_file("db_init.sql").unwrap(),
            ))
            .execute(&self.client)
            .await?;
        };

        // Lookups ask whether a block hash is indexed; this creates that index
        // on an existing database. The check comes first so a process that
        // finds the index never waits on the table lock.
        let has_block_hash_index = sqlx::query(
            "SELECT 1 FROM pg_indexes WHERE indexname = 'brc20_block_hashes_block_hash_idx'",
        )
        .fetch_optional(&self.client)
        .await?
        .is_some();
        if !has_block_hash_index {
            sqlx::query("CREATE INDEX IF NOT EXISTS brc20_block_hashes_block_hash_idx ON brc20_block_hashes (block_hash)")
                .execute(&self.client)
                .await?;
        }

        block_time::add_column_if_missing(&self.client).await?;

        evm_addresses::create_and_fill_if_missing(
            &self.client,
            self.network,
            evm_addresses::FILL_BATCH,
        )
        .await
        .map_err(|error| format!("evm_addresses: {error}"))?;

        match prog_balances::create_if_missing(&self.client).await? {
            prog_balances::Created::Nothing => {}
            prog_balances::Created::TransfersOnly => {
                tracing::info!(
                    "Created the BRC2.0 transfers table; it fills before indexing resumes"
                );
            }
            prog_balances::Created::AllTables => {
                tracing::info!(
                    "Created the BRC2.0 balance and transfers tables; they fill before indexing resumes"
                );
            }
        }

        if ticker_holders::create_if_missing(&self.client).await? {
            tracing::info!("Created and filled the ticker holder counts");
        }

        event_feed_indexes::create_if_missing(&self.client)
            .await
            .map_err(|error| format!("event feed indexes: {error}"))?;

        // The balance upsert's conflict key is one of these, so they exist
        // before indexing.
        pkscript_indexes::ensure(&self.client)
            .await
            .map_err(|error| format!("pkscript indexes: {error}"))?;

        // The switch to a window truncates brc20_historic_balances, so it
        // runs before the snapshot index build starts beside the indexer.
        if self.light_client_mode && self.history == History::Window {
            return Err("BRC20_HISTORY=window needs full mode".into());
        }
        history_window::ensure(&self.client, self.history).await?;

        // A build reads a whole history table, which on an existing database
        // takes long, so it runs beside the indexer.
        let pool = self.client.clone();
        tokio::spawn(async move {
            if let Err(error) = snapshot_indexes::create_if_missing(&pool).await {
                tracing::error!("snapshot indexes: {error}");
            }
        });

        self.fetch_current_event_id().await?;

        let start_time = Instant::now();
        for ticker in self.get_tickers().await? {
            self.tickers.insert(ticker.ticker.clone(), ticker);
        }
        tracing::info!(
            "Refreshed {} ticker(s) in {} seconds",
            self.tickers.len(),
            start_time.elapsed().as_millis() as f64 / 1000.0
        );

        Ok(())
    }

    pub async fn maybe_fix_refund_order(
        &mut self,
        refund_height: i32,
    ) -> Result<bool, Box<dyn Error>> {
        if self.network != Network::Bitcoin {
            return Ok(false);
        }
        let current_height = self.get_current_block_height().await?;
        if current_height < refund_height {
            return Ok(false);
        }

        // Check if first event of refund_height is '.com' ticker
        if self.light_client_mode {
            let row = sqlx::query!(
                "SELECT id, event_type, event->>'tick' AS tick FROM brc20_light_events WHERE block_height = $1 AND inscription_id LIKE '%00000000i0' ORDER BY id ASC LIMIT 1",
                refund_height
            ).fetch_one(&self.client).await;
            if let Ok(row) = row {
                if row.tick.as_deref() == Some(".com") {
                    return Ok(false);
                }
            } else {
                return Err("BRC20 Swap Refund events not found".into());
            }
        } else {
            let row = sqlx::query!(
                "SELECT id, event_type, event->>'tick' AS tick FROM brc20_events WHERE block_height = $1 AND inscription_id LIKE '%00000000i0' ORDER BY id ASC LIMIT 1",
                refund_height
            ).fetch_one(&self.client).await;
            match row {
                Ok(row) if row.tick.as_deref() == Some(".com") => return Ok(false),
                Ok(_) => {}
                // A window keeps no events of the refund block once it is
                // deeper than a rollback reaches.
                Err(sqlx::Error::RowNotFound) if self.history == History::Window => {
                    return Ok(false);
                }
                Err(_) => return Err("BRC20 Swap Refund events not found".into()),
            }
        }

        let mut tx = self.client.begin().await?;

        // The block's party rows follow its events' new ids.
        delete_parties(&mut tx, &self.events_table, "e.block_height = $1", 932888).await?;

        // Fix the order of refund events at block height 932888
        sqlx::raw_sql(AssertSqlSafe(format!("
            WITH filtered AS (
                SELECT
                    id,
                    row_number() OVER (ORDER BY case when event->>'tick' like '.com' then 'aaaa' else event->>'tick' end, id) AS rn_tick
                FROM {}
                WHERE block_height = 932888
                    AND inscription_id LIKE '%00000000000000000000000000i0'
                ),
            ids_sorted AS (
                SELECT
                    id,
                    row_number() OVER (ORDER BY id) AS rn_id
                FROM filtered
            ),
            mapping AS (
                SELECT
                    f.id        AS old_id,
                    i.id        AS new_id
                FROM filtered f
                JOIN ids_sorted i
                    ON i.rn_id = f.rn_tick
            )
            UPDATE {} t
            SET id = -m.new_id
            FROM mapping m
            WHERE t.id = m.old_id;
        ", self.events_table, self.events_table))).execute(&mut *tx).await?;

        sqlx::raw_sql(AssertSqlSafe(format!(
            "UPDATE {}
                SET id = -id
                WHERE id < 0;",
            self.events_table
        )))
        .execute(&mut *tx)
        .await?;

        insert_parties_at(&mut tx, &self.events_table, 932888).await?;

        tx.commit().await?;

        // Recalculate cumulative event hashes from refund_height to current_height
        self.recalculate_cumulative_event_hashes(refund_height)
            .await?;

        Ok(true)
    }

    pub async fn recalculate_cumulative_event_hashes(
        &mut self,
        from_height: i32,
    ) -> Result<(), Box<dyn Error>> {
        self.init().await?;
        let current_height = self.get_current_block_height().await?;
        for height in from_height..=current_height {
            let block_event_str = self.get_block_events_str(height).await?;
            let block_events_hash = sha256::digest(
                block_event_str
                    .as_deref()
                    .unwrap_or("")
                    .trim_end_matches(EVENT_SEPARATOR),
            );
            let cumulative_event_hash = self.get_cumulative_events_hash(height - 1).await?;
            let cumulative_event_hash = match cumulative_event_hash {
                Some(hash) => sha256::digest(hash + &block_events_hash),
                None => block_events_hash.clone(),
            };
            sqlx::query!(
                "UPDATE brc20_cumulative_event_hashes SET block_event_hash = $1, cumulative_event_hash = $2 WHERE block_height = $3",
                block_events_hash,
                cumulative_event_hash,
                height
            )
            .execute(&self.client)
            .await?;
        }
        Ok(())
    }

    pub async fn requires_trace_hash_upgrade(&self) -> Result<bool, Box<dyn Error>> {
        static TRACE_HASH_UPGRADE_EVENT_HASH_VERSION: i32 = 2;
        if sqlx::query!("SELECT event_hash_version FROM brc20_indexer_version LIMIT 1")
            .fetch_one(&self.client)
            .await?
            .event_hash_version
            == TRACE_HASH_UPGRADE_EVENT_HASH_VERSION
        {
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub async fn update_trace_hash(
        &self,
        block_height: i32,
        block_trace_hash: &str,
    ) -> Result<(), Box<dyn Error>> {
        let previous_cumulative_trace_hash =
            self.get_cumulative_traces_hash(block_height - 1).await?;
        let cumulative_trace_hash =
            sha256::digest(previous_cumulative_trace_hash.unwrap_or_default() + block_trace_hash);
        tracing::debug!(
            "Updating trace hash for block height {}: block_trace_hash={}, cumulative_trace_hash={}",
            block_height,
            block_trace_hash,
            cumulative_trace_hash
        );
        sqlx::query!(
            "UPDATE brc20_cumulative_event_hashes SET block_trace_hash = $1, cumulative_trace_hash = $2 WHERE block_height = $3",
            block_trace_hash,
            cumulative_trace_hash,
            block_height
        )
        .execute(&self.client)
        .await?;
        Ok(())
    }

    pub async fn update_event_hash_and_indexer_version(&self) -> Result<(), Box<dyn Error>> {
        sqlx::query!(
            "UPDATE brc20_indexer_version SET event_hash_version = $1, indexer_version = $2",
            EVENT_HASH_VERSION,
            if self.light_client_mode {
                LIGHT_CLIENT_VERSION
            } else {
                INDEXER_VERSION
            }
        )
        .execute(&self.client)
        .await?;
        Ok(())
    }

    pub async fn fetch_current_event_id(&mut self) -> Result<(), Box<dyn Error>> {
        self.current_event_id = if self.light_client_mode {
            sqlx::query!("SELECT COALESCE(MAX(id), -1) AS max_event_id FROM brc20_light_events")
                .fetch_optional(&self.client)
                .await?
                .map(|row| row.max_event_id.unwrap_or(-1))
                .unwrap_or(-1)
                + 1
        } else {
            sqlx::query!("SELECT COALESCE(MAX(id), -1) AS max_event_id FROM brc20_events")
                .fetch_optional(&self.client)
                .await?
                .map(|row| row.max_event_id.unwrap_or(-1))
                .unwrap_or(-1)
                + 1
        };
        Ok(())
    }

    pub async fn get_block_events_str(
        &self,
        block_height: i32,
    ) -> Result<Option<String>, Box<dyn Error>> {
        if self.light_client_mode {
            let row = sqlx::query!(
            "SELECT event_type, inscription_id, event FROM brc20_light_events WHERE block_height = $1 ORDER BY id ASC",
            block_height
        )
        .fetch_all(&self.client)
        .await?;
            let mut block_event_str = Vec::new();
            for row in row {
                block_event_str.push(load_event_str(
                    row.event_type,
                    &row.event,
                    &row.inscription_id,
                    &self.tickers,
                )?);
            }
            if block_event_str.is_empty() {
                return Ok(None);
            }
            Ok(Some(block_event_str.join(EVENT_SEPARATOR)))
        } else {
            let row = sqlx::query!(
            "SELECT event_type, inscription_id, event FROM brc20_events WHERE block_height = $1 ORDER BY id ASC",
            block_height
        )
        .fetch_all(&self.client)
        .await?;
            let mut block_event_str = Vec::new();
            for row in row {
                block_event_str.push(load_event_str(
                    row.event_type,
                    &row.event,
                    &row.inscription_id,
                    &self.tickers,
                )?);
            }
            if block_event_str.is_empty() {
                return Ok(None);
            }
            Ok(Some(block_event_str.join(EVENT_SEPARATOR)))
        }
    }

    /// Stores the block's hash, time and cumulative hashes, and in the same
    /// transaction the BRC2.0 balance changes of `prog_balance_events`, the
    /// block's engine logs (see `prog_balances`).
    pub async fn set_block_hashes(
        &mut self,
        block_height: i32,
        block_hash: &str,
        block_traces_hash: &str,
        block_time: Option<i64>,
        prog_balance_events: &[prog_balances::BalanceEvent],
    ) -> Result<(), Box<dyn Error>> {
        let mut tx = self.client.begin().await?;

        prog_balances::write_block(&mut tx, block_height, prog_balance_events).await?;

        tracing::debug!(
            "Setting block hash for height {}: {}",
            block_height,
            block_hash
        );

        // Set block hash and time for the given block height
        sqlx::query!(
            "INSERT INTO brc20_block_hashes (block_height, block_hash, block_time) VALUES ($1, $2, $3)",
            block_height,
            block_hash,
            block_time
        )
        .execute(&mut *tx)
        .await?;

        // Set cumulative event hashes for the block
        let block_events_hash = sha256::digest(
            self.block_event_strings
                .get(&block_height)
                .unwrap_or(&String::new())
                .trim_end_matches(EVENT_SEPARATOR),
        );
        let cumulative_event_hash = self.get_cumulative_events_hash(block_height - 1).await?;
        let cumulative_event_hash = match cumulative_event_hash {
            Some(hash) => sha256::digest(hash + &block_events_hash),
            None => block_events_hash.clone(),
        };

        let previous_cumulative_trace_hash =
            self.get_cumulative_traces_hash(block_height - 1).await?;
        let cumulative_trace_hash = if !block_traces_hash.is_empty() {
            sha256::digest(previous_cumulative_trace_hash.unwrap_or_default() + block_traces_hash)
        } else {
            String::new()
        };

        self.block_event_strings.remove(&block_height);

        sqlx::query!(
            "INSERT INTO brc20_cumulative_event_hashes (block_height, block_event_hash, cumulative_event_hash, block_trace_hash, cumulative_trace_hash) VALUES ($1, $2, $3, $4, $5)",
            block_height,
            block_events_hash,
            cumulative_event_hash,
            block_traces_hash,
            cumulative_trace_hash
        )
        .execute(&mut *tx)
        .await?;

        if self.history == History::Window
            && let Some(deep) = block_height.checked_sub(MAX_ROLLBACK_DEPTH as i32)
        {
            history_window::prune(&mut tx, deep).await?;
        }

        tx.commit().await?;
        Ok(())
    }

    pub fn add_ticker(&mut self, ticker: &Ticker) -> Result<(), Box<dyn Error>> {
        if self.tickers.contains_key(&ticker.ticker) {
            return Err(format!("Ticker {} already exists", ticker.ticker).into());
        }
        self.tickers.insert(ticker.ticker.clone(), ticker.clone());

        self.new_tickers.push(ticker.clone());

        Ok(())
    }

    pub fn update_ticker(&mut self, updated_ticker: Ticker) -> Result<(), Box<dyn Error>> {
        if !self.tickers.contains_key(&updated_ticker.ticker) {
            return Err(format!("Ticker {} not found", updated_ticker.ticker).into());
        }
        self.tickers
            .insert(updated_ticker.ticker.clone(), updated_ticker.clone());

        self.ticker_updates.insert(
            updated_ticker.ticker.clone(),
            TickerUpdateData {
                remaining_supply: updated_ticker.remaining_supply,
                burned_supply: updated_ticker.burned_supply,
            },
        );

        Ok(())
    }

    pub fn get_ticker(&self, ticker: &str) -> Result<Option<Ticker>, Box<dyn Error>> {
        if let Some(ticker) = self.tickers.get(ticker) {
            return Ok(Some(ticker.clone()));
        }

        Ok(None)
    }

    async fn get_tickers(&self) -> Result<Vec<Ticker>, Box<dyn Error>> {
        let rows = sqlx::query!(
            "SELECT tick, original_tick, max_supply, remaining_supply, burned_supply, limit_per_mint, decimals, is_self_mint, deploy_inscription_id, block_height FROM brc20_tickers",
        )
        .fetch_all(&self.client)
        .await?;

        Ok(rows
            .into_iter()
            .map(|row| Ticker {
                ticker: row.tick,
                _max_supply: row.max_supply.to_u128().unwrap(),
                remaining_supply: row.remaining_supply.to_u128().unwrap(),
                burned_supply: row.burned_supply.to_u128().unwrap(),
                limit_per_mint: row.limit_per_mint.to_u128().unwrap(),
                decimals: row.decimals.to_u8().unwrap(),
                is_self_mint: row.is_self_mint,
                deploy_block_height: row.block_height,
                deploy_inscription_id: row.deploy_inscription_id,
                original_ticker: row.original_tick,
            })
            .collect())
    }

    pub async fn log_timer(
        &mut self,
        label: String,
        duration: u128,
        block_height: i32,
    ) -> Result<(), Box<dyn Error>> {
        if !self.save_logs {
            return Ok(());
        }
        self.log_timer_inserts
            .entry(block_height)
            .or_default()
            .entry(label)
            .or_default()
            .push(duration);
        Ok(())
    }

    pub async fn get_db_version(&self) -> Result<i32, Box<dyn Error>> {
        let row = sqlx::query!("select db_version from brc20_indexer_version")
            .fetch_one(&self.client)
            .await?;
        Ok(row.db_version)
    }

    pub async fn get_next_block_height(&self) -> Result<i32, Box<dyn Error>> {
        self.get_current_block_height()
            .await
            .map(|height| height + 1)
    }

    pub async fn get_current_block_height(&self) -> Result<i32, Box<dyn Error>> {
        self.bitcoin_rpc_cache.get_current_block_height().await
    }

    pub async fn get_block_hash(&self, block_height: i32) -> Result<String, Box<dyn Error>> {
        let row = sqlx::query!(
            "SELECT block_hash FROM brc20_block_hashes WHERE block_height = $1",
            block_height
        )
        .fetch_one(&self.client)
        .await?;
        Ok(row.block_hash)
    }

    /// The stored hash and time of `block_height`, the time `None` for a
    /// block indexed before block times were stored; `None` when no block is
    /// stored there.
    pub async fn get_block_hash_and_time(
        &self,
        block_height: i32,
    ) -> Result<Option<(String, Option<i64>)>, Box<dyn Error>> {
        Ok(sqlx::query_as::<_, (String, Option<i64>)>(
            "SELECT block_hash, block_time FROM brc20_block_hashes WHERE block_height = $1",
        )
        .bind(block_height)
        .fetch_optional(&self.client)
        .await?)
    }

    pub async fn should_index_extras(
        &self,
        brc20_block_height: i32,
        ord_block_height: i32,
    ) -> Result<bool, Box<dyn Error>> {
        // does brc20_unused_txes have any rows?
        let brc20_unused_txes_is_empty = sqlx::query("SELECT 1 FROM brc20_unused_txes LIMIT 1")
            .fetch_optional(&self.client)
            .await?
            .is_none();

        if !brc20_unused_txes_is_empty {
            return Ok(true);
        }

        let brc20_current_balances_is_empty =
            sqlx::query("SELECT 1 FROM brc20_current_balances LIMIT 1")
                .fetch_optional(&self.client)
                .await?
                .is_none();

        if !brc20_current_balances_is_empty {
            return Ok(true);
        }

        if brc20_block_height > ord_block_height - 10 {
            self.initial_index_of_extra_tables().await?;
            return Ok(true);
        }

        Ok(false)
    }

    pub async fn initial_index_of_extra_tables(&self) -> Result<(), Box<dyn Error>> {
        let mut tx = self.client.begin().await?;

        tracing::info!("Resetting brc20_unused_txes");

        sqlx::query("truncate table brc20_unused_txes restart identity;")
            .execute(&mut *tx)
            .await?;

        tracing::info!("Inserting unused txes");

        // Rebuild brc20_unused_txes entirely inside Postgres: select every
        // transfer-inscribe event with no matching transfer-transfer event
        // (the "unused" transfers) and insert them in a single statement.
        // The current balances below are built the same way. A single large
        // statement can outrun a server-side statement_timeout, so SET LOCAL
        // lifts it for this transaction only.
        sqlx::query("SET LOCAL statement_timeout = 0")
            .execute(&mut *tx)
            .await?;

        sqlx::query(AssertSqlSafe(format!(
            "insert into brc20_unused_txes
                    (inscription_id, tick, amount, current_holder_pkscript, current_holder_wallet, event_id, block_height)
                 select t.inscription_id,
                        t.event->>'tick',
                        (t.event->>'amount')::numeric,
                        t.event->>'source_pkScript',
                        t.event->>'source_wallet',
                        t.id,
                        t.block_height
                 from {events} t
                 where t.event_type = $1
                   and not exists (
                       select 1 from {events} t2
                       where t2.event_type = $2
                         and t2.inscription_id = t.inscription_id
                   );",
            events = self.events_table
        )))
        .bind(crate::types::events::TransferInscribeEvent::event_id())
        .bind(crate::types::events::TransferTransferEvent::event_id())
        .execute(&mut *tx)
        .await?;

        tracing::info!("Resetting brc20_current_balances");

        sqlx::query("truncate table brc20_current_balances restart identity;")
            .execute(&mut *tx)
            .await?;

        tracing::info!("Inserting current balances");

        // The newest history row per (pkscript, tick), by block height then
        // id as the balance reads order them, in one statement.
        let inserted = sqlx::query!(
            "INSERT INTO brc20_current_balances (pkscript, tick, overall_balance, available_balance, wallet, block_height)
             SELECT DISTINCT ON (pkscript, tick)
                    pkscript, tick, overall_balance, available_balance, wallet, block_height
             FROM brc20_historic_balances
             ORDER BY pkscript, tick, block_height DESC, id DESC"
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tracing::info!("Inserted {inserted} current balance(s)");

        // The holder counts follow the rebuilt balances.
        ticker_holders::recount_all_brc20(&mut tx).await?;

        tracing::info!("Initial index of extra tables completed");

        tx.commit().await?;

        Ok(())
    }

    pub async fn index_extra_tables(&mut self, block_height: i32) -> Result<(), Box<dyn Error>> {
        let mut tx = self.client.begin().await?;

        tracing::debug!("Indexing extra tables for block height {}", block_height);

        let balance_changes = sqlx::query(
            "select pkscript, wallet, tick, overall_balance, available_balance 
                 from brc20_historic_balances 
                 where block_height = $1
                 order by id asc;",
        )
        .bind(block_height)
        .fetch_all(&mut *tx)
        .await?;

        let mut balance_changes_map = HashMap::new();
        for row in balance_changes {
            let pkscript: String = row.get("pkscript");
            let wallet: String = row.get("wallet");
            let tick: String = row.get("tick");
            let overall_balance: BigDecimal = row.get("overall_balance");
            let available_balance: BigDecimal = row.get("available_balance");

            balance_changes_map.insert(
                (pkscript, tick),
                (wallet, overall_balance, available_balance),
            );
        }
        let changed_ticks: Vec<String> = balance_changes_map
            .keys()
            .map(|(_, tick)| tick.clone())
            .collect();
        for ((pkscript, tick), (wallet, overall_balance, available_balance)) in balance_changes_map
        {
            sqlx::query!(
                "INSERT INTO brc20_current_balances (pkscript, wallet, tick, overall_balance, available_balance, block_height) VALUES ($1, $2, $3, $4, $5, $6)
                     ON CONFLICT (sha256((pkscript)::bytea), tick)
                     DO UPDATE SET overall_balance = EXCLUDED.overall_balance
                                , available_balance = EXCLUDED.available_balance
                                , block_height = EXCLUDED.block_height;",
                pkscript,
                wallet,
                tick,
                overall_balance,
                available_balance,
                block_height
            )
            .execute(&mut *tx)
            .await?;
        }
        ticker_holders::recount_brc20(&mut tx, changed_ticks.iter().map(String::as_str)).await?;

        let events = sqlx::query(AssertSqlSafe(format!(
            "select event, id, event_type, inscription_id
                 from {} where block_height = $1 and (event_type = $2 or event_type = $3)
                 order by id asc;",
            self.events_table
        )))
        .bind(block_height)
        .bind(crate::types::events::TransferInscribeEvent::event_id())
        .bind(crate::types::events::TransferTransferEvent::event_id())
        .fetch_all(&mut *tx)
        .await?;

        for row in events {
            let new_event: serde_json::Value = row.get("event");
            let event_id: i64 = row.get("id");
            let event_type: i32 = row.get("event_type");
            let inscription_id: String = row.get("inscription_id");

            if event_type == crate::types::events::TransferInscribeEvent::event_id() {
                sqlx::query!(
                    "INSERT INTO brc20_unused_txes (inscription_id, tick, amount, current_holder_pkscript, current_holder_wallet, event_id, block_height)
                        VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (inscription_id) DO NOTHING;",
                    inscription_id,
                    new_event.get("tick").unwrap().as_str().unwrap(),
                    BigDecimal::from(new_event.get("amount").unwrap().as_str().unwrap().parse::<u128>().unwrap()),
                    new_event.get("source_pkScript").unwrap().as_str().unwrap(),
                    new_event.get("source_wallet").unwrap().as_str().unwrap(),
                    event_id,
                    block_height
                )
                .execute(&mut *tx)
                .await?;
            } else if event_type == crate::types::events::TransferTransferEvent::event_id() {
                sqlx::query!(
                    "DELETE FROM brc20_unused_txes WHERE inscription_id = $1",
                    inscription_id
                )
                .execute(&mut *tx)
                .await?;
            } else {
                panic!(
                    "Unknown event type {} for inscription_id {}",
                    event_type, inscription_id
                );
            }
        }

        tx.commit().await?;

        Ok(())
    }

    pub async fn check_residue(&self, block_height: i32) -> Result<bool, Box<dyn Error>> {
        for table_name in ALL_TABLES_WITH_BLOCK_HEIGHT.iter() {
            let row = sqlx::query(AssertSqlSafe(format!(
                "SELECT COALESCE(MAX(block_height), -1) AS max_block_height FROM {}",
                table_name
            )))
            .fetch_one(&self.client)
            .await;

            if let Ok(max_block_height) =
                row.and_then(|row| Row::try_get::<i32, _>(&row, "max_block_height"))
                && max_block_height != 0
                && block_height < max_block_height
            {
                tracing::info!(
                    "Residue found in table {}: max_block_height = {}, block_height = {}",
                    table_name,
                    max_block_height,
                    block_height
                );
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn reorg(&mut self, block_height: i32) -> Result<(), Box<dyn Error>> {
        let mut tx = self.client.begin().await?;

        tracing::info!("Starting reorg up to block height {}", block_height);

        // Extra tables that are not built yet stay empty, so their first
        // build near the tip is the full one.
        let extras_built = extras_built(&mut *tx).await?;

        sqlx::query("DELETE FROM brc20_tickers WHERE block_height > $1")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM brc20_logs WHERE block_height > $1")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        let res = sqlx::query(AssertSqlSafe(format!(
            "SELECT event FROM {} WHERE event_type = $1 AND block_height > $2",
            self.events_table
        )))
        .bind(MintInscribeEvent::event_id())
        .bind(block_height)
        .fetch_all(&mut *tx)
        .await?;
        let mut ticker_changes = HashMap::new();
        for row in res {
            let event: MintInscribeEvent = serde_json::from_value(row.get("event"))?;
            let ticker = event.ticker.clone();
            let amount = event.amount;
            // add amount to ticker_changes
            ticker_changes
                .entry(ticker)
                .and_modify(|e| *e += amount)
                .or_insert(amount);
        }
        // Update ticker remaining_supply based on ticker_changes
        for (ticker, change) in ticker_changes {
            sqlx::query!(
                "UPDATE brc20_tickers SET remaining_supply = remaining_supply + $1 WHERE tick = $2",
                BigDecimal::from(change),
                ticker
            )
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query("DELETE FROM brc20_historic_balances WHERE block_height > $1")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM brc20_bitcoin_rpc_result_cache WHERE block_height > $1")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        for events_table in ["brc20_events", "brc20_light_events"] {
            delete_parties(&mut tx, events_table, "e.block_height > $1", block_height).await?;
        }

        sqlx::query("DELETE FROM brc20_events WHERE block_height > $1")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM brc20_light_events WHERE block_height > $1")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM brc20_cumulative_event_hashes WHERE block_height > $1")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        sqlx::query("SELECT setval('brc20_bitcoin_rpc_result_cache_id_seq', max(id)) from brc20_bitcoin_rpc_result_cache;")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        sqlx::query("SELECT setval('brc20_cumulative_event_hashes_id_seq', max(id)) from brc20_cumulative_event_hashes;")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        sqlx::query("SELECT setval('brc20_tickers_id_seq', max(id)) from brc20_tickers;")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        sqlx::query("SELECT setval('brc20_historic_balances_id_seq', max(id)) from brc20_historic_balances;")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        sqlx::query("SELECT setval('brc20_events_id_seq', max(id)) from brc20_events;")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        sqlx::query("SELECT setval('brc20_light_events_id_seq', max(id)) from brc20_light_events;")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM brc20_block_hashes WHERE block_height > $1")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        sqlx::query("SELECT setval('brc20_block_hashes_id_seq', max(id)) from brc20_block_hashes;")
            .bind(block_height)
            .execute(&mut *tx)
            .await?;

        prog_balances::reorg(&mut tx, block_height).await?;

        if extras_built {
            reorg_extra_tables(&mut tx, &self.events_table, block_height).await?;
        } else {
            tracing::info!("The extra tables are not built yet; the reorg leaves them empty");
        }

        tx.commit().await?;

        tracing::info!("Reorg completed up to block height {}", block_height);

        self.fetch_current_event_id().await?;

        self.tickers.clear();
        self.cached_events.clear();
        self.transfer_validity_cache.clear();
        self.balance_cache.clear();
        self.new_tickers.clear();
        self.ticker_updates.clear();
        self.event_inserts.clear();
        self.balance_updates.clear();

        for ticker in self.get_tickers().await? {
            self.tickers.insert(ticker.ticker.clone(), ticker);
        }

        Ok(())
    }

    pub async fn get_cumulative_events_hash(
        &self,
        block_height: i32,
    ) -> Result<Option<String>, Box<dyn Error>> {
        Ok(sqlx::query!(
            "SELECT cumulative_event_hash FROM brc20_cumulative_event_hashes WHERE block_height = $1",
            block_height
        )
        .fetch_optional(&self.client)
        .await?.map(|r| r.cumulative_event_hash))
    }

    pub async fn get_cumulative_traces_hash(
        &self,
        block_height: i32,
    ) -> Result<Option<String>, Box<dyn Error>> {
        Ok(sqlx::query!(
            "SELECT cumulative_trace_hash FROM brc20_cumulative_event_hashes WHERE block_height = $1",
            block_height
        )
        .fetch_optional(&self.client)
        .await?.map(|r| r.cumulative_trace_hash))
    }

    pub async fn get_block_events_hash(
        &self,
        block_height: i32,
    ) -> Result<Option<String>, Box<dyn Error>> {
        Ok(sqlx::query!(
            "SELECT block_event_hash FROM brc20_cumulative_event_hashes WHERE block_height = $1",
            block_height
        )
        .fetch_optional(&self.client)
        .await?
        .map(|r| r.block_event_hash))
    }

    pub fn get_event_key<T>(&self, inscription_id: &str) -> String
    where
        T: Event,
    {
        format!("{}{}", T::event_id(), inscription_id)
    }

    pub async fn get_event_with_type<T>(
        &self,
        inscription_id: &str,
    ) -> Result<Option<T>, Box<dyn Error>>
    where
        T: Event + for<'de> Deserialize<'de>,
    {
        if let Some(event) = self
            .cached_events
            .get(self.get_event_key::<T>(inscription_id).as_str())
        {
            return serde_json::from_value(event.clone())
                .map(Some)
                .map_err(|e| e.into());
        }

        if self.light_client_mode {
            let row = sqlx::query!(
                "SELECT event FROM brc20_light_events WHERE inscription_id = $1 AND event_type = $2",
                inscription_id,
                T::event_id()
            )
            .fetch_optional(&self.client)
            .await?;

            if let Some(row) = row {
                let event: T = serde_json::from_value(row.event)?;
                Ok(Some(event))
            } else {
                Ok(None)
            }
        } else {
            let row = sqlx::query!(
                "SELECT event FROM brc20_events WHERE inscription_id = $1 AND event_type = $2",
                inscription_id,
                T::event_id()
            )
            .fetch_optional(&self.client)
            .await?;

            if let Some(row) = row {
                let event: T = serde_json::from_value(row.event)?;
                Ok(Some(event))
            } else {
                Ok(None)
            }
        }
    }

    /// Returns the event ID of the last event added to the database.
    pub fn add_event<T>(
        &mut self,
        block_height: i32,
        inscription_id: &str,
        event: &T,
        decimals: Option<u8>,
    ) -> Result<i64, Box<dyn Error>>
    where
        T: Event + Serialize + std::fmt::Debug,
    {
        self.cache_event(block_height, inscription_id, event, decimals.unwrap_or(0))?;

        self.event_inserts.push(EventRecord {
            event_id: self.current_event_id,
            event_type_id: T::event_id(),
            block_height,
            inscription_id: inscription_id.to_string(),
            event: serde_json::to_value(event)?,
        });

        self.current_event_id += 1;
        Ok(self.current_event_id - 1)
    }

    pub fn add_light_event<T>(
        &mut self,
        block_height: i32,
        inscription_id: &str,
        event: &mut T,
        decimals: u8,
    ) -> Result<i64, Box<dyn Error>>
    where
        T: Event + Serialize + std::fmt::Debug,
    {
        // Wallet types are not trusted, as they are not part of the event hash data.
        // Re-calculation helps us ensure that the wallet data is accurate.
        event.calculate_wallets(self.network);

        self.cache_event(block_height, inscription_id, event, decimals)?;

        self.light_event_inserts.push(LightEventRecord {
            block_height,
            event_id: self.current_event_id,
            event_type_id: T::event_id(),
            inscription_id: inscription_id.to_string(),
            event: serde_json::to_value(event)?,
        });

        self.current_event_id += 1;
        Ok(self.current_event_id - 1)
    }

    pub fn cache_event<T>(
        &mut self,
        block_height: i32,
        inscription_id: &str,
        event: &T,
        decimals: u8,
    ) -> Result<(), Box<dyn Error>>
    where
        T: Event + Serialize + std::fmt::Debug,
    {
        tracing::debug!(
            "Storing event string for inscription_id: {}, block_height: {}, event: {:?}",
            inscription_id,
            block_height,
            event
        );

        if self
            .cached_events
            .contains_key(&self.get_event_key::<T>(inscription_id))
        {
            return Err(format!(
                "Light event for inscription_id {} and event_type {} already exists",
                inscription_id,
                T::event_name()
            )
            .into());
        }

        self.block_event_strings
            .entry(block_height)
            .or_default()
            .push_str(&format!(
                "{}{}",
                event.get_event_str(inscription_id, decimals),
                EVENT_SEPARATOR
            ));

        self.cached_events.insert(
            self.get_event_key::<T>(inscription_id),
            serde_json::to_value(event)?,
        );

        Ok(())
    }

    pub async fn cache_bitcoin_rpc_request(
        &mut self,
        request: &[u8],
        response: &Bytes,
    ) -> Result<(), Box<dyn Error>> {
        self.bitcoin_rpc_cache.cache(request, response).await
    }

    pub async fn get_transfer_validity(
        &mut self,
        inscription_id: &str,
        inscribe_event_id: i32,
        transfer_event_id: i32,
    ) -> Result<TransferValidity, Box<dyn Error>> {
        if let Some(validity) = self.transfer_validity_cache.get(inscription_id) {
            return Ok(validity.clone());
        }

        let validity = if self.light_client_mode {
            let row = sqlx::query!(
            "SELECT COALESCE(SUM(CASE WHEN event_type = $1 THEN 1 ELSE 0 END), 0) AS inscr_cnt,
                        COALESCE(SUM(CASE WHEN event_type = $2 THEN 1 ELSE 0 END), 0) AS transfer_cnt
                        FROM brc20_light_events WHERE inscription_id = $3"
        ,inscribe_event_id, transfer_event_id, inscription_id)
        .fetch_optional(&self.client)
        .await?;

            match row {
                Some(row) => {
                    if row.inscr_cnt != Some(1) {
                        TransferValidity::Invalid
                    } else if row.transfer_cnt != Some(0) {
                        TransferValidity::Used
                    } else {
                        TransferValidity::Valid
                    }
                }
                None => TransferValidity::Invalid,
            }
        } else {
            let row = sqlx::query!(
            "SELECT COALESCE(SUM(CASE WHEN event_type = $1 THEN 1 ELSE 0 END), 0) AS inscr_cnt,
                        COALESCE(SUM(CASE WHEN event_type = $2 THEN 1 ELSE 0 END), 0) AS transfer_cnt
                        FROM brc20_events WHERE inscription_id = $3"
        ,inscribe_event_id, transfer_event_id, inscription_id)
        .fetch_optional(&self.client)
        .await?;

            match row {
                Some(row) => {
                    if row.inscr_cnt != Some(1) {
                        TransferValidity::Invalid
                    } else if row.transfer_cnt != Some(0) {
                        TransferValidity::Used
                    } else {
                        TransferValidity::Valid
                    }
                }
                None => TransferValidity::Invalid,
            }
        };

        self.transfer_validity_cache
            .insert(inscription_id.to_string(), validity.clone());
        Ok(validity)
    }

    pub fn set_transfer_validity(&mut self, inscription_id: &str, validity: TransferValidity) {
        self.transfer_validity_cache
            .insert(inscription_id.to_string(), validity);
    }

    pub async fn get_balance_all_tickers(
        &mut self,
        pkscript: &str,
    ) -> Result<BTreeMap<String, Brc20Balance>, Box<dyn Error>> {
        let rows = sqlx::query!(
            "SELECT DISTINCT ON (tick)
                tick,
                overall_balance,
                available_balance
            FROM brc20_historic_balances
            WHERE sha256((pkscript)::bytea) = sha256(($1::text)::bytea) AND pkscript = $1
            ORDER BY tick, block_height DESC, id DESC;",
            pkscript
        )
        .fetch_all(&self.client)
        .await?;

        let mut balances = BTreeMap::new();

        for row in rows {
            let Some(overall_balance) = row.overall_balance.to_u128() else {
                return Err("Invalid overall balance".into());
            };

            let Some(available_balance) = row.available_balance.to_u128() else {
                return Err("Invalid available balance".into());
            };

            if !balances.contains_key(&row.tick) {
                let balance = Brc20Balance {
                    overall_balance,
                    available_balance,
                };
                self.balance_cache
                    .insert(format!("{}:{}", row.tick, pkscript), balance.clone());
                balances.insert(row.tick.clone(), balance);
            }
        }

        Ok(balances)
    }

    pub async fn get_balance(
        &mut self,
        ticker: &str,
        pkscript: &str,
    ) -> Result<Brc20Balance, Box<dyn Error>> {
        if let Some(balance) = self.balance_cache.get(&format!("{}:{}", ticker, pkscript)) {
            return Ok(balance.clone());
        }

        let row = sqlx::query!(
            "SELECT 
                overall_balance, available_balance
                FROM brc20_historic_balances
                WHERE tick = $2 AND sha256((pkscript)::bytea) = sha256(($1::text)::bytea)
                  AND pkscript = $1
                ORDER BY block_height DESC, id DESC LIMIT 1;",
            pkscript,
            ticker
        )
        .fetch_optional(&self.client)
        .await?;

        if row.is_none() {
            return Ok(Brc20Balance {
                overall_balance: 0,
                available_balance: 0,
            });
        }

        let Some(overall_balance) = row.as_ref().and_then(|r| r.overall_balance.to_u128()) else {
            return Err("Invalid overall balance".into());
        };

        let Some(available_balance) = row.as_ref().and_then(|r| r.available_balance.to_u128())
        else {
            return Err("Invalid available balance".into());
        };

        let balance = Brc20Balance {
            overall_balance,
            available_balance,
        };
        self.balance_cache
            .insert(format!("{}:{}", ticker, pkscript), balance.clone());

        Ok(balance)
    }

    pub fn update_balance(
        &mut self,
        ticker: &str,
        pkscript: &str,
        wallet: &str,
        balance: &Brc20Balance,
        block_height: i32,
    ) -> Result<(), Box<dyn Error>> {
        self.balance_cache
            .insert(format!("{}:{}", ticker, pkscript), balance.clone());

        self.balance_updates.push(BalanceUpdateData {
            ticker: ticker.to_string(),
            pkscript: pkscript.to_string(),
            wallet: wallet.to_string(),
            overall_balance: balance.overall_balance,
            available_balance: balance.available_balance,
            block_height,
        });

        Ok(())
    }

    pub async fn flush_queries_to_db(&mut self) -> Result<(), Box<dyn Error>> {
        let mut tx = self.client.begin().await?;

        let evm_address_rows = evm_addresses::rows_for_events(
            self.event_inserts
                .iter()
                .map(|event| (event.event_type_id, &event.event))
                .chain(
                    self.light_event_inserts
                        .iter()
                        .map(|event| (event.event_type_id, &event.event)),
                ),
            self.network,
        );
        evm_addresses::insert_rows(&mut tx, evm_addresses::TABLE, &evm_address_rows).await?;

        if !self.log_timer_inserts.is_empty() {
            let mut all_log_data = Vec::new();
            let mut all_log_block_heights = Vec::new();
            for (block_height, logs) in &self.log_timer_inserts {
                for (label, durations_ns) in logs {
                    all_log_block_heights.push(*block_height);
                    all_log_data.push(json!({
                        "label": label,
                        "total_duration_ns": durations_ns.iter().sum::<u128>(),
                        "count": durations_ns.len()
                    }));
                }
            }

            sqlx::query!(
                "INSERT INTO brc20_logs (block_height, log_data) SELECT * FROM UNNEST
                ($1::int4[], $2::jsonb[])",
                &all_log_block_heights,
                &all_log_data,
            )
            .execute(&mut *tx)
            .await?;

            self.log_timer_inserts.clear();
        }

        if !self.new_tickers.is_empty() {
            let mut all_tickers = Vec::new();
            let mut all_original_tickers = Vec::new();
            let mut all_remaining_supplies = Vec::new();
            let mut all_burned_supplies = Vec::new();
            let mut all_limit_per_mints = Vec::new();
            let mut all_decimals = Vec::new();
            let mut all_is_self_mints = Vec::new();
            let mut all_deploy_inscription_ids = Vec::new();
            let mut all_deploy_block_heights = Vec::new();
            for ticker in &self.new_tickers {
                all_tickers.push(ticker.ticker.clone());
                all_original_tickers.push(ticker.original_ticker.clone());
                all_remaining_supplies.push(BigDecimal::from(ticker.remaining_supply));
                all_burned_supplies.push(BigDecimal::from(ticker.burned_supply));
                all_limit_per_mints.push(BigDecimal::from(ticker.limit_per_mint));
                all_decimals.push(ticker.decimals as i32);
                all_is_self_mints.push(ticker.is_self_mint);
                all_deploy_inscription_ids.push(ticker.deploy_inscription_id.clone());
                all_deploy_block_heights.push(ticker.deploy_block_height);
            }

            sqlx::query!(
                "INSERT INTO brc20_tickers (tick, original_tick, max_supply, remaining_supply, burned_supply, limit_per_mint, decimals, is_self_mint, deploy_inscription_id, block_height) SELECT * FROM UNNEST
                ($1::text[], $2::text[], $3::numeric(40)[], $4::numeric(40)[], $5::numeric(40)[], $6::numeric(40)[], $7::int4[], $8::boolean[], $9::text[], $10::int4[])",
                &all_tickers,
                &all_original_tickers,
                &all_remaining_supplies,
                &all_remaining_supplies,
                &all_burned_supplies,
                &all_limit_per_mints,
                &all_decimals,
                &all_is_self_mints,
                &all_deploy_inscription_ids,
                &all_deploy_block_heights
            )
            .execute(&mut *tx)
            .await?;

            self.new_tickers.clear();
        }

        if !self.ticker_updates.is_empty() {
            for (ticker_name, update_data) in &self.ticker_updates {
                sqlx::query!(
                    "UPDATE brc20_tickers SET remaining_supply = $1, burned_supply = $2 WHERE tick = $3",
                    BigDecimal::from(update_data.remaining_supply),
                    BigDecimal::from(update_data.burned_supply),
                    ticker_name
                )
                .execute(&mut *tx)
                .await?;
            }
            self.ticker_updates.clear();
        }

        if !self.event_inserts.is_empty() {
            let mut all_event_ids = Vec::new();
            let mut all_event_type_ids = Vec::new();
            let mut all_block_heights = Vec::new();
            let mut all_inscription_ids = Vec::new();
            let mut all_events = Vec::new();
            for event_data in &self.event_inserts {
                all_event_ids.push(event_data.event_id);
                all_event_type_ids.push(event_data.event_type_id);
                all_block_heights.push(event_data.block_height);
                all_inscription_ids.push(event_data.inscription_id.clone());
                all_events.push(event_data.event.clone());
            }
            sqlx::query!(
                "INSERT INTO brc20_events (id, event_type, block_height, inscription_id, event) SELECT * FROM UNNEST
                ($1::bigint[], $2::int4[], $3::int4[], $4::text[], $5::jsonb[])",
                &all_event_ids,
                &all_event_type_ids,
                &all_block_heights,
                &all_inscription_ids,
                &all_events
            )
            .execute(&mut *tx)
            .await?;
            insert_parties(&mut tx, &all_event_ids, &all_events).await?;

            self.event_inserts.clear();
        }

        if !self.light_event_inserts.is_empty() {
            let mut all_event_ids = Vec::new();
            let mut all_event_type_ids = Vec::new();
            let mut all_block_heights = Vec::new();
            let mut all_inscription_ids = Vec::new();
            let mut all_events = Vec::new();
            for event_data in &self.light_event_inserts {
                all_event_ids.push(event_data.event_id);
                all_event_type_ids.push(event_data.event_type_id);
                all_block_heights.push(event_data.block_height);
                all_inscription_ids.push(event_data.inscription_id.clone());
                all_events.push(event_data.event.clone());
            }
            sqlx::query!(
                "INSERT INTO brc20_light_events (id, event_type, block_height, inscription_id, event) SELECT * FROM UNNEST
                ($1::bigint[], $2::int4[], $3::int4[], $4::text[], $5::jsonb[])",
                &all_event_ids,
                &all_event_type_ids,
                &all_block_heights,
                &all_inscription_ids,
                &all_events
            )
            .execute(&mut *tx)
            .await?;
            insert_parties(&mut tx, &all_event_ids, &all_events).await?;

            self.light_event_inserts.clear();
        }

        let bitcoin_rpc_buffer = self.bitcoin_rpc_cache.buffer().clone();
        let mut all_methods = Vec::new();
        let mut all_requests = Vec::new();
        let mut all_responses = Vec::new();
        let mut all_block_heights = Vec::new();
        for (request, result) in snapshot_buffer(&bitcoin_rpc_buffer) {
            all_requests.push(request);
            all_methods.push(result.method);
            all_responses.push(result.response);
            all_block_heights.push(result.block_height);
        }
        if !all_requests.is_empty() {
            sqlx::query!(
                "INSERT INTO brc20_bitcoin_rpc_result_cache (method, request, response, block_height) SELECT * FROM UNNEST
                ($1::text[], $2::jsonb[], $3::jsonb[], $4::int4[])",
                &all_methods,
                &all_requests,
                &all_responses,
                &all_block_heights
            )
            .execute(&mut *tx)
            .await?;
        }

        if !self.balance_updates.is_empty() {
            let mut all_pkscripts = Vec::new();
            let mut all_wallets = Vec::new();
            let mut all_tickers = Vec::new();
            let mut all_overall_balances = Vec::new();
            let mut all_available_balances = Vec::new();
            let mut all_block_heights = Vec::new();
            for balance_update in &self.balance_updates {
                all_pkscripts.push(balance_update.pkscript.clone());
                all_wallets.push(balance_update.wallet.clone());
                all_tickers.push(balance_update.ticker.clone());
                all_overall_balances.push(BigDecimal::from(balance_update.overall_balance));
                all_available_balances.push(BigDecimal::from(balance_update.available_balance));
                all_block_heights.push(balance_update.block_height);
            }
            sqlx::query!(
                "INSERT INTO brc20_historic_balances (pkscript, wallet, tick,
                overall_balance, available_balance, block_height) SELECT * FROM UNNEST
                ($1::text[], $2::text[], $3::text[], $4::numeric(40)[], $5::numeric(40)[], $6::int4[])",
                &all_pkscripts,
                &all_wallets,
                &all_tickers,
                &all_overall_balances,
                &all_available_balances,
                &all_block_heights
            )
            .execute(&mut *tx)
            .await?;

            self.balance_updates.clear();
        }

        tx.commit().await?;
        // The buffered results stay visible to the source until their rows are
        // committed.
        remove_committed(&bitcoin_rpc_buffer, &all_requests);
        Ok(())
    }

    pub fn clear_caches(&mut self) {
        if !self.new_tickers.is_empty()
            || !self.ticker_updates.is_empty()
            || !self.event_inserts.is_empty()
            || !self.balance_updates.is_empty()
        {
            panic!("clear caches called while there are pending updates");
        }
        self.transfer_validity_cache.clear();
        self.cached_events.clear();
        self.balance_cache.clear();
    }

    pub async fn reset(&mut self) -> Result<(), Box<dyn Error>> {
        sqlx::raw_sql(AssertSqlSafe(
            SqlFiles::get_sql_file("db_reset.sql").unwrap(),
        ))
        .execute(&self.client)
        .await?;

        Ok(())
    }
}
