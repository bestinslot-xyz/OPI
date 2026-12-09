//! A module's database.
//!
//! Routes query the pool with sqlx's checked macros (`query!`,
//! `query_as!`, `query_scalar!`), whose offline data lives in
//! `crates/opi-api/.sqlx`. Each parameter is the Rust type Postgres infers
//! for it, the type node-pg's untyped text parameters resolve to; the
//! [`params`](crate::params) helpers parse a JS value into that type with
//! Postgres's input rules. Each result column maps to its node-pg JSON form
//! through [`pg_json`](crate::pg_json).
//!
//! Every connection starts with the startup option
//! `plan_cache_mode=force_custom_plan`, which needs Postgres 12 or newer.
//! node-pg sends every query as an unnamed statement, which Postgres plans
//! at each execution with that execution's parameter values. sqlx caches a
//! named statement per connection, which Postgres may switch to a generic
//! plan from its sixth execution on, and a query without a full ORDER BY
//! (a GROUP BY, say) then lists its rows in another order. Custom plans keep
//! node-pg's planning for every statement. A pooler that drops startup
//! options loses this; [`Db::plan_cache_mode`] reads the effective value so
//! the server can warn about it.
//!
//! Every connection also starts with `statement_timeout` set to
//! DB_STATEMENT_TIMEOUT_MS (default 30 s), so Postgres cancels a statement
//! that runs longer. A route that runs longer statements raises it for its
//! own transaction with `SET LOCAL` (see [`set_local_statement_timeout`]).
//!
//! sqlx sets the session `TimeZone` to UTC when it connects, where node-pg
//! keeps the server's default. A timestamptz still reaches the client as
//! the same instant: binary values carry no zone, and a timestamptz cast to
//! text carries its offset, which node-pg's date parser applies. SQL whose
//! result depends on the session time zone (`now()::date`, `timestamptz::date`,
//! `to_char` on a timestamptz, `AT TIME ZONE` without a zone name, ...) would
//! answer differently, so no route may use it.

use {
    crate::{config::DbConfig, config::Module, js::JsValue, params::IntRules, pg_json::ToJs},
    anyhow::{Result, anyhow},
    sqlx::{
        PgConnection, PgPool,
        postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
    },
    std::{sync::Arc, time::Duration},
    tokio::sync::OnceCell,
};

#[cfg(test)]
mod tests;

type FakeHeights = dyn Fn(Module) -> Result<JsValue> + Send + Sync;

/// The `plan_cache_mode` every connection starts with.
pub const PLAN_CACHE_MODE: &str = "force_custom_plan";

/// Sets `statement_timeout` to `timeout` (at most Postgres's largest,
/// 2147483647 ms) until the transaction `conn` is in ends.
pub async fn set_local_statement_timeout(
    conn: &mut PgConnection,
    timeout: Duration,
) -> Result<(), sqlx::Error> {
    let ms = timeout.as_millis().clamp(1, i32::MAX as u128).to_string();
    sqlx::query("select set_config('statement_timeout', $1, true)")
        .bind(ms)
        .execute(conn)
        .await?;
    Ok(())
}

/// A module's database: Postgres pools, or a test double that answers
/// only [`Db::latest_block_height`].
#[derive(Clone)]
pub struct Db {
    inner: Arc<Inner>,
}

enum Inner {
    Pg {
        pool: PgPool,
        /// The pool [`Db::latest_block_height`] reads on, apart from the
        /// route pool so that slow route queries holding every route
        /// connection leave `/v1/status` answering.
        height_pool: PgPool,
        /// The integer input rules of the server, read once.
        int_rules: OnceCell<IntRules>,
    },
    Fake(Box<FakeHeights>),
}

/// The connections of the pool [`Db::latest_block_height`] reads on.
pub const HEIGHT_POOL_CONNECTIONS: u32 = 2;

impl Db {
    /// Two pools for `config` that connect on first use, as node-pg's does:
    /// the route pool of at most `max` connections, and the
    /// [`latest_block_height`](Self::latest_block_height) pool of
    /// [`HEIGHT_POOL_CONNECTIONS`]. A query fails when its pool has no
    /// connection available within the connect timeout.
    pub fn connect_lazy(config: &DbConfig) -> Result<Db> {
        let mut options = PgConnectOptions::new()
            .host(&config.host)
            .username(&config.user)
            .database(&config.database)
            // ssl: true encrypts without verifying the server certificate,
            // which matches node-pg with NODE_TLS_REJECT_UNAUTHORIZED=0
            .ssl_mode(if config.ssl {
                PgSslMode::Require
            } else {
                PgSslMode::Disable
            })
            // node-pg leaves extra_float_digits at the server's setting,
            // which shapes the float text of a `::text` cast
            .extra_float_digits(None)
            .options([
                ("plan_cache_mode", PLAN_CACHE_MODE),
                (
                    "statement_timeout",
                    config.statement_timeout_ms()?.to_string().as_str(),
                ),
            ]);
        if let Some(port) = config.pg_port()? {
            options = options.port(port);
        }
        // node-pg treats an empty password as unset (PGPASSWORD, .pgpass)
        if let Some(password) = config.password.as_deref().filter(|p| !p.is_empty()) {
            options = options.password(password);
        }
        let acquire_timeout = Duration::from_millis(config.connection_timeout_ms);
        let pool = PgPoolOptions::new()
            .max_connections(config.max_connections()?)
            .acquire_timeout(acquire_timeout)
            .connect_lazy_with(options.clone());
        let height_pool = PgPoolOptions::new()
            .max_connections(HEIGHT_POOL_CONNECTIONS)
            .acquire_timeout(acquire_timeout)
            .connect_lazy_with(options);
        Ok(Db::from_pools(pool, height_pool))
    }

    /// A database whose routes and
    /// [`latest_block_height`](Self::latest_block_height) share `pool`.
    pub fn from_pool(pool: PgPool) -> Db {
        Db::from_pools(pool.clone(), pool)
    }

    /// A database whose routes query `pool` and whose
    /// [`latest_block_height`](Self::latest_block_height) reads on
    /// `height_pool`.
    pub fn from_pools(pool: PgPool, height_pool: PgPool) -> Db {
        Db {
            inner: Arc::new(Inner::Pg {
                pool,
                height_pool,
                int_rules: OnceCell::new(),
            }),
        }
    }

    /// The integer input rules of the server behind the pool. The server
    /// reports its `server_version` (as `14.15`, say) to every connection
    /// as it starts, and sqlx parses it into a version number, so no query
    /// runs. The first call reads it from a pooled connection and later
    /// calls reuse it; a failed read is retried on the next call. A test
    /// double answers the Postgres 14 rules.
    pub async fn int_rules(&self) -> Result<IntRules> {
        let (pool, int_rules) = match &*self.inner {
            Inner::Fake(_) => return Ok(IntRules::Pg14),
            Inner::Pg {
                pool, int_rules, ..
            } => (pool, int_rules),
        };
        let rules = int_rules
            .get_or_try_init(|| async {
                let connection = pool.acquire().await?;
                let version = connection
                    .server_version_num()
                    .ok_or_else(|| anyhow!("the server reported no server_version_num"))?;
                anyhow::Ok(IntRules::for_server_version(version))
            })
            .await?;
        Ok(*rules)
    }

    /// The `plan_cache_mode` a pooled connection runs with (`SHOW
    /// plan_cache_mode`). A test double answers the mode every connection
    /// is meant to start with.
    pub async fn plan_cache_mode(&self) -> Result<String> {
        let pool = match &*self.inner {
            Inner::Fake(_) => return Ok(PLAN_CACHE_MODE.to_string()),
            Inner::Pg { pool, .. } => pool,
        };
        let mode = sqlx::query_scalar!("SHOW plan_cache_mode")
            .fetch_one(pool)
            .await?;
        mode.ok_or_else(|| anyhow!("SHOW plan_cache_mode returned null"))
    }

    /// A test double: `heights(module)` answers
    /// [`latest_block_height`](Self::latest_block_height); every other
    /// query fails.
    pub fn fake(heights: impl Fn(Module) -> Result<JsValue> + Send + Sync + 'static) -> Db {
        Db {
            inner: Arc::new(Inner::Fake(Box::new(heights))),
        }
    }

    /// The pool route queries run on. A test double has none, so a route
    /// that queries it fails with the 500 answer.
    pub fn pool(&self) -> Result<&PgPool> {
        match &*self.inner {
            Inner::Pg { pool, .. } => Ok(pool),
            Inner::Fake(_) => Err(anyhow!("a test database runs no queries")),
        }
    }

    /// `(await query('SELECT max(block_height) as max_block_height FROM
    /// <module>_block_hashes;')).rows[0].max_block_height`: a number, or
    /// null for an empty table. Reads on the height pool, so it waits for
    /// no route query.
    pub async fn latest_block_height(&self, module: Module) -> Result<JsValue> {
        let pool = match &*self.inner {
            Inner::Fake(heights) => return heights(module),
            Inner::Pg { height_pool, .. } => height_pool,
        };
        let height: Option<i32> =
            match module {
                Module::Brc20 => {
                    sqlx::query_scalar!(
                        "SELECT max(block_height) as max_block_height FROM brc20_block_hashes;"
                    )
                    .fetch_one(pool)
                    .await?
                }
                Module::Bitmap => {
                    sqlx::query_scalar!(
                        "SELECT max(block_height) as max_block_height FROM bitmap_block_hashes;"
                    )
                    .fetch_one(pool)
                    .await?
                }
                Module::Sns => {
                    sqlx::query_scalar!(
                        "SELECT max(block_height) as max_block_height FROM sns_block_hashes;"
                    )
                    .fetch_one(pool)
                    .await?
                }
                Module::Runes => {
                    sqlx::query_scalar!(
                        "SELECT max(block_height) as max_block_height FROM runes_block_hashes;"
                    )
                    .fetch_one(pool)
                    .await?
                }
                Module::Inscriptions => sqlx::query_scalar!(
                    "SELECT max(block_height) as max_block_height FROM inscriptions_block_hashes;"
                )
                .fetch_one(pool)
                .await?,
                Module::Utxos => {
                    sqlx::query_scalar!(
                        "SELECT max(block_height) as max_block_height FROM utxos_block_hashes;"
                    )
                    .fetch_one(pool)
                    .await?
                }
            };
        Ok(height.to_js())
    }
}
