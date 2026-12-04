CREATE TABLE public.brc20_block_hashes (
	id bigserial NOT NULL,
	block_height int4 NOT NULL,
	block_hash text NOT NULL,
	block_time int8,
	CONSTRAINT brc20_block_hashes_pk PRIMARY KEY (id)
);
CREATE UNIQUE INDEX brc20_block_hashes_block_height_idx ON public.brc20_block_hashes USING btree (block_height);
CREATE INDEX IF NOT EXISTS brc20_block_hashes_block_hash_idx ON public.brc20_block_hashes USING btree (block_hash);

CREATE TABLE public.brc20_historic_balances (
	id bigserial NOT NULL,
	pkscript text NOT NULL,
	wallet text NULL,
	tick text NOT NULL,
	overall_balance numeric(40) NOT NULL,
	available_balance numeric(40) NOT NULL,
	block_height int4 NOT NULL,
	CONSTRAINT brc20_historic_balances_pk PRIMARY KEY (id)
);
CREATE INDEX brc20_historic_balances_block_height_idx ON public.brc20_historic_balances USING btree (block_height);
-- pkScripts are keyed by sha256 in btree indexes (a script can be longer
-- than a btree key); the hex text reads as its ASCII bytes. The snapshot
-- indexes split the scripts at 2048 hex digits, which fit a btree key.
CREATE INDEX IF NOT EXISTS brc20_historic_balances_pkscript_sha256_tick_height_id_idx ON public.brc20_historic_balances USING btree (sha256((pkscript)::bytea), tick, block_height DESC, id DESC);
CREATE INDEX IF NOT EXISTS brc20_historic_balances_snapshot_short_idx ON public.brc20_historic_balances USING btree (tick, pkscript, block_height DESC, id DESC) INCLUDE (wallet, overall_balance, available_balance) WHERE (length(pkscript) <= 2048);
CREATE INDEX IF NOT EXISTS brc20_historic_balances_snapshot_long_idx ON public.brc20_historic_balances USING btree (tick, block_height) WHERE (length(pkscript) > 2048);

CREATE TABLE public.brc20_events (
	id bigserial NOT NULL,
	event_type int4 NOT NULL,
	block_height int4 NOT NULL,
	inscription_id text NOT NULL,
	"event" jsonb NOT NULL,
	CONSTRAINT events_pk PRIMARY KEY (id)
);
CREATE UNIQUE INDEX brc20_events_inscription_id_event_type_idx ON public.brc20_events USING btree (inscription_id, event_type);
CREATE INDEX brc20_events_block_height_idx ON public.brc20_events USING btree (block_height);

CREATE TABLE public.brc20_light_events (
	id bigserial NOT NULL,
	event_type int4 NOT NULL,
	block_height int4 NOT NULL,
	inscription_id text NOT NULL,
	"event" jsonb NOT NULL,
	CONSTRAINT light_events_pk PRIMARY KEY (id)
);
CREATE UNIQUE INDEX brc20_light_events_inscription_id_event_type_idx ON public.brc20_light_events USING btree (inscription_id, event_type);
CREATE INDEX brc20_light_events_block_height_idx ON public.brc20_light_events USING btree (block_height);

-- The pkScripts of an event's parties (deployer, minted, source, spent,
-- predeployer), decoded from lowercase hex, without duplicates. A value
-- that is empty or not lowercase hex is no party.
CREATE OR REPLACE FUNCTION public.brc20_event_party_pkscripts(e jsonb) RETURNS bytea[]
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
	SELECT coalesce(array_agg(DISTINCT decode(k, 'hex')), '{}')
	FROM unnest(ARRAY[e ->> 'deployer_pkScript', e ->> 'minted_pkScript', e ->> 'source_pkScript',
	                  e ->> 'spent_pkScript', e ->> 'predeployer_pkScript']) AS k
	WHERE k ~ '^([0-9a-f]{2})+$'
$$;

-- An event's category: deploy (deploy and predeploy inscriptions), mint,
-- transfer (transfer inscriptions and the transfers not spent to the BRC2.0
-- module's pkScript), wrap (the transfers spent to it), unwrap (BRC2.0
-- withdraw inscriptions and transfers) and brc20prog (BRC2.0 deploys, calls
-- and transactions). Every event type has exactly one category.
CREATE OR REPLACE FUNCTION public.brc20_event_category(event_type int4, e jsonb) RETURNS text
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
	SELECT CASE
		WHEN event_type IN (0, 12) THEN 'deploy'
		WHEN event_type = 1 THEN 'mint'
		WHEN event_type = 2 THEN 'transfer'
		WHEN event_type = 3 THEN
			CASE WHEN (e ->> 'spent_pkScript') = '6a09425243323050524f47' THEN 'wrap' ELSE 'transfer' END
		WHEN event_type IN (8, 9) THEN 'unwrap'
		WHEN event_type IN (4, 5, 6, 7, 10, 11) THEN 'brc20prog'
	END
$$;

-- One row per party pkScript of each event of brc20_events or
-- brc20_light_events (a database fills one of the two), written with the
-- events: a wallet's events newest first are a backward range scan.
CREATE TABLE public.brc20_event_parties (
	pkscript bytea NOT NULL,
	event_id int8 NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS brc20_event_parties_pkscript_sha256_event_id_idx ON public.brc20_event_parties USING btree (sha256(pkscript), event_id);

CREATE TABLE IF NOT EXISTS public.evm_addresses (
	id serial PRIMARY KEY,
	evm_address text NOT NULL UNIQUE,
	btc_address text NOT NULL UNIQUE
);

CREATE TABLE public.brc20_tickers (
	id bigserial NOT NULL,
	original_tick text NOT NULL,
	tick text NOT NULL,
	max_supply numeric(40) NOT NULL,
	decimals int4 NOT NULL,
	limit_per_mint numeric(40) NOT NULL,
	remaining_supply numeric(40) NOT NULL,
	burned_supply numeric(40) NOT NULL DEFAULT 0,
	is_self_mint boolean NOT NULL,
	deploy_inscription_id text NOT NULL,
	block_height int4 NOT NULL,
	CONSTRAINT brc20_tickers_pk PRIMARY KEY (id)
);
CREATE UNIQUE INDEX brc20_tickers_tick_idx ON public.brc20_tickers USING btree (tick);

CREATE TABLE public.brc20_cumulative_event_hashes (
	id bigserial NOT NULL,
	block_height int4 NOT NULL,
	block_event_hash text NOT NULL,
	cumulative_event_hash text NOT NULL,
	block_trace_hash text NOT NULL,
	cumulative_trace_hash text NOT NULL,
	CONSTRAINT brc20_cumulative_event_hashes_pk PRIMARY KEY (id)
);
CREATE UNIQUE INDEX brc20_cumulative_event_hashes_block_height_idx ON public.brc20_cumulative_event_hashes USING btree (block_height);

CREATE TABLE public.brc20_event_types (
	id bigserial NOT NULL,
	event_type_name text NOT NULL,
	event_type_id int4 NOT NULL,
	CONSTRAINT brc20_event_types_pk PRIMARY KEY (id)
);
INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('deploy-inscribe', 0);
INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('mint-inscribe', 1);
INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('transfer-inscribe', 2);
INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('transfer-transfer', 3);

INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('brc20prog-deploy-inscribe', 4);
INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('brc20prog-deploy-transfer', 5);

INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('brc20prog-call-inscribe', 6);
INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('brc20prog-call-transfer', 7);

INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('brc20prog-withdraw-inscribe', 8);
INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('brc20prog-withdraw-transfer', 9);

INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('brc20prog-transact-inscribe', 10);
INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('brc20prog-transact-transfer', 11);

INSERT INTO public.brc20_event_types (event_type_name, event_type_id) VALUES ('predeploy-inscribe', 12);

CREATE TABLE public.brc20_indexer_version (
	id bigserial NOT NULL,
	indexer_version text NOT NULL,
	db_version int4 NOT NULL,
	event_hash_version int4 NOT NULL,
	CONSTRAINT brc20_indexer_version_pk PRIMARY KEY (id)
);
INSERT INTO public.brc20_indexer_version (indexer_version, db_version, event_hash_version) VALUES ('opi-brc20-rs-node v2.0.0', 8, 3);

CREATE TABLE public.brc20_current_balances (
	id bigserial NOT NULL,
	pkscript text NOT NULL,
	wallet text NULL,
	tick text NOT NULL,
	overall_balance numeric(40) NOT NULL,
	available_balance numeric(40) NOT NULL,
	block_height int4 NOT NULL,
	CONSTRAINT brc20_current_balances_pk PRIMARY KEY (id)
);

CREATE UNIQUE INDEX IF NOT EXISTS brc20_current_balances_pkscript_sha256_tick_idx ON public.brc20_current_balances USING btree (sha256((pkscript)::bytea), tick);
CREATE INDEX brc20_current_balances_block_height_idx ON public.brc20_current_balances USING btree (block_height);
CREATE INDEX brc20_current_balances_tick_idx ON public.brc20_current_balances USING btree (tick);
CREATE INDEX brc20_current_balances_wallet_idx ON public.brc20_current_balances USING btree (wallet);

CREATE TABLE public.brc20_unused_txes (
	id bigserial NOT NULL,
	inscription_id text NOT NULL,
	tick text NOT NULL,
	amount numeric(40) NOT NULL,
	current_holder_pkscript text NOT NULL,
	current_holder_wallet text NULL,
	event_id int8 NOT NULL,
	block_height int4 NOT NULL,
	CONSTRAINT brc20_unused_txes_pk PRIMARY KEY (id)
);
CREATE UNIQUE INDEX brc20_unused_txes_inscription_id_idx ON public.brc20_unused_txes USING btree (inscription_id);
-- the unused transfer routes: by ticker, by holder pkScript, by holder address
CREATE INDEX brc20_unused_txes_tick_idx ON public.brc20_unused_txes USING btree (tick);
CREATE INDEX IF NOT EXISTS brc20_unused_txes_pkscript_sha256_idx ON public.brc20_unused_txes USING btree (sha256((current_holder_pkscript)::bytea));
CREATE INDEX brc20_unused_txes_wallet_idx ON public.brc20_unused_txes USING btree (current_holder_wallet);

CREATE TABLE public.brc20_bitcoin_rpc_result_cache (
	id bigserial NOT NULL,
	method text NOT NULL,
	request jsonb NOT NULL,
	response jsonb NOT NULL,
	block_height int4 NOT NULL,
	CONSTRAINT brc20_bitcoin_rpc_result_cache_pk PRIMARY KEY (id)
);
CREATE INDEX brc20_bitcoin_rpc_result_cache_request_idx ON public.brc20_bitcoin_rpc_result_cache USING btree (request);
CREATE INDEX brc20_bitcoin_rpc_result_cache_block_height_idx ON public.brc20_bitcoin_rpc_result_cache USING btree (block_height);

CREATE TABLE public.brc20_logs (
	id bigserial NOT NULL,
	block_height int4 NOT NULL,
	log_data jsonb NOT NULL,
	CONSTRAINT brc20_logs_pk PRIMARY KEY (id)
);

CREATE INDEX brc20_logs_block_height ON public.brc20_logs (block_height DESC);

CREATE TABLE IF NOT EXISTS public.brc20_prog_tickers (
	contract_address text NOT NULL,
	ticker text NOT NULL,
	ticker_hash text NOT NULL,
	block_height int4 NOT NULL,
	CONSTRAINT brc20_prog_tickers_pk PRIMARY KEY (contract_address)
);
CREATE INDEX IF NOT EXISTS brc20_prog_tickers_ticker_idx ON public.brc20_prog_tickers USING btree (ticker);
CREATE INDEX IF NOT EXISTS brc20_prog_tickers_block_height_idx ON public.brc20_prog_tickers USING btree (block_height);

CREATE TABLE IF NOT EXISTS public.brc20_prog_current_balances (
	wallet text NOT NULL,
	ticker text NOT NULL,
	amount numeric(40) NOT NULL,
	block_height int4 NOT NULL,
	CONSTRAINT brc20_prog_current_balances_pk PRIMARY KEY (wallet, ticker)
);
CREATE INDEX IF NOT EXISTS brc20_prog_current_balances_ticker_idx ON public.brc20_prog_current_balances USING btree (ticker);
CREATE INDEX IF NOT EXISTS brc20_prog_current_balances_block_height_idx ON public.brc20_prog_current_balances USING btree (block_height);

CREATE TABLE IF NOT EXISTS public.brc20_prog_historical_balances (
	wallet text NOT NULL,
	ticker text NOT NULL,
	amount numeric(40) NOT NULL,
	block_height int4 NOT NULL,
	CONSTRAINT brc20_prog_historical_balances_pk PRIMARY KEY (wallet, ticker, block_height)
);
CREATE INDEX IF NOT EXISTS brc20_prog_historical_balances_block_height_idx ON public.brc20_prog_historical_balances USING btree (block_height);
CREATE INDEX IF NOT EXISTS brc20_prog_historical_balances_ticker_wallet_block_height_idx ON public.brc20_prog_historical_balances USING btree (ticker, wallet, block_height DESC) INCLUDE (amount);

CREATE TABLE IF NOT EXISTS public.brc20_prog_transfers (
	id bigserial NOT NULL,
	block_height int4 NOT NULL,
	tx_hash text NOT NULL,
	log_index int4 NOT NULL,
	ticker text NOT NULL,
	contract_address text NOT NULL,
	from_address text NOT NULL,
	to_address text NOT NULL,
	amount numeric(40) NOT NULL,
	CONSTRAINT brc20_prog_transfers_pk PRIMARY KEY (id),
	CONSTRAINT brc20_prog_transfers_log_unique UNIQUE (block_height, tx_hash, log_index)
);
CREATE INDEX IF NOT EXISTS brc20_prog_transfers_from_idx ON public.brc20_prog_transfers USING btree (from_address, block_height DESC, tx_hash DESC, log_index DESC);
CREATE INDEX IF NOT EXISTS brc20_prog_transfers_to_idx ON public.brc20_prog_transfers USING btree (to_address, block_height DESC, tx_hash DESC, log_index DESC);
CREATE INDEX IF NOT EXISTS brc20_prog_transfers_ticker_idx ON public.brc20_prog_transfers USING btree (ticker, block_height DESC, tx_hash DESC, log_index DESC);

CREATE TABLE IF NOT EXISTS public.brc20_ticker_holders (
	tick text NOT NULL,
	holders int8 NOT NULL DEFAULT 0,
	prog_holders int8 NOT NULL DEFAULT 0,
	CONSTRAINT brc20_ticker_holders_pk PRIMARY KEY (tick)
);
CREATE INDEX IF NOT EXISTS brc20_current_balances_tick_holder_idx ON public.brc20_current_balances USING btree (tick, overall_balance DESC) WHERE overall_balance > 0 AND pkscript <> '6a09425243323050524f47';
CREATE INDEX IF NOT EXISTS brc20_prog_current_balances_ticker_positive_idx ON public.brc20_prog_current_balances USING btree (ticker, amount DESC) WHERE amount > 0;
CREATE INDEX IF NOT EXISTS brc20_tickers_tick_pattern_idx ON public.brc20_tickers USING btree (tick text_pattern_ops);

CREATE INDEX IF NOT EXISTS brc20_events_ticker_id_idx ON public.brc20_events USING btree ((("event" ->> 'tick'::text)), id);
CREATE INDEX IF NOT EXISTS brc20_events_deploy_ticker_id_idx ON public.brc20_events USING btree ((("event" ->> 'tick'::text)), id) WHERE (public.brc20_event_category(event_type, "event") = 'deploy'::text);
CREATE INDEX IF NOT EXISTS brc20_events_wrap_ticker_id_idx ON public.brc20_events USING btree ((("event" ->> 'tick'::text)), id) WHERE (public.brc20_event_category(event_type, "event") = 'wrap'::text);
CREATE INDEX IF NOT EXISTS brc20_events_unwrap_ticker_id_idx ON public.brc20_events USING btree ((("event" ->> 'tick'::text)), id) WHERE (public.brc20_event_category(event_type, "event") = 'unwrap'::text);
CREATE INDEX IF NOT EXISTS brc20_events_deploy_id_idx ON public.brc20_events USING btree (id) WHERE (public.brc20_event_category(event_type, "event") = 'deploy'::text);
CREATE INDEX IF NOT EXISTS brc20_events_wrap_id_idx ON public.brc20_events USING btree (id) WHERE (public.brc20_event_category(event_type, "event") = 'wrap'::text);
CREATE INDEX IF NOT EXISTS brc20_events_unwrap_id_idx ON public.brc20_events USING btree (id) WHERE (public.brc20_event_category(event_type, "event") = 'unwrap'::text);
CREATE INDEX IF NOT EXISTS brc20_events_brc20prog_id_idx ON public.brc20_events USING btree (id) WHERE (public.brc20_event_category(event_type, "event") = 'brc20prog'::text);
CREATE INDEX IF NOT EXISTS brc20_light_events_ticker_id_idx ON public.brc20_light_events USING btree ((("event" ->> 'tick'::text)), id);
CREATE INDEX IF NOT EXISTS brc20_light_events_deploy_ticker_id_idx ON public.brc20_light_events USING btree ((("event" ->> 'tick'::text)), id) WHERE (public.brc20_event_category(event_type, "event") = 'deploy'::text);
CREATE INDEX IF NOT EXISTS brc20_light_events_wrap_ticker_id_idx ON public.brc20_light_events USING btree ((("event" ->> 'tick'::text)), id) WHERE (public.brc20_event_category(event_type, "event") = 'wrap'::text);
CREATE INDEX IF NOT EXISTS brc20_light_events_unwrap_ticker_id_idx ON public.brc20_light_events USING btree ((("event" ->> 'tick'::text)), id) WHERE (public.brc20_event_category(event_type, "event") = 'unwrap'::text);
CREATE INDEX IF NOT EXISTS brc20_light_events_deploy_id_idx ON public.brc20_light_events USING btree (id) WHERE (public.brc20_event_category(event_type, "event") = 'deploy'::text);
CREATE INDEX IF NOT EXISTS brc20_light_events_wrap_id_idx ON public.brc20_light_events USING btree (id) WHERE (public.brc20_event_category(event_type, "event") = 'wrap'::text);
CREATE INDEX IF NOT EXISTS brc20_light_events_unwrap_id_idx ON public.brc20_light_events USING btree (id) WHERE (public.brc20_event_category(event_type, "event") = 'unwrap'::text);
CREATE INDEX IF NOT EXISTS brc20_light_events_brc20prog_id_idx ON public.brc20_light_events USING btree (id) WHERE (public.brc20_event_category(event_type, "event") = 'brc20prog'::text);

CREATE TABLE IF NOT EXISTS public.brc20_extras_verified (
	id int4 NOT NULL DEFAULT 1,
	verified_at timestamptz NOT NULL DEFAULT now(),
	CONSTRAINT brc20_extras_verified_pk PRIMARY KEY (id),
	CONSTRAINT brc20_extras_verified_one_row CHECK (id = 1)
);
INSERT INTO public.brc20_extras_verified (id) VALUES (1) ON CONFLICT DO NOTHING;

