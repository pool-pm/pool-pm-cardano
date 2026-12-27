use futures::TryStreamExt;
use imbl::{hashmap::HashMap, hashset::HashSet};
use pallas::ledger::addresses::Address;
use sqlx::{
    postgres::{PgConnectOptions, PgPoolOptions},
    ConnectOptions,
};
use tokio::time::Duration;
use url::Url;

use crate::model::{parse_handle_name, DRep, Delegation, Pool, CIP67_LABEL_222};

/// Raw on-chain bytes of a bech32 payment address — db-sync's `address.raw`
/// (same serialization pallas produces). `None` for Byron / non-bech32 input
/// (those never appear in feeds). With `use_address_table`, `tx_out` no longer
/// carries the address; we resolve it to an `address.id` via the `idx_address_raw`
/// hash index and filter `tx_out.address_id` instead.
fn address_raw(address: &str) -> Option<Vec<u8>> {
    Address::from_bech32(address).ok().map(|a| a.to_vec())
}

/// A resolved UTXO: `(address, lovelace, assets, unspent)`, keyed by
/// `(tx_hash, output_index)`. Returned by `resolve_utxos_batch`.
type ResolvedUtxos =
    std::collections::HashMap<(Vec<u8>, i16), (String, u64, crate::model::PolicyAssets, bool)>;

/// Add one `(policy, name, quantity)` token to a [`crate::model::PolicyAssets`],
/// grouping under its policy (stored once, first-seen order) — the Pallas-style nested
/// shape. The linear policy scan is fine: a single UTXO holds only a handful of
/// policies. Used by the UTXO-resolution queries (one row per token).
fn push_policy_asset(
    assets: &mut crate::model::PolicyAssets,
    policy: &[u8],
    name: Vec<u8>,
    qty: u64,
) {
    match assets.iter_mut().find(|(p, _)| p == policy) {
        Some((_, tokens)) => tokens.push((name, qty)),
        None => assets.push((policy.to_vec(), vec![(name, qty)])),
    }
}

/// Statements slower than this are logged at WARN. Sized to the ~100 ms
/// per-query target with headroom: anything over 1s in steady state signals a
/// regression. The reset scans are deliberately slower and trip this during
/// init (as they did at the previous 15s threshold).
const SLOW_QUERY_THRESHOLD: Duration = Duration::from_secs(1);

/// Server-side cap on a single statement. Far above any legitimate query — the whole-chain reset
/// scans are the slowest at tens of seconds — and far below "forever". A query that hits this
/// fails, which produces an error and a slow-statement log line; without it a query that never
/// returns parks its stage in silence, because sqlx emits its slow-statement warning from the
/// query logger's `Drop` and a query that never completes is never dropped.
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(600);

/// Identifies this process's connections in `pg_stat_activity`, so ours can be told from
/// db-sync's own workers on the same server.
const APPLICATION_NAME: &str = "pool-pm";

/// Every pool this process has opened, for the stall dump. `PgPool::size` / `num_idle` are
/// atomics, so a watchdog can read them without waiting on anything.
static LIVE_POOLS: std::sync::Mutex<Vec<sqlx::PgPool>> = std::sync::Mutex::new(Vec::new());

/// Above the handful of pools this process creates (one per tokio runtime), so the cap only
/// fires if pool creation ever runs away.
const MAX_TRACKED_POOLS: usize = 32;

/// `(connections, idle)` for each pool. All connections with none idle is the signature of
/// queries that went out and never came back. `try_lock`, never `lock`: a diagnostic must not
/// be able to block on the thing it is diagnosing.
pub fn pool_stats() -> Vec<(u32, usize)> {
    match LIVE_POOLS.try_lock() {
        Ok(pools) => pools.iter().map(|p| (p.size(), p.num_idle())).collect(),
        Err(_) => Vec::new(),
    }
}

/// `*_recent_blocks` fetches at most `limit * TOUCH_FACTOR` of a subject's most-recent
/// `tx_out` touches per side (produced/consumed) before grouping to blocks. It must be
/// large enough to span `limit` distinct blocks so the caller's `has_more = (returned ==
/// limit)` pagination stays correct; 256 covers up to ~256 touches/block while keeping
/// each side an index-only top-K (a few ms). A subject sustaining more than that over
/// `limit` blocks would just paginate in smaller chunks — no correctness loss.
const TOUCH_FACTOR: i64 = 256;

/// Cheap to clone — `sqlx::Pool` is internally `Arc`-shared, so a `DbSync`
/// clone reuses the same underlying connection pool. Cloning hands a db
/// handle to a caller that wants to run queries without holding a lock on the
/// owner of the original `DbSync`.
#[derive(Clone)]
pub struct DbSync {
    db: sqlx::Pool<sqlx::Postgres>,
}

/// One delegation or deregistration event in an address's history, with the
/// previous target resolved via `LAG`. `to`/`from` are pool hashes (28 bytes) for
/// pool history, or DRep bytes (tag+hash, or 0x02/0x03 sentinels) for DRep history.
/// `to: None` = a deregistration; `from: None` = no prior delegation (first ever, or
/// the previous event was a deregistration).
pub struct DelegationEvent {
    pub tx_hash: String,
    pub to: Option<Vec<u8>>,
    pub from: Option<Vec<u8>>,
}

/// Build DRep bytes (tag+hash, or 0x02/0x03 for the predefined DReps) from a
/// `drep_hash` row's `raw`/`has_script`/`view`. `None` if `view` is absent (a
/// deregistration row). Mirrors the encoding in `drep_delegations`.
fn drep_bytes(raw: Option<&[u8]>, has_script: Option<bool>, view: Option<&str>) -> Option<Vec<u8>> {
    let view = view?;
    if view.starts_with("drep_always_abstain") {
        Some(vec![0x02])
    } else if view.starts_with("drep_always_no_confidence") {
        Some(vec![0x03])
    } else {
        let raw = raw?;
        let tag = if has_script.unwrap_or(false) {
            0x01u8
        } else {
            0x00
        };
        Some([&[tag][..], raw].concat())
    }
}

/// Split a feed's DRep `tag+hash` bytes into `(raw 28-byte hash, has_script)` for a
/// `drep_hash` lookup. `None` for the predefined DReps (0x02 abstain / 0x03 no
/// confidence — they never vote and their feeds are never empty) or malformed input.
/// Inverse of [`drep_bytes`].
fn drep_raw_script(drep_bytes: &[u8]) -> Option<(&[u8], bool)> {
    match drep_bytes.first() {
        Some(0x00) | Some(0x01) if drep_bytes.len() == 29 => {
            Some((&drep_bytes[1..], drep_bytes[0] == 0x01))
        }
        _ => None,
    }
}

/// A block ref from a pool/DRep source query (minted block or governance-vote block).
/// `id` is the source row's keyset cursor: `block.id` for minted blocks, `voting_procedure.id`
/// for votes — passed back as `before_id` to page older.
pub struct FillBlock {
    pub id: i64,
    pub slot: u64,
    pub block_hash: String,
    pub block_no: u64,
}

/// One delegation event for a pool/DRep feed: the block/tx it happened in and the
/// delegator's stake credential (28 bytes). `id` is the keyset cursor (`delegation.id`
/// / `delegation_vote.id`). The `from`/`to` labels and live_stake are resolved by the
/// caller from the current snapshot.
#[derive(Clone)]
pub struct DelegationFill {
    pub id: i64,
    pub slot: u64,
    pub block_hash: String,
    pub block_no: u64,
    pub tx_hash: String,
    pub cred: Vec<u8>,
}

impl DbSync {
    /// Build this runtime's pool **without connecting**. `connect_lazy_with` returns
    /// immediately and opens connections on first use — i.e. on whatever runtime runs the
    /// first query — which is what lets the *synchronous* `State::db_handle()` (called inside
    /// await-free guard scopes) create a pool for its own runtime. Pools must not be shared
    /// across runtimes: sqlx binds a connection to the one that created it.
    pub fn new(url: &Url) -> Result<Self, sqlx::Error> {
        let options = PgConnectOptions::from_url(url)?
            .log_slow_statements(log::LevelFilter::Warn, SLOW_QUERY_THRESHOLD)
            .application_name(APPLICATION_NAME);

        let db = PgPoolOptions::new()
            .max_connections(8)
            // Per-address point queries (current-holdings lookups via the partial
            // unconsumed index) are planned at ~125k cost — just over Postgres's
            // default `jit_above_cost` of 100k — so JIT fires and adds ~80 ms of
            // compile time to a query that runs in ~5 ms. Raise the threshold
            // above those point queries while staying far below the million-cost
            // reset scans (which still benefit from JIT). Scoped to this pool, so
            // db-sync's own connections are unaffected.
            .after_connect(|conn, _meta| {
                Box::pin(async move {
                    sqlx::query("SET jit_above_cost = 200000")
                        .execute(&mut *conn)
                        .await?;
                    sqlx::query(&format!(
                        "SET statement_timeout = {}",
                        STATEMENT_TIMEOUT.as_millis()
                    ))
                    .execute(conn)
                    .await?;
                    Ok(())
                })
            })
            .connect_lazy_with(options);

        if let Ok(mut pools) = LIVE_POOLS.lock() {
            if pools.len() < MAX_TRACKED_POOLS {
                pools.push(db.clone());
            }
        }

        Ok(Self { db })
    }

    pub async fn slot_info(&self, slot: u64) -> Result<(i64, String), sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT tx.id, block.hash FROM tx
            JOIN block ON block.id=tx.block_id
            WHERE block.slot_no <= $1
            ORDER BY tx.id DESC
            LIMIT 1"#,
            slot as i64
        )
        .fetch_one(&self.db)
        .await?;

        Ok((row.id, hex::encode(row.hash)))
    }

    /// Recent blocks containing a transaction that touches the given stake address
    /// (`hash_raw` is the full 29-byte reward address = db-sync
    /// `stake_address.hash_raw`): either an output paid to it, or one of its
    /// outputs being consumed. Newest-first with `slot_no < before_slot` (pass
    /// `i64::MAX` for the first page), capped at `limit`. Returns
    /// (slot_no, block_hash_hex, block_no, epoch). Used to drive feed replay and its
    /// infinite-scroll pagination; an unknown address yields an empty result.
    pub async fn stake_recent_blocks(
        &self,
        hash_raw: &[u8],
        before_slot: i64,
        limit: i64,
    ) -> Result<Vec<(u64, String, u64, u64)>, sqlx::Error> {
        let Some(stake_id) =
            sqlx::query_scalar!("SELECT id FROM stake_address WHERE hash_raw = $1", hash_raw)
                .fetch_optional(&self.db)
                .await?
        else {
            return Ok(Vec::new());
        };
        let rows = sqlx::query!(
            // `bnd` = tx_id boundary for "blocks strictly older than before_slot" (the first
            // tx of the first block at/after it; i64::MAX on the first page). Each UNION arm
            // is an early-LIMIT top-K backward scan by tx_id — receives/sends on the tx_out
            // composites, withdrawals via db-sync's idx_withdrawal_tx_id / idx_withdrawal_addr_id
            // — so only ~3K touches are grouped to blocks, not the subject's whole history.
            // No amount filter on withdrawals: zero-amount script-validation withdrawals are
            // legitimate and shown (and filtering them would defeat the top-K on a dense
            // all-zero reward account).
            r#"WITH bnd AS MATERIALIZED (
                SELECT COALESCE(MIN(t.id), 9223372036854775807) AS max_tx_id
                FROM tx t
                WHERE t.block_id =
                    (SELECT id FROM block WHERE slot_no >= $2 ORDER BY slot_no ASC LIMIT 1)
            )
            SELECT b.slot_no AS "slot_no!", b.hash, b.block_no AS "block_no!",
                   b.epoch_no AS "epoch_no!"
            FROM (
                (SELECT tx_id FROM tx_out
                   WHERE stake_address_id = $1 AND tx_id < (SELECT max_tx_id FROM bnd)
                   ORDER BY tx_id DESC LIMIT $3)
                UNION
                (SELECT consumed_by_tx_id AS tx_id FROM tx_out
                   WHERE stake_address_id = $1 AND consumed_by_tx_id IS NOT NULL
                     AND consumed_by_tx_id < (SELECT max_tx_id FROM bnd)
                   ORDER BY consumed_by_tx_id DESC LIMIT $3)
                UNION
                (SELECT tx_id FROM withdrawal
                   WHERE addr_id = $1 AND tx_id < (SELECT max_tx_id FROM bnd)
                   ORDER BY tx_id DESC LIMIT $3)
            ) t
            JOIN tx ON tx.id = t.tx_id
            JOIN block b ON b.id = tx.block_id
            GROUP BY b.id, b.slot_no, b.hash, b.block_no, b.epoch_no
            ORDER BY b.slot_no DESC
            LIMIT $4"#,
            stake_id,
            before_slot,
            limit.saturating_mul(TOUCH_FACTOR),
            limit
        )
        .fetch_all(&self.db)
        .await?;
        let mut blocks: Vec<(u64, String, u64, u64)> = rows
            .into_iter()
            .map(|r| {
                (
                    r.slot_no as u64,
                    hex::encode(r.hash),
                    r.block_no as u64,
                    r.epoch_no as u64,
                )
            })
            .collect();
        blocks.extend(
            self.direct_deposit_blocks(stake_id, before_slot, limit)
                .await?,
        );
        blocks.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        blocks.dedup_by_key(|b| b.0);
        blocks.truncate(limit as usize);
        Ok(blocks)
    }

    /// Whether this db-sync has the `direct_deposit` table. Only versions that support the
    /// Dijkstra era create it, so queries on it can't be checked against every network's schema
    /// at compile time: they're built at runtime and skipped when it's missing.
    async fn has_direct_deposits(&self) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT to_regclass('direct_deposit') IS NOT NULL")
            .fetch_one(&self.db)
            .await
    }

    /// The direct-deposit part of [`Self::stake_recent_blocks`]: recent blocks paying into the
    /// reward account `stake_id`.
    async fn direct_deposit_blocks(
        &self,
        stake_id: i64,
        before_slot: i64,
        limit: i64,
    ) -> Result<Vec<(u64, String, u64, u64)>, sqlx::Error> {
        if !self.has_direct_deposits().await? {
            return Ok(Vec::new());
        }
        let rows: Vec<(i64, Vec<u8>, i64, i64)> = sqlx::query_as(
            r#"SELECT DISTINCT b.slot_no::bigint, b.hash::bytea, b.block_no::bigint,
                      b.epoch_no::bigint
            FROM direct_deposit d
            JOIN tx ON tx.id = d.tx_id
            JOIN block b ON b.id = tx.block_id
            WHERE d.addr_id = $1 AND b.slot_no < $2
            ORDER BY 1 DESC
            LIMIT $3"#,
        )
        .bind(stake_id)
        .bind(before_slot)
        .bind(limit)
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(slot, hash, number, epoch)| {
                (slot as u64, hex::encode(hash), number as u64, epoch as u64)
            })
            .collect())
    }

    /// `(slot, hash)` of the block before the one with this hash.
    pub async fn previous_point(&self, hash: &[u8]) -> Result<Option<(u64, Vec<u8>)>, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT p.slot_no AS "slot_no!", p.hash
            FROM block b
            JOIN block p ON p.id = b.previous_id
            WHERE b.hash = $1 AND p.slot_no IS NOT NULL"#,
            hash
        )
        .fetch_optional(&self.db)
        .await?;
        Ok(row.map(|r| (r.slot_no as u64, r.hash)))
    }

    /// Recent blocks containing a transaction that touches the given payment
    /// address (an output paid to it, or one of its outputs consumed). Newest-first
    /// with `slot_no < before_slot` (pass `i64::MAX` for the first page), capped at
    /// `limit`. Returns (slot_no, block_hash_hex, block_no, epoch). Mirrors
    /// `stake_recent_blocks` but matches the exact address.
    pub async fn address_recent_blocks(
        &self,
        address: &str,
        before_slot: i64,
        limit: i64,
    ) -> Result<Vec<(u64, String, u64, u64)>, sqlx::Error> {
        let Some(raw) = address_raw(address) else {
            return Ok(Vec::new());
        };
        let Some(addr_id) = sqlx::query_scalar!("SELECT id FROM address WHERE raw = $1", raw)
            .fetch_optional(&self.db)
            .await?
        else {
            return Ok(Vec::new());
        };
        // Same shape as `stake_recent_blocks`; see its comment for the bnd/early-LIMIT logic.
        let rows = sqlx::query!(
            r#"WITH bnd AS MATERIALIZED (
                SELECT COALESCE(MIN(t.id), 9223372036854775807) AS max_tx_id
                FROM tx t
                WHERE t.block_id =
                    (SELECT id FROM block WHERE slot_no >= $2 ORDER BY slot_no ASC LIMIT 1)
            )
            SELECT b.slot_no AS "slot_no!", b.hash, b.block_no AS "block_no!",
                   b.epoch_no AS "epoch_no!"
            FROM (
                (SELECT tx_id FROM tx_out
                   WHERE address_id = $1 AND tx_id < (SELECT max_tx_id FROM bnd)
                   ORDER BY tx_id DESC LIMIT $3)
                UNION
                (SELECT consumed_by_tx_id AS tx_id FROM tx_out
                   WHERE address_id = $1 AND consumed_by_tx_id IS NOT NULL
                     AND consumed_by_tx_id < (SELECT max_tx_id FROM bnd)
                   ORDER BY consumed_by_tx_id DESC LIMIT $3)
            ) t
            JOIN tx ON tx.id = t.tx_id
            JOIN block b ON b.id = tx.block_id
            GROUP BY b.id, b.slot_no, b.hash, b.block_no, b.epoch_no
            ORDER BY b.slot_no DESC
            LIMIT $4"#,
            addr_id,
            before_slot,
            limit.saturating_mul(TOUCH_FACTOR),
            limit
        )
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.slot_no as u64,
                    hex::encode(r.hash),
                    r.block_no as u64,
                    r.epoch_no as u64,
                )
            })
            .collect())
    }

    // ---- Empty-feed fill + pool/DRep infinite scroll -------------------------
    // Source queries for a pool/DRep feed's blocks, votes and gained delegations.
    // Each is a keyset backward top-K on a `(subject_id, id)` composite (see the
    // ansible `idx_*_id` indexes): `WHERE subject = X AND src.id < before ORDER BY
    // src.id DESC LIMIT n`. `before = i64::MAX` is the first page (used by the
    // empty-feed fill on connect); older pages pass the previous page's per-source
    // min id — so every page is index-only and sub-ms regardless of scroll depth.
    // They omit the stake-change / lost-delegation overlay the live index carries:
    // a row shows *that* an event happened, cheaply. `id` is returned as the cursor.

    /// The pool's minted blocks with `block.id < before_id`, newest-first (via
    /// idx_block_slot_leader_id_id). Empty if the pool never minted.
    pub async fn pool_recent_blocks(
        &self,
        pool_hash: &[u8],
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<FillBlock>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT b.id AS "id!", b.slot_no AS "slot_no!", b.hash,
                      b.block_no AS "block_no!"
               FROM block b
               WHERE b.slot_leader_id = (
                   SELECT sl.id FROM slot_leader sl
                   JOIN pool_hash ph ON ph.id = sl.pool_hash_id
                   WHERE ph.hash_raw = $1
               )
               AND b.id < $2
               ORDER BY b.id DESC
               LIMIT $3"#,
            pool_hash,
            before_id,
            limit
        )
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| FillBlock {
                id: r.id,
                slot: r.slot_no as u64,
                block_hash: hex::encode(r.hash),
                block_no: r.block_no as u64,
            })
            .collect())
    }

    /// The pool's gained delegations with `delegation.id < before_id`, newest-first
    /// (via idx_delegation_pool_hash_id_id). Lost delegations aren't indexed.
    pub async fn pool_recent_delegations(
        &self,
        pool_hash: &[u8],
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<DelegationFill>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT d.id AS "id!", b.slot_no AS "slot_no!", b.hash,
                      b.block_no AS "block_no!", t.hash AS tx_hash, sa.hash_raw AS stake_address
               FROM delegation d
               JOIN tx t ON t.id = d.tx_id
               JOIN block b ON b.id = t.block_id
               JOIN stake_address sa ON sa.id = d.addr_id
               WHERE d.pool_hash_id = (SELECT id FROM pool_hash WHERE hash_raw = $1)
               AND d.id < $2
               ORDER BY d.id DESC
               LIMIT $3"#,
            pool_hash,
            before_id,
            limit
        )
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| DelegationFill {
                id: r.id,
                slot: r.slot_no as u64,
                block_hash: hex::encode(r.hash),
                block_no: r.block_no as u64,
                tx_hash: hex::encode(r.tx_hash),
                // hash_raw is 29 bytes (header + 28-byte credential); strip header.
                cred: r.stake_address[1..].to_vec(),
            })
            .collect())
    }

    /// Blocks holding the pool's (SPO) governance votes with `voting_procedure.id <
    /// before_id`, newest-first (via idx_voting_procedure_pool_voter_id). Vote details
    /// are decoded from the fetched block; this only supplies the refs.
    pub async fn pool_recent_votes(
        &self,
        pool_hash: &[u8],
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<FillBlock>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT vp.id AS "id!", b.slot_no AS "slot_no!", b.hash,
                      b.block_no AS "block_no!"
               FROM voting_procedure vp
               JOIN tx t ON t.id = vp.tx_id
               JOIN block b ON b.id = t.block_id
               WHERE vp.pool_voter = (SELECT id FROM pool_hash WHERE hash_raw = $1)
               AND vp.id < $2
               ORDER BY vp.id DESC
               LIMIT $3"#,
            pool_hash,
            before_id,
            limit
        )
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| FillBlock {
                id: r.id,
                slot: r.slot_no as u64,
                block_hash: hex::encode(r.hash),
                block_no: r.block_no as u64,
            })
            .collect())
    }

    /// The DRep's gained vote-delegations with `delegation_vote.id < before_id`,
    /// newest-first (via idx_delegation_vote_drep_hash_id_id). `drep_bytes` is the
    /// feed's tag+hash form; predefined DReps (0x02/0x03) / malformed input → empty.
    pub async fn drep_recent_delegations(
        &self,
        drep_bytes: &[u8],
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<DelegationFill>, sqlx::Error> {
        let Some((raw, has_script)) = drep_raw_script(drep_bytes) else {
            return Ok(Vec::new());
        };
        let rows = sqlx::query!(
            r#"SELECT dv.id AS "id!", b.slot_no AS "slot_no!", b.hash,
                      b.block_no AS "block_no!", t.hash AS tx_hash, sa.hash_raw AS stake_address
               FROM delegation_vote dv
               JOIN tx t ON t.id = dv.tx_id
               JOIN block b ON b.id = t.block_id
               JOIN stake_address sa ON sa.id = dv.addr_id
               WHERE dv.drep_hash_id =
                   (SELECT id FROM drep_hash WHERE raw = $1 AND has_script = $2)
               AND dv.id < $3
               ORDER BY dv.id DESC
               LIMIT $4"#,
            raw,
            has_script,
            before_id,
            limit
        )
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| DelegationFill {
                id: r.id,
                slot: r.slot_no as u64,
                block_hash: hex::encode(r.hash),
                block_no: r.block_no as u64,
                tx_hash: hex::encode(r.tx_hash),
                cred: r.stake_address[1..].to_vec(),
            })
            .collect())
    }

    /// Blocks holding the DRep's governance votes with `voting_procedure.id <
    /// before_id`, newest-first (via idx_voting_procedure_drep_voter_id).
    pub async fn drep_recent_votes(
        &self,
        drep_bytes: &[u8],
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<FillBlock>, sqlx::Error> {
        let Some((raw, has_script)) = drep_raw_script(drep_bytes) else {
            return Ok(Vec::new());
        };
        let rows = sqlx::query!(
            r#"SELECT vp.id AS "id!", b.slot_no AS "slot_no!", b.hash,
                      b.block_no AS "block_no!"
               FROM voting_procedure vp
               JOIN tx t ON t.id = vp.tx_id
               JOIN block b ON b.id = t.block_id
               WHERE vp.drep_voter =
                   (SELECT id FROM drep_hash WHERE raw = $1 AND has_script = $2)
               AND vp.id < $3
               ORDER BY vp.id DESC
               LIMIT $4"#,
            raw,
            has_script,
            before_id,
            limit
        )
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| FillBlock {
                id: r.id,
                slot: r.slot_no as u64,
                block_hash: hex::encode(r.hash),
                block_no: r.block_no as u64,
            })
            .collect())
    }

    pub async fn resolve_utxo(
        &self,
        tx_hash: &[u8],
        index: i16,
    ) -> Result<Option<(String, sqlx::types::Decimal, crate::model::PolicyAssets)>, sqlx::Error>
    {
        let row = sqlx::query!(
            r#"SELECT tx_out.id, a.address, tx_out.value
            FROM tx_out
            JOIN tx ON tx.id = tx_out.tx_id
            JOIN address a ON a.id = tx_out.address_id
            WHERE tx.hash = $1 AND tx_out.index = $2"#,
            tx_hash,
            index
        )
        .fetch_optional(&self.db)
        .await?;

        let Some(row) = row else { return Ok(None) };

        let ma_rows = sqlx::query!(
            r#"SELECT ident, quantity AS "quantity!" FROM ma_tx_out WHERE tx_out_id = $1"#,
            row.id,
        )
        .fetch_all(&self.db)
        .await?;

        let mut assets: crate::model::PolicyAssets = Vec::new();
        if !ma_rows.is_empty() {
            let idents: Vec<i64> = ma_rows.iter().map(|r| r.ident).collect();
            let ma_info = sqlx::query!(
                r#"SELECT id, policy AS "policy!", name AS "name!"
                FROM multi_asset WHERE id = ANY($1)"#,
                &idents
            )
            .fetch_all(&self.db)
            .await?;
            let lookup: std::collections::HashMap<i64, _> = ma_info
                .into_iter()
                .map(|r| (r.id, (r.policy, r.name)))
                .collect();
            for r in &ma_rows {
                if let Some((policy, name)) = lookup.get(&r.ident) {
                    let qty: u64 = r.quantity.try_into().unwrap_or(0);
                    push_policy_asset(&mut assets, policy, name.clone(), qty);
                }
            }
        }

        Ok(Some((row.address, row.value, assets)))
    }

    /// Chain facts for the standalone asset page, by CIP-14 `fingerprint`: the policy id
    /// (hex), the minted supply (`Σ ma_tx_mint.quantity` as a string — can exceed i64),
    /// and the first/last mint timestamps (unix seconds; a token minted across several
    /// txs spans a range). `None` if the fingerprint isn't a known asset.
    ///
    /// `multi_asset` maps the public identity → db-sync's internal `ident`; the supply
    /// and mint times then come from `ma_tx_mint` keyed on that `ident`. Wants
    /// `idx_multi_asset_fingerprint` (else a ~270 ms parallel seq scan of ~11M rows) and
    /// `idx_ma_tx_mint_ident` (else a ~1.5 s seq scan of ~19M rows) — neither exists in a
    /// default db-sync.
    pub async fn asset_chain_info(
        &self,
        fingerprint: &str,
    ) -> Result<Option<(String, Vec<u8>, Option<String>, Option<i64>, Option<i64>)>, sqlx::Error>
    {
        let row = sqlx::query!(
            r#"SELECT ma.policy AS "policy!", ma.name AS "name!", agg.supply, agg.first_mint, agg.last_mint
               FROM multi_asset ma
               LEFT JOIN LATERAL (
                   SELECT SUM(m.quantity)::text AS supply,
                          EXTRACT(EPOCH FROM MIN(b.time))::bigint AS first_mint,
                          EXTRACT(EPOCH FROM MAX(b.time))::bigint AS last_mint
                   FROM ma_tx_mint m
                   JOIN tx t ON t.id = m.tx_id
                   JOIN block b ON b.id = t.block_id
                   WHERE m.ident = ma.id
               ) agg ON true
               WHERE ma.fingerprint = $1"#,
            fingerprint
        )
        .fetch_optional(&self.db)
        .await?;
        Ok(row.map(|r| {
            (
                hex::encode(r.policy),
                r.name,
                r.supply,
                r.first_mint,
                r.last_mint,
            )
        }))
    }

    /// The NFT's owner — the address of its single unspent `tx_out` — as `(payment address
    /// bech32, stake `hash_raw` if the address has a stake part)`. Callers gate on quantity == 1:
    /// a quantity-1 asset lives in exactly one UTXO, so this walks only its transfer history via
    /// `idx_ma_tx_out_ident` (sub-ms) and no ordering is needed. A deliberate `ORDER BY tx_id`
    /// here would push the planner into a parallel `tx_out` scan (~40ms). `None` if not held.
    pub async fn asset_last_owner(
        &self,
        fingerprint: &str,
    ) -> Result<Option<(String, Option<Vec<u8>>)>, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT a.address AS "address!", sa.hash_raw AS "stake?"
               FROM tx_out
               JOIN ma_tx_out ON ma_tx_out.tx_out_id = tx_out.id
               JOIN address a ON a.id = tx_out.address_id
               LEFT JOIN stake_address sa ON sa.id = tx_out.stake_address_id
               WHERE ma_tx_out.ident = (SELECT id FROM multi_asset WHERE fingerprint = $1)
                 AND tx_out.consumed_by_tx_id IS NULL
               LIMIT 1"#,
            fingerprint
        )
        .fetch_optional(&self.db)
        .await?;
        Ok(row.map(|r| (r.address, r.stake)))
    }

    /// Number of distinct assets minted under a policy — one `multi_asset` row per (policy, name),
    /// so a plain count over the unique `(policy, name)` index. Used by the policy social card.
    pub async fn policy_asset_count(&self, policy: &[u8]) -> Result<i64, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT count(*) AS "count!" FROM multi_asset WHERE policy = $1"#,
            policy
        )
        .fetch_one(&self.db)
        .await?;
        Ok(row.count)
    }

    /// All assets of a policy, newest-first-minted first, keyset-paginated on
    /// `multi_asset.id` (a bigserial assigned at first sighting, so a higher id
    /// means more recently first minted). `cursor` is the last id of the previous
    /// page (None for the first page). Querying `multi_asset` alone (unique on
    /// (policy, name)) yields each asset exactly once — no `ma_tx_mint` join, so
    /// re-mints/burns cannot produce duplicate rows. Returns (id, fingerprint,
    /// name); `fingerprint` is db-sync's canonical CIP-14 value.
    ///
    /// Robust to concurrent mints: new assets always get ids above the current
    /// max and we page strictly downward (`id < cursor`), so a mint during an
    /// in-progress paging session can never shift, skip, or duplicate a page — it
    /// only appears on reload. "Most recently minted" therefore means most
    /// recently *first* minted: a burned-then-reminted asset keeps its original
    /// id ordering.
    pub async fn assets_by_policy(
        &self,
        policy: &[u8],
        cursor: Option<i64>,
        limit: i64,
        ascending: bool,
        // Optional lowercased name substring. Matched (only when non-NULL) against the
        // escape-encoded name via the same `$N IS NULL OR …` short-circuit as the cursor, so an
        // unfiltered call keeps the exact plan/bitmap-scan and cost as before.
        name_filter: Option<&str>,
    ) -> Result<Vec<(i64, String, Vec<u8>)>, sqlx::Error> {
        // MATERIALIZED CTE inhibits the planner from pushing the outer
        // `ORDER BY id DESC LIMIT N` into a backward pkey scan that filters by
        // policy — that plan walks every newer multi_asset row before finding
        // matches in an old policy (e.g. SpaceBudz: minted years ago → low ids
        // → millions of rows scanned for 60 hits). Materializing forces the
        // bitmap-scan via `unique_multi_asset (policy, name)` first, then
        // top-N sort over the small per-policy result.
        //
        // `ascending` (oldest first) pages strictly upward (`id > cursor`,
        // `ORDER BY id ASC`); the default descending pages downward
        // (`id < cursor`, `ORDER BY id DESC`). Both directions are a top-N sort
        // over the materialized per-policy set, so the cursor stays stable
        // against concurrent mints exactly as documented above.
        let rows = if ascending {
            sqlx::query!(
                r#"WITH filtered AS MATERIALIZED (
                    SELECT id, fingerprint AS "fingerprint!", name AS "name!"
                    FROM multi_asset
                    WHERE policy = $1 AND ($2::bigint IS NULL OR id > $2)
                    AND substring(name from 1 for 4) != '\x000643b0'
                    AND ($4::text IS NULL OR position($4 in lower(encode(name, 'escape'))) > 0)
                )
                SELECT id, "fingerprint!", "name!" FROM filtered
                ORDER BY id ASC
                LIMIT $3"#,
                policy,
                cursor,
                limit,
                name_filter
            )
            .fetch_all(&self.db)
            .await?
            .into_iter()
            .map(|r| (r.id, r.fingerprint, r.name))
            .collect()
        } else {
            sqlx::query!(
                r#"WITH filtered AS MATERIALIZED (
                    SELECT id, fingerprint AS "fingerprint!", name AS "name!"
                    FROM multi_asset
                    WHERE policy = $1 AND ($2::bigint IS NULL OR id < $2)
                    -- Hide CIP-68 reference NFTs (CIP-67 label 100); the (222)
                    -- user token renders the same image, so they'd otherwise show
                    -- as duplicates.
                    AND substring(name from 1 for 4) != '\x000643b0'
                    AND ($4::text IS NULL OR position($4 in lower(encode(name, 'escape'))) > 0)
                )
                SELECT id, "fingerprint!", "name!" FROM filtered
                ORDER BY id DESC
                LIMIT $3"#,
                policy,
                cursor,
                limit,
                name_filter
            )
            .fetch_all(&self.db)
            .await?
            .into_iter()
            .map(|r| (r.id, r.fingerprint, r.name))
            .collect()
        };
        Ok(rows)
    }

    /// Batch-resolve UTXOs. Returns (address, lovelace, assets, unspent).
    /// `unspent` is true when consumed_by_tx_id IS NULL — callers can cache these.
    /// Datums of the given UTXOs, by `(tx hash, index)`.
    ///
    /// Separate from `resolve_utxos_batch` because it asks a different question of a
    /// different set: only script inputs have datums worth reading, and they're wanted
    /// even when the UTXO itself came from the in-memory cache — which is the common
    /// case for a DEX order, created a few blocks before the batcher spends it. The
    /// two datum joins cover inline and hash-referenced alike; `id = ... OR hash = ...`
    /// in one join makes neither index usable.
    pub async fn resolve_datums_batch(
        &self,
        inputs: &[(Vec<u8>, i16)],
    ) -> Result<std::collections::HashMap<(Vec<u8>, i16), String>, sqlx::Error> {
        if inputs.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let hashes: Vec<Vec<u8>> = inputs.iter().map(|(h, _)| h.clone()).collect();
        let indices: Vec<i16> = inputs.iter().map(|(_, i)| *i).collect();
        let rows = sqlx::query!(
            r#"SELECT tx.hash AS "hash!", tx_out.index AS "index!: i16",
                      COALESCE(di.bytes, dh.bytes) AS "bytes?"
            FROM tx_out
            JOIN tx ON tx.id = tx_out.tx_id
            LEFT JOIN datum di ON di.id = tx_out.inline_datum_id
            LEFT JOIN datum dh ON dh.hash = tx_out.data_hash
            WHERE (tx.hash, tx_out.index) IN (SELECT * FROM UNNEST($1::bytea[], $2::smallint[]))"#,
            &hashes,
            &indices
        )
        .fetch_all(&self.db)
        .await?;

        Ok(rows
            .into_iter()
            .filter_map(|r| Some(((r.hash, r.index), hex::encode(r.bytes?))))
            .collect())
    }

    pub async fn resolve_utxos_batch(
        &self,
        inputs: &[(Vec<u8>, i16)],
    ) -> Result<ResolvedUtxos, sqlx::Error> {
        if inputs.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let hashes: Vec<Vec<u8>> = inputs.iter().map(|(h, _)| h.clone()).collect();
        let indices: Vec<i16> = inputs.iter().map(|(_, i)| *i).collect();
        let rows = sqlx::query!(
            r#"SELECT tx.hash, tx_out.index AS "index!: i16", tx_out.id,
                    a.address, tx_out.value, tx_out.consumed_by_tx_id
            FROM tx_out
            JOIN tx ON tx.id = tx_out.tx_id
            JOIN address a ON a.id = tx_out.address_id
            WHERE (tx.hash, tx_out.index) IN (SELECT * FROM UNNEST($1::bytea[], $2::smallint[]))"#,
            &hashes,
            &indices
        )
        .fetch_all(&self.db)
        .await?;

        // Build id→key lookup and initial result map from first query
        let mut id_to_key: std::collections::HashMap<i64, (Vec<u8>, i16)> =
            std::collections::HashMap::with_capacity(rows.len());
        let mut result: ResolvedUtxos = std::collections::HashMap::with_capacity(rows.len());
        let mut tx_out_ids: Vec<i64> = Vec::with_capacity(rows.len());

        for r in rows {
            let lovelace: u64 = r.value.try_into().expect("lovelace must fit u64");
            let unspent = r.consumed_by_tx_id.is_none();
            let key = (r.hash, r.index);
            id_to_key.insert(r.id, key.clone());
            tx_out_ids.push(r.id);
            result.insert(key, (r.address, lovelace, vec![], unspent));
        }

        // Fetch assets in two simple indexed lookups (no join for Postgres to misoptimize)
        if !tx_out_ids.is_empty() {
            // Step 1: ma_tx_out by tx_out_id → (tx_out_id, ident)
            let ma_rows = sqlx::query!(
                r#"SELECT tx_out_id, ident, quantity AS "quantity!" FROM ma_tx_out WHERE tx_out_id = ANY($1)"#,
                &tx_out_ids
            )
            .fetch_all(&self.db)
            .await?;

            if !ma_rows.is_empty() {
                // Step 2: multi_asset by id → (id, policy, name)
                let idents: Vec<i64> = ma_rows.iter().map(|r| r.ident).collect();
                let ma_info: std::collections::HashMap<i64, (Vec<u8>, Vec<u8>)> = sqlx::query!(
                    r#"SELECT id, policy AS "policy!", name AS "name!"
                    FROM multi_asset WHERE id = ANY($1)"#,
                    &idents
                )
                .fetch_all(&self.db)
                .await?
                .into_iter()
                .map(|r| (r.id, (r.policy, r.name)))
                .collect();

                for r in &ma_rows {
                    if let Some((policy, name)) = ma_info.get(&r.ident) {
                        if let Some(key) = id_to_key.get(&r.tx_out_id) {
                            if let Some(entry) = result.get_mut(key) {
                                let qty: u64 = r.quantity.try_into().unwrap_or(0);
                                push_policy_asset(&mut entry.2, policy, name.clone(), qty);
                            }
                        }
                    }
                }
            }
        }

        Ok(result)
    }

    pub async fn pools(
        &self,
        last_tx_id: i64,
        slot: i64,
    ) -> Result<HashMap<String, Pool>, sqlx::Error> {
        Ok(sqlx::query_as!(
            Pool,
            r#"SELECT DISTINCT ON (hash_raw)
            hash_raw, pledge, margin, fixed_cost,
            (SELECT ticker_name FROM off_chain_pool_data WHERE pool_id = pool_hash.id ORDER BY id DESC LIMIT 1) as ticker,
            -- Pending retirement: latest retire announced *after* this (latest)
            -- registration — a re-registration cancels it — else NULL (active).
            (SELECT pr.retiring_epoch::bigint FROM pool_retire pr
             WHERE pr.hash_id = pool_hash.id
               AND pr.announced_tx_id > pool_update.registered_tx_id
               AND pr.announced_tx_id <= $1
             ORDER BY pr.announced_tx_id DESC LIMIT 1) as retiring_epoch,
            -- Lifetime blocks minted as of the reset slot (one grouped pass).
            COALESCE(bc.cnt, 0)::bigint AS "blocks!"
            FROM pool_update
            JOIN pool_hash ON pool_hash.id=hash_id
            LEFT JOIN (
                SELECT sl.pool_hash_id, COUNT(*) AS cnt
                FROM block b JOIN slot_leader sl ON sl.id = b.slot_leader_id
                WHERE b.slot_no <= $2 AND sl.pool_hash_id IS NOT NULL
                GROUP BY sl.pool_hash_id
            ) bc ON bc.pool_hash_id = pool_hash.id
            WHERE registered_tx_id <= $1
            GROUP BY hash_raw, pool_update.id, pool_hash.id, bc.cnt
            ORDER BY hash_raw, pool_update.id DESC"#,
            last_tx_id,
            slot
        )
        .fetch_all(&self.db)
        .await?
        .into_iter()
        .map(|pool| (hex::encode(&pool.hash_raw), pool))
        .collect())
    }

    /// Governance actions voted on per DRep as of `last_tx_id`: `tagged drep bytes ->
    /// ("tx_hash#index" -> epoch of the latest vote)`, the seed for `DRepVotes::actions`.
    /// The key is the same `[0x00 key | 0x01 script] ++ raw` tagging used for every DRep map
    /// in state. Seeds `BlockSnapshot::drep_vote_counts` at `reset`; `apply_block` maintains it
    /// per block afterwards, so the tx-id bound is what keeps the two from double-counting.
    ///
    /// **Distinct actions, not vote rows**: a DRep may re-vote on an action it already voted
    /// on, and `voting_procedure` keeps every such row (1,424 of mainnet's ~30k DRep votes),
    /// so counting rows overstates participation.
    ///
    /// Two queries rather than one `MAX(b.epoch_no)`: the distinct set needs no block join at
    /// all (~30 ms), while joining tx+block for all ~30k votes just to reach `epoch_no` costs
    /// ~270 ms, so the epoch is resolved only for the current epoch's handful of votes. The
    /// epoch is left 0 for everything older — `DRepVotes` only ever compares it for equality
    /// with the current epoch. Bounding by `b.epoch_no` is deliberate: bounding by a tx-id
    /// range instead makes the planner walk `block_pkey` for the epoch's first tx (38 s).
    pub async fn drep_voted_actions(
        &self,
        last_tx_id: i64,
        epoch: u64,
    ) -> Result<HashMap<Vec<u8>, imbl::HashMap<String, u64>>, sqlx::Error> {
        let all = sqlx::query!(
            r#"SELECT dh.raw AS "raw!", dh.has_script AS "has_script!",
                      encode(t.hash, 'hex') AS "action_tx!", gap.index AS "action_index!"
               FROM (SELECT DISTINCT drep_voter, gov_action_proposal_id
                     FROM voting_procedure
                     WHERE tx_id <= $1 AND drep_voter IS NOT NULL) v
               JOIN drep_hash dh ON dh.id = v.drep_voter
               JOIN gov_action_proposal gap ON gap.id = v.gov_action_proposal_id
               JOIN tx t ON t.id = gap.tx_id
               WHERE dh.raw IS NOT NULL"#,
            last_tx_id
        )
        .fetch_all(&self.db)
        .await?;
        let this_epoch = sqlx::query!(
            r#"SELECT dh.raw AS "raw!", dh.has_script AS "has_script!",
                      encode(t.hash, 'hex') AS "action_tx!", gap.index AS "action_index!"
               FROM voting_procedure vp
               JOIN tx vt ON vt.id = vp.tx_id
               JOIN block b ON b.id = vt.block_id
               JOIN drep_hash dh ON dh.id = vp.drep_voter
               JOIN gov_action_proposal gap ON gap.id = vp.gov_action_proposal_id
               JOIN tx t ON t.id = gap.tx_id
               WHERE vp.tx_id <= $1 AND b.epoch_no = $2 AND dh.raw IS NOT NULL"#,
            last_tx_id,
            epoch as i32
        )
        .fetch_all(&self.db)
        .await?;

        let tagged = |raw: &[u8], has_script: bool| -> Vec<u8> {
            let tag = if has_script { 0x01u8 } else { 0x00 };
            [&[tag][..], raw].concat()
        };
        let mut voted: HashMap<Vec<u8>, imbl::HashMap<String, u64>> = HashMap::new();
        for r in all {
            voted
                .entry(tagged(&r.raw, r.has_script))
                .or_default()
                .insert(format!("{}#{}", r.action_tx, r.action_index), 0);
        }
        for r in this_epoch {
            voted
                .entry(tagged(&r.raw, r.has_script))
                .or_default()
                .insert(format!("{}#{}", r.action_tx, r.action_index), epoch);
        }
        Ok(voted)
    }

    /// Governance actions each DRep **could** have voted on as of `last_tx_id`: the `%`
    /// denominator on the DRep card (`DRepVotes::eligible`).
    ///
    /// An action counts for a DRep when the DRep was registered at some point while voting on it
    /// was open — its window `[opened, closed]` overlaps one of the DRep's registered periods.
    /// Voting closes when the action is ratified/enacted/dropped/expired, or at its `expiration`
    /// epoch if none of those has happened yet.
    ///
    /// Overlap is the rule that makes the figure exact, and the reason is symmetry: it counts
    /// every action the DRep had a chance to vote on and nothing else, so its own votes are
    /// necessarily inside the denominator (a vote can only be cast while registered *and* while
    /// the action is open) and the ratio can never exceed 100% by construction. Two stricter
    /// variants were tried and are wrong:
    /// - requiring the action to have *closed* while registered flatters DReps that go quiet
    ///   before deregistering: `drep1cm6mupj0…` deregistered in epoch 632 but cast its last vote
    ///   in 627, and the 22 actions still open at 632 — each of which it had 1–6 epochs to vote
    ///   on — would drop out, reading 82/96 (85%) instead of the true 82/118 (69%);
    /// - patching that by also counting actions it *did* vote on is asymmetric — an action open
    ///   at deregistration would count only if the DRep voted, hiding exactly the misses.
    ///
    /// Without any window test at all, a DRep registered last month would read ~2% simply
    /// because it did not exist for the first 140 actions; with it, ~13% of the 27 it could
    /// actually reach.
    ///
    /// Periods are per registration, not one `[first, last]` span, so the gap of a DRep that
    /// deregistered and later came back is excluded (88 of mainnet's 1,673 DReps). Registration
    /// rows with a `NULL` deposit are metadata updates, not registrations, and are skipped.
    ///
    /// The CTEs are `MATERIALIZED` deliberately: inlined, Postgres re-evaluates `ev` for every
    /// row of the correlated period lookup and the query takes 26 s instead of 280 ms.
    pub async fn drep_eligible_actions(
        &self,
        last_tx_id: i64,
    ) -> Result<std::collections::HashMap<Vec<u8>, u32>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"WITH act AS MATERIALIZED (
                 SELECT gap.id, b.epoch_no AS opened,
                        COALESCE(gap.ratified_epoch, gap.enacted_epoch, gap.dropped_epoch,
                                 gap.expired_epoch, gap.expiration) AS closed
                 FROM gov_action_proposal gap
                 JOIN tx t ON t.id = gap.tx_id
                 JOIN block b ON b.id = t.block_id
                 WHERE gap.tx_id <= $1
               ), ev AS MATERIALIZED (
                 -- Registration certs: deposit > 0 registers, < 0 deregisters, NULL = an
                 -- anchor/metadata update, which changes nothing here.
                 SELECT dr.drep_hash_id AS drep, b.epoch_no AS epoch,
                        dr.deposit < 0 AS is_dereg, dr.tx_id, dr.cert_index
                 FROM drep_registration dr
                 JOIN tx t ON t.id = dr.tx_id
                 JOIN block b ON b.id = t.block_id
                 WHERE dr.tx_id <= $1 AND dr.deposit IS NOT NULL
               ), per AS MATERIALIZED (
                 -- One row per registration: the epoch it started, and the epoch of the next
                 -- deregistration after it (NULL = still registered).
                 SELECT r.drep, r.epoch AS from_epoch,
                        (SELECT MIN(d.epoch) FROM ev d
                          WHERE d.drep = r.drep AND d.is_dereg
                            AND (d.tx_id, d.cert_index) > (r.tx_id, r.cert_index)) AS to_epoch
                 FROM ev r
                 WHERE NOT r.is_dereg
               )
               SELECT dh.raw AS "raw!", dh.has_script AS "has_script!",
                      COUNT(DISTINCT a.id) AS "eligible!"
               FROM per p
               JOIN drep_hash dh ON dh.id = p.drep
               JOIN act a ON a.closed >= p.from_epoch
                         AND a.opened <= COALESCE(p.to_epoch, 2147483647)
               WHERE dh.raw IS NOT NULL
               GROUP BY dh.raw, dh.has_script"#,
            last_tx_id
        )
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let tag = if r.has_script { 0x01u8 } else { 0x00 };
                ([&[tag][..], &r.raw[..]].concat(), r.eligible.max(0) as u32)
            })
            .collect())
    }

    /// Latest `ada_pots` `(reserves, stakeable)` in lovelace.
    /// - `reserves`: not-yet-minted ADA; circulating supply = max supply − reserves.
    /// - `stakeable`: ADA that can be delegated = `utxo + rewards + fees`, i.e. supply
    ///   minus everything locked in protocol pots (reserves, treasury, deposits). This
    ///   is the % staked denominator, so the ratio → 100% when all of it is delegated.
    ///
    /// Both settle at epoch boundaries, so the caller caches them. Returns `(0, 0)` if
    /// `ada_pots` is empty (pre-Shelley).
    pub async fn reserves_and_stakeable(&self) -> Result<(i64, i64), sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT reserves::bigint AS "reserves!",
                      (utxo + rewards + fees)::bigint AS "stakeable!"
               FROM ada_pots ORDER BY id DESC LIMIT 1"#
        )
        .fetch_optional(&self.db)
        .await?;
        Ok(row.map(|r| (r.reserves, r.stakeable)).unwrap_or((0, 0)))
    }

    /// Count of currently-active (not expired) DReps. db-sync's `drep_distr` carries
    /// `active_until` — the epoch through which each DRep stays active, with the
    /// `drepActivity` + dormancy math already applied — so a DRep is active when
    /// `active_until >= current_epoch`. The predefined Always-Abstain / No-Confidence
    /// have a NULL `active_until` (never expire), and are excluded as not real DReps.
    /// Reads the latest distribution epoch present.
    pub async fn active_drep_count(&self, current_epoch: i64) -> Result<i64, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT COUNT(*)::bigint AS "count!"
               FROM drep_distr dd
               WHERE dd.epoch_no = (SELECT MAX(epoch_no) FROM drep_distr)
                 AND dd.active_until IS NOT NULL
                 AND dd.active_until >= $1"#,
            current_epoch as i32
        )
        .fetch_one(&self.db)
        .await?;
        Ok(row.count)
    }

    /// Each DRep's `active_until` from the latest `drep_distr`, as
    /// `(drep_hash.raw, has_script, active_until)`. Refreshes `DRep::active_until` at
    /// epoch boundaries (and the resume backfill); the caller rebuilds the tagged key
    /// (`[has_script ? 0x01 : 0x00] ++ raw`) to match the `dreps` map. Only rows with a
    /// non-NULL `active_until` (real DReps) are returned.
    pub async fn drep_active_until(&self) -> Result<Vec<(Vec<u8>, bool, i64)>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT dh.raw AS "raw!", dh.has_script AS "has_script!",
                      dd.active_until::bigint AS "active_until!"
               FROM drep_distr dd
               JOIN drep_hash dh ON dh.id = dd.hash_id
               WHERE dd.epoch_no = (SELECT MAX(epoch_no) FROM drep_distr)
                 AND dd.active_until IS NOT NULL
                 AND dh.raw IS NOT NULL"#
        )
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| (r.raw, r.has_script, r.active_until))
            .collect())
    }

    /// Per-pool active (epoch) stake for `epoch`, aggregated from `epoch_stake`. This is the stable
    /// per-epoch denominator for the feed's stake-change significance threshold — one aggregate
    /// query, refreshed once per epoch (see `State::populate_active_stakes`).
    pub async fn pool_active_stakes(&self, epoch: u64) -> Result<Vec<(Vec<u8>, i64)>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT ph.hash_raw AS "hash!", SUM(es.amount)::bigint AS "amount!"
               FROM epoch_stake es
               JOIN pool_hash ph ON ph.id = es.pool_id
               WHERE es.epoch_no = $1
               GROUP BY ph.hash_raw"#,
            epoch as i32
        )
        .fetch_all(&self.db)
        .await?;
        Ok(rows.into_iter().map(|r| (r.hash, r.amount)).collect())
    }

    /// Per-DRep active (epoch) voting power for `epoch`, from `drep_distr`. DRep-feed analogue of
    /// `pool_active_stakes`. The key is `[0x00 key | 0x01 script] ++ raw`, matching the DRep
    /// credential encoding used in state (`mempool::extract_vote_subjects`, delegations).
    pub async fn drep_active_stakes(&self, epoch: u64) -> Result<Vec<(Vec<u8>, i64)>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT dh.raw AS "raw!", dh.has_script AS "has_script!", dd.amount AS "amount!"
               FROM drep_distr dd
               JOIN drep_hash dh ON dh.id = dd.hash_id
               WHERE dd.epoch_no = $1 AND dh.raw IS NOT NULL"#,
            epoch as i32
        )
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let prefix: u8 = if r.has_script { 0x01 } else { 0x00 };
                ([&[prefix][..], &r.raw].concat(), r.amount)
            })
            .collect())
    }

    /// Current pool delegations as of `last_tx_id`, each with the slot at which the
    /// credential's **current uninterrupted run** with that pool began (see [`Delegation`]):
    /// re-delegating to the same pool doesn't restart the run, switching away (or a stake
    /// deregistration) and coming back does.
    ///
    /// Gaps-and-islands over `delegation ∪ stake_deregistration` (deregs as a NULL target, so
    /// they break a run like any other change): `LAG` marks each target change, a running sum
    /// numbers the runs, and the last run per credential is its current one. Ordering is
    /// `(tx_id, cert_index)` — 112 mainnet credentials have a dereg and a delegation in the
    /// same tx, and `tx_id` alone gets them wrong. `slot_no` is on `delegation` itself, so
    /// nothing joins `tx`/`block` here. ~13 s on mainnet, paid once per cold reset.
    pub async fn pool_delegations(
        &self,
        last_tx_id: i64,
    ) -> Result<
        (
            HashMap<Vec<u8>, Delegation>,
            HashMap<Vec<u8>, HashSet<Vec<u8>>>,
        ),
        sqlx::Error,
    > {
        let mut rows = sqlx::query!(
            r#"WITH ev AS (
                SELECT addr_id, tx_id, cert_index, pool_hash_id AS target, slot_no::bigint AS slot
                FROM delegation WHERE tx_id <= $1
                UNION ALL
                SELECT addr_id, tx_id, cert_index, NULL::bigint, NULL::bigint
                FROM stake_deregistration WHERE tx_id <= $1
            ), lagged AS (
                SELECT addr_id, tx_id, cert_index, target, slot,
                       (target IS DISTINCT FROM
                        LAG(target) OVER (PARTITION BY addr_id ORDER BY tx_id, cert_index))::int
                        AS brk
                FROM ev
            ), grouped AS (
                SELECT addr_id, target, slot,
                       SUM(brk) OVER (PARTITION BY addr_id ORDER BY tx_id, cert_index) AS grp
                FROM lagged
            ), runs AS (
                SELECT addr_id, target, grp, MIN(slot) AS since_slot
                FROM grouped GROUP BY addr_id, target, grp
            ), cur AS (
                SELECT DISTINCT ON (addr_id) addr_id, target, since_slot
                FROM runs ORDER BY addr_id, grp DESC
            )
            SELECT sa.hash_raw AS "stake_address!", ph.hash_raw AS "pool_id!",
                   cur.since_slot AS "since_slot!"
            FROM cur
            JOIN stake_address sa ON sa.id = cur.addr_id
            JOIN pool_hash ph ON ph.id = cur.target"#,
            last_tx_id
        )
        .fetch(&self.db);

        let mut delegations: HashMap<Vec<u8>, Delegation> = HashMap::new();
        let mut delegators: HashMap<Vec<u8>, HashSet<Vec<u8>>> = HashMap::new();
        while let Some(row) = rows.try_next().await? {
            // db-sync hash_raw is 29 bytes (header + 28-byte credential); strip header
            let cred = row.stake_address[1..].to_vec();
            delegations.insert(
                cred.clone(),
                Delegation::new(&row.pool_id, row.since_slot.max(0) as u64),
            );
            delegators.entry(row.pool_id).or_default().insert(cred);
        }

        Ok((delegations, delegators))
    }

    /// Per-address balance at `last_tx_id`, from one grouped scan of unconsumed UTXOs —
    /// expensive on mainnet, paid once per cold reset. Returns `(bech32 address, lovelace)`;
    /// addresses are returned bech32-encoded (the caller parses to bytes and skips Byron /
    /// non-bech32 ones — they don't appear in feeds).
    pub async fn address_balances(
        &self,
        last_tx_id: i64,
    ) -> Result<Vec<(String, i64)>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT a.address AS "address!", b.balance AS "balance!"
            FROM (
                SELECT address_id, SUM(value)::bigint AS balance
                FROM tx_out
                WHERE tx_id <= $1
                  AND (consumed_by_tx_id IS NULL OR consumed_by_tx_id > $1)
                GROUP BY address_id
            ) b
            JOIN address a ON a.id = b.address_id"#,
            last_tx_id
        )
        .fetch_all(&self.db)
        .await?;

        Ok(rows.into_iter().map(|r| (r.address, r.balance)).collect())
    }

    /// Stream every address's current (unspent as-of `last_tx_id`) multi-asset
    /// holdings as `(bech32 address, policy bytes, name bytes, unspent-UTXO count)`,
    /// ordered by address so the caller can group per address, invoking `f` once per
    /// token. The cold-start populate for the global [`BlockSnapshot::asset_holdings`]
    /// map (warm resume deserializes instead). Heavy — a full join of the unspent
    /// `tx_out` set with `ma_tx_out` (~15M output rows); streamed (`fetch`, not
    /// `fetch_all`) so the result never materializes as one giant `Vec`. Counts per
    /// `(address_id, ident)` in a MATERIALIZED CTE on integer keys, then resolves the
    /// text address plus the asset's policy/name (binary — the map keys, fingerprint
    /// derived on demand). `c` is the summed held quantity (not a UTXO count), as **text**:
    /// a token's per-address total can exceed i64, and a `::bigint` cast throws "bigint out
    /// of range", so the caller parses to u64 (saturating).
    pub async fn asset_holdings_for_each<F: FnMut(String, Vec<u8>, Vec<u8>, String, i64)>(
        &self,
        last_tx_id: i64,
        mut f: F,
    ) -> Result<(), sqlx::Error> {
        let mut stream = sqlx::query!(
            r#"WITH held AS MATERIALIZED (
                SELECT o.address_id, m.ident, SUM(m.quantity)::text AS c
                FROM tx_out o
                JOIN ma_tx_out m ON m.tx_out_id = o.id
                WHERE o.tx_id <= $1
                  AND (o.consumed_by_tx_id IS NULL OR o.consumed_by_tx_id > $1)
                GROUP BY o.address_id, m.ident
            )
            SELECT a.address AS "address!", ma.policy AS "policy!", ma.name AS "name!", held.c AS "count!", held.ident AS "ident!"
            FROM held
            JOIN address a ON a.id = held.address_id
            JOIN multi_asset ma ON ma.id = held.ident
            ORDER BY held.address_id"#,
            last_tx_id
        )
        .fetch(&self.db);
        while let Some(r) = stream.try_next().await? {
            f(r.address, r.policy, r.name, r.count, r.ident);
        }
        Ok(())
    }

    /// First-mint **slot** per asset `ident` (`multi_asset.id`), aggregated from
    /// `ma_tx_mint → tx → block`. Streamed (`fetch`) so the ~11M-row result never materializes
    /// as one `Vec`. The heavy cold-start join (~minutes over ~19M mint rows, wants
    /// `idx_ma_tx_mint_ident`); warm resume reads the slots from the snapshot instead. Keyed by
    /// `ident` (8 bytes) rather than `(policy, name)` to keep the transient reset map small. The
    /// slot (not block time) is what the packed holdings leaf stores — only for sorting.
    pub async fn asset_mint_times_for_each<F: FnMut(i64, i64)>(
        &self,
        mut f: F,
    ) -> Result<(), sqlx::Error> {
        let mut stream = sqlx::query!(
            r#"SELECT m.ident AS "ident!", MIN(b.slot_no)::bigint AS "first_mint!"
               FROM ma_tx_mint m
               JOIN tx t ON t.id = m.tx_id
               JOIN block b ON b.id = t.block_id
               GROUP BY m.ident"#
        )
        .fetch(&self.db);
        while let Some(r) = stream.try_next().await? {
            f(r.ident, r.first_mint);
        }
        Ok(())
    }

    pub async fn rewards(
        &self,
        current_epoch: u64,
        last_tx_id: i64,
    ) -> Result<HashMap<Vec<u8>, i64>, sqlx::Error> {
        // Aggregate by the integer `addr_id` BEFORE joining `stake_address`.
        // Grouping the ~437M-row union by an int collapses it to ~5M groups in
        // memory; joining `stake_address` then runs on those via the PK index.
        // Grouping by the 38-byte `hash_raw` instead (i.e. joining first) forces a
        // 437M-row hash join + a disk-spilling group-by (EXPLAIN ~7x costlier).
        // `addr_id` ↔ `hash_raw` is 1:1, so the result is identical.
        let mut rows = sqlx::query!(
            r#"SELECT sa.hash_raw AS stake_address, t.net AS "net!"
            FROM (
                SELECT addr_id, SUM(amount)::bigint AS net
                FROM (
                    SELECT addr_id, amount FROM reward WHERE spendable_epoch <= $1
                    UNION ALL
                    SELECT addr_id, amount FROM reward_rest WHERE spendable_epoch <= $1
                    UNION ALL
                    SELECT addr_id, -amount FROM withdrawal WHERE tx_id <= $2
                ) u
                GROUP BY addr_id
            ) t
            JOIN stake_address sa ON sa.id = t.addr_id"#,
            current_epoch as i64,
            last_tx_id
        )
        .fetch(&self.db);

        let mut rewards: HashMap<Vec<u8>, i64> = HashMap::new();
        while let Some(row) = rows.try_next().await? {
            let cred = row.stake_address[1..].to_vec();
            rewards.insert(cred, row.net);
        }
        drop(rows);

        if self.has_direct_deposits().await? {
            let deposits: Vec<(Vec<u8>, i64)> = sqlx::query_as(
                r#"SELECT sa.hash_raw::bytea, SUM(d.amount)::bigint
                FROM direct_deposit d
                JOIN stake_address sa ON sa.id = d.addr_id
                WHERE d.tx_id <= $1
                GROUP BY sa.hash_raw"#,
            )
            .bind(last_tx_id)
            .fetch_all(&self.db)
            .await?;
            for (stake_address, amount) in deposits {
                *rewards.entry(stake_address[1..].to_vec()).or_insert(0) += amount;
            }
        }

        Ok(rewards)
    }

    pub async fn epoch_reward_delta(
        &self,
        epoch: u64,
    ) -> Result<HashMap<Vec<u8>, i64>, sqlx::Error> {
        let mut rows = sqlx::query!(
            r#"SELECT sa.hash_raw AS stake_address,
                      SUM(t.amount)::bigint AS "delta!"
            FROM (
                SELECT addr_id, amount FROM reward WHERE spendable_epoch = $1
                UNION ALL
                SELECT addr_id, amount FROM reward_rest WHERE spendable_epoch = $1
            ) t
            JOIN stake_address sa ON sa.id = t.addr_id
            GROUP BY sa.hash_raw"#,
            epoch as i64
        )
        .fetch(&self.db);

        let mut deltas: HashMap<Vec<u8>, i64> = HashMap::new();
        while let Some(row) = rows.try_next().await? {
            let cred = row.stake_address[1..].to_vec();
            deltas.insert(cred, row.delta);
        }

        Ok(deltas)
    }

    /// Current DRep delegations as of `last_tx_id`, each with its run's start slot — the
    /// `delegation_vote` twin of [`Self::pool_delegations`], same gaps-and-islands shape and
    /// same "a re-delegation to the same DRep doesn't restart the run" rule.
    ///
    /// One difference that costs real time: `delegation_vote` has no `slot_no`, so the start
    /// slot needs a `tx → block` hop. That join is done **once, set-based, on the surviving
    /// ~280k rows at the end** — doing it per event inside the window pass is ~5× slower
    /// against the 122M-row `tx` table.
    pub async fn drep_delegations(
        &self,
        last_tx_id: i64,
    ) -> Result<
        (
            HashMap<Vec<u8>, Delegation>,
            HashMap<Vec<u8>, HashSet<Vec<u8>>>,
        ),
        sqlx::Error,
    > {
        let mut rows = sqlx::query!(
            r#"WITH ev AS (
                SELECT addr_id, tx_id, cert_index, drep_hash_id AS target
                FROM delegation_vote WHERE tx_id <= $1
                UNION ALL
                SELECT addr_id, tx_id, cert_index, NULL::bigint
                FROM stake_deregistration
                WHERE tx_id <= $1
                  AND tx_id >= (SELECT MIN(tx_id) FROM delegation_vote)
            ), lagged AS (
                SELECT addr_id, tx_id, cert_index, target,
                       (target IS DISTINCT FROM
                        LAG(target) OVER (PARTITION BY addr_id ORDER BY tx_id, cert_index))::int
                        AS brk
                FROM ev
            ), grouped AS (
                SELECT addr_id, target, tx_id,
                       SUM(brk) OVER (PARTITION BY addr_id ORDER BY tx_id, cert_index) AS grp
                FROM lagged
            ), runs AS (
                SELECT addr_id, target, grp, MIN(tx_id) AS since_tx
                FROM grouped GROUP BY addr_id, target, grp
            ), cur AS (
                SELECT DISTINCT ON (addr_id) addr_id, target, since_tx
                FROM runs ORDER BY addr_id, grp DESC
            )
            SELECT sa.hash_raw AS "stake_address!",
                   dh.raw AS drep_raw,
                   dh.has_script AS "drep_has_script!",
                   dh.view AS "drep_view!",
                   b.slot_no AS "since_slot!"
            FROM cur
            JOIN stake_address sa ON sa.id = cur.addr_id
            JOIN drep_hash dh ON dh.id = cur.target
            JOIN tx t ON t.id = cur.since_tx
            JOIN block b ON b.id = t.block_id"#,
            last_tx_id
        )
        .fetch(&self.db);

        let mut delegations: HashMap<Vec<u8>, Delegation> = HashMap::new();
        let mut delegators: HashMap<Vec<u8>, HashSet<Vec<u8>>> = HashMap::new();
        while let Some(row) = rows.try_next().await? {
            let drep_bytes = if row.drep_view.starts_with("drep_always_abstain") {
                vec![0x02]
            } else if row.drep_view.starts_with("drep_always_no_confidence") {
                vec![0x03]
            } else if let Some(raw) = &row.drep_raw {
                let tag = if row.drep_has_script { 0x01u8 } else { 0x00 };
                [&[tag][..], raw].concat()
            } else {
                continue;
            };
            // db-sync hash_raw is 29 bytes (header + 28-byte credential); strip header
            let cred = row.stake_address[1..].to_vec();
            delegations.insert(
                cred.clone(),
                Delegation::new(&drep_bytes, row.since_slot.max(0) as u64),
            );
            delegators.entry(drep_bytes).or_default().insert(cred);
        }

        Ok((delegations, delegators))
    }

    /// Full pool-delegation history for one stake credential (29-byte `hash_raw`),
    /// oldest-first, with each event's previous target via `LAG`. Stake
    /// deregistrations are interleaved as `to: None` so the `from` chain is correct
    /// across them. `addr_id`-indexed (small per address).
    pub async fn pool_delegation_history(
        &self,
        hash_raw: &[u8],
    ) -> Result<Vec<DelegationEvent>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT encode(tx_hash, 'hex') AS "tx_hash!",
                      to_pool,
                      lag(to_pool) OVER w AS from_pool
            FROM (
                SELECT t.hash AS tx_hash, d.tx_id, d.cert_index, ph.hash_raw AS to_pool
                FROM delegation d
                JOIN tx t ON t.id = d.tx_id
                JOIN pool_hash ph ON ph.id = d.pool_hash_id
                WHERE d.addr_id = (SELECT id FROM stake_address WHERE hash_raw = $1)
                UNION ALL
                SELECT t.hash, sd.tx_id, sd.cert_index, NULL::bytea
                FROM stake_deregistration sd
                JOIN tx t ON t.id = sd.tx_id
                WHERE sd.addr_id = (SELECT id FROM stake_address WHERE hash_raw = $1)
            ) e
            WINDOW w AS (ORDER BY tx_id, cert_index)
            ORDER BY tx_id, cert_index"#,
            hash_raw
        )
        .fetch_all(&self.db)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| DelegationEvent {
                tx_hash: r.tx_hash,
                to: r.to_pool,
                from: r.from_pool,
            })
            .collect())
    }

    /// Full DRep-delegation history for one stake credential, oldest-first, with the
    /// previous target via `LAG`. Stake deregistrations are interleaved as `to: None`.
    /// DRep bytes are built the same way as `drep_delegations` (tag+hash, or the
    /// 0x02/0x03 sentinels for the predefined DReps).
    pub async fn drep_delegation_history(
        &self,
        hash_raw: &[u8],
    ) -> Result<Vec<DelegationEvent>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT encode(tx_hash, 'hex') AS "tx_hash!",
                      to_raw, to_script, to_view,
                      lag(to_raw) OVER w AS from_raw,
                      lag(to_script) OVER w AS from_script,
                      lag(to_view) OVER w AS from_view
            FROM (
                SELECT t.hash AS tx_hash, dv.tx_id, dv.cert_index,
                       dh.raw AS to_raw, dh.has_script AS to_script, dh.view AS to_view
                FROM delegation_vote dv
                JOIN tx t ON t.id = dv.tx_id
                JOIN drep_hash dh ON dh.id = dv.drep_hash_id
                WHERE dv.addr_id = (SELECT id FROM stake_address WHERE hash_raw = $1)
                UNION ALL
                SELECT t.hash, sd.tx_id, sd.cert_index, NULL::bytea, NULL::boolean, NULL::varchar
                FROM stake_deregistration sd
                JOIN tx t ON t.id = sd.tx_id
                WHERE sd.addr_id = (SELECT id FROM stake_address WHERE hash_raw = $1)
            ) e
            WINDOW w AS (ORDER BY tx_id, cert_index)
            ORDER BY tx_id, cert_index"#,
            hash_raw
        )
        .fetch_all(&self.db)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| DelegationEvent {
                tx_hash: r.tx_hash,
                to: drep_bytes(r.to_raw.as_deref(), r.to_script, r.to_view.as_deref()),
                from: drep_bytes(r.from_raw.as_deref(), r.from_script, r.from_view.as_deref()),
            })
            .collect())
    }

    /// Per-source reward rows for one stake credential, spendable in `(min_epoch, max_epoch]`,
    /// as `(epoch, type, pool_hash, amount)`. Pool rewards (`member`/`leader`) carry the source
    /// pool's `hash_raw`; `reward_rest` rows (reserves/treasury/…) have `None`. Drives the
    /// per-epoch REWARDS capsule; summing all rows per epoch reproduces `stake_reward_deltas`.
    /// `addr_id`-indexed.
    pub async fn stake_epoch_rewards(
        &self,
        hash_raw: &[u8],
        min_epoch: i64,
        max_epoch: i64,
    ) -> Result<Vec<(i64, String, Option<Vec<u8>>, i64)>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT epoch AS "epoch!", label AS "label!",
                      pool_hash, amount AS "amount!"
            FROM (
                SELECT r.spendable_epoch AS epoch, r.type::text AS label,
                       ph.hash_raw AS pool_hash, SUM(r.amount)::bigint AS amount
                FROM reward r
                JOIN pool_hash ph ON ph.id = r.pool_id
                WHERE r.addr_id = (SELECT id FROM stake_address WHERE hash_raw = $1)
                  AND r.spendable_epoch > $2 AND r.spendable_epoch <= $3
                GROUP BY r.spendable_epoch, r.type, ph.hash_raw
                UNION ALL
                SELECT rr.spendable_epoch, rr.type::text,
                       NULL::bytea, SUM(rr.amount)::bigint
                FROM reward_rest rr
                WHERE rr.addr_id = (SELECT id FROM stake_address WHERE hash_raw = $1)
                  AND rr.spendable_epoch > $2 AND rr.spendable_epoch <= $3
                GROUP BY rr.spendable_epoch, rr.type
            ) t
            ORDER BY epoch"#,
            hash_raw,
            min_epoch,
            max_epoch,
        )
        .fetch_all(&self.db)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| (r.epoch, r.label, r.pool_hash, r.amount))
            .collect())
    }

    /// Reward withdrawals for one stake credential at `slot_no >= min_slot`, as
    /// `(slot_no, amount)`. Used to undo the reward balance backward for withdrawal
    /// txs that aren't in the replayed set (their outputs went elsewhere).
    /// `addr_id`-indexed. Direct deposits into the account are included as negative amounts.
    pub async fn stake_withdrawals_since(
        &self,
        hash_raw: &[u8],
        min_slot: i64,
    ) -> Result<Vec<(i64, i64)>, sqlx::Error> {
        // Bound on `w.tx_id` (not `b.slot_no` post-join): tx ids increase monotonically
        // with chain order, so `tx_id >= first-tx-of-first-block-at-slot-≥-min_slot` is
        // exactly `slot_no >= min_slot`. This lets the (addr_id, tx_id) composite seek
        // straight to the account's recent withdrawals instead of `idx_withdrawal_addr_id`
        // fetching *all* of them (≈1.5M for a script stake) only to drop the old ones.
        let rows = sqlx::query!(
            r#"WITH bnd AS MATERIALIZED (
                SELECT COALESCE(MIN(t.id), 9223372036854775807) AS min_tx_id
                FROM tx t
                WHERE t.block_id =
                    (SELECT id FROM block WHERE slot_no >= $2 ORDER BY slot_no ASC LIMIT 1)
            )
            SELECT b.slot_no AS "slot!", w.amount::bigint AS "amount!"
            FROM withdrawal w
            JOIN tx ON tx.id = w.tx_id
            JOIN block b ON b.id = tx.block_id
            WHERE w.addr_id = (SELECT id FROM stake_address WHERE hash_raw = $1)
              AND w.tx_id >= (SELECT min_tx_id FROM bnd)"#,
            hash_raw,
            min_slot,
        )
        .fetch_all(&self.db)
        .await?;

        let mut changes: Vec<(i64, i64)> = rows.into_iter().map(|r| (r.slot, r.amount)).collect();
        if self.has_direct_deposits().await? {
            let deposits: Vec<(i64, i64)> = sqlx::query_as(
                r#"SELECT b.slot_no::bigint, -d.amount::bigint
                FROM direct_deposit d
                JOIN tx ON tx.id = d.tx_id
                JOIN block b ON b.id = tx.block_id
                WHERE d.addr_id = (SELECT id FROM stake_address WHERE hash_raw = $1)
                  AND b.slot_no >= $2"#,
            )
            .bind(hash_raw)
            .bind(min_slot)
            .fetch_all(&self.db)
            .await?;
            changes.extend(deposits);
        }
        Ok(changes)
    }

    /// Fetch DRep metadata (given_name) from off-chain vote data.
    /// Returns a map keyed by DRep bytes (tag + raw hash).
    pub async fn drep_metadata(
        &self,
        last_tx_id: i64,
        since_id: i64,
    ) -> Result<HashMap<Vec<u8>, DRep>, sqlx::Error> {
        let mut rows = sqlx::query!(
            r#"SELECT dh.raw AS drep_raw,
                      dh.has_script AS drep_has_script,
                      dd.given_name,
                      (SELECT ddist.active_until::bigint FROM drep_distr ddist
                       WHERE ddist.hash_id = dh.id
                         AND ddist.epoch_no = (SELECT MAX(epoch_no) FROM drep_distr)
                      ) AS active_until
            FROM drep_registration dr
            JOIN drep_hash dh ON dh.id = dr.drep_hash_id
            JOIN off_chain_vote_data ovd ON ovd.voting_anchor_id = dr.voting_anchor_id
            JOIN off_chain_vote_drep_data dd ON dd.off_chain_vote_data_id = ovd.id
            WHERE dr.tx_id <= $1
              AND dh.raw IS NOT NULL
              -- Incremental cursor: only DReps whose off-chain metadata row is newer than
              -- `since_id` (0 = all, at reset). Rollbacks never reuse ids, so > is safe.
              AND dd.id > $2
              -- Latest registration that carried an anchor: a deregistration (and the
              -- initial register cert) has voting_anchor_id NULL, so picking the plain
              -- MAX(id) would drop the name of a deregistered/updated DRep whose
              -- metadata is still in db-sync.
              AND dr.id = (
                  SELECT MAX(dr2.id) FROM drep_registration dr2
                  WHERE dr2.drep_hash_id = dr.drep_hash_id AND dr2.tx_id <= $1
                    AND dr2.voting_anchor_id IS NOT NULL
              )"#,
            last_tx_id,
            since_id
        )
        .fetch(&self.db);

        let mut dreps: HashMap<Vec<u8>, DRep> = HashMap::new();
        while let Some(row) = rows.try_next().await? {
            let Some(raw) = &row.drep_raw else { continue };
            let tag = if row.drep_has_script { 0x01u8 } else { 0x00 };
            let hash_bytes = [&[tag][..], raw].concat();
            dreps.insert(
                hash_bytes.clone(),
                DRep {
                    hash_bytes,
                    given_name: Some(row.given_name),
                    active_until: row.active_until,
                },
            );
        }

        Ok(dreps)
    }

    /// Highest `off_chain_pool_data.id` — the cheap (PK max) gate for the live
    /// ticker refresh: only query the rows themselves when this exceeds the cursor.
    pub async fn max_pool_meta_id(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar!(r#"SELECT COALESCE(MAX(id), 0) AS "max!" FROM off_chain_pool_data"#)
            .fetch_one(&self.db)
            .await
    }

    /// Highest `off_chain_vote_drep_data.id` — gate for the live DRep-name refresh.
    pub async fn max_drep_meta_id(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar!(
            r#"SELECT COALESCE(MAX(id), 0) AS "max!" FROM off_chain_vote_drep_data"#
        )
        .fetch_one(&self.db)
        .await
    }

    /// Off-chain pool tickers fetched since `since_id` (0 = all). Returns
    /// `(pool hash_raw, ticker, off_chain_pool_data.id)` ordered by id, so applying
    /// in order leaves the latest ticker per pool. db-sync appends a row per fetch and
    /// never reuses ids, so `id > since_id` is rollback-safe.
    pub async fn pool_ticker_updates(
        &self,
        since_id: i64,
    ) -> Result<Vec<(Vec<u8>, String, i64)>, sqlx::Error> {
        Ok(sqlx::query!(
            r#"SELECT ph.hash_raw, ocpd.ticker_name AS "ticker_name!", ocpd.id
            FROM off_chain_pool_data ocpd
            JOIN pool_hash ph ON ph.id = ocpd.pool_id
            WHERE ocpd.id > $1
            ORDER BY ocpd.id"#,
            since_id
        )
        .fetch_all(&self.db)
        .await?
        .into_iter()
        .map(|r| (r.hash_raw, r.ticker_name, r.id))
        .collect())
    }

    /// Fetch CIP-68 decimals, keyed by the **user token** that actually carries
    /// them. Returns `(policy, user_token_name, decimals)` — the caller stores one
    /// fingerprint per token.
    ///
    /// Inverted search: per CIP-68 only (333) FT / (444) RFT user tokens have
    /// decimals (never a (222) NFT), and there are only ~5k of those vs ~297k
    /// (100) reference tokens. So we enumerate the FT/RFT (via the partial
    /// `idx_multi_asset_cip68_ft`), resolve each to its (100) reference token's id
    /// (`unique_multi_asset`), and read decimals from that reference's current
    /// datum — ~5k `ma_tx_out.ident` index lookups instead of a 472M-row scan
    /// (~230s → ~2s).
    pub async fn cip68_metadata(
        &self,
        last_tx_id: i64,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>, Option<i32>, Option<String>)>, sqlx::Error> {
        // The datum value JSONB is {"fields":[{"map":[{"k":…,"v":{"int":…}}]}, …]};
        // we read the "decimals" key (hex 646563696d616c73) from the first field's
        // map. Two indexed datum joins + COALESCE cover both inline and hash-
        // referenced datums — the single `ON d.id=… OR d.hash=…` form is a ~180s
        // trap (neither index usable).
        let rows = sqlx::query!(
            r#"WITH ref AS MATERIALIZED (
                -- real 333/444 user token paired with its (100) reference id
                SELECT ft.policy AS policy, ft.name AS user_name, rma.id AS ref_id
                FROM multi_asset ft
                JOIN multi_asset rma ON rma.policy = ft.policy
                  AND rma.name = '\x000643b0'::bytea || substring(ft.name FROM 5)
                WHERE substring(ft.name FROM 1 FOR 4) IN ('\x0014df10', '\x001bc280')
            ),
            held AS MATERIALIZED (
                -- reference-token UTXO held as of last_tx_id. `ident = ANY(array)`
                -- keeps the index path; a plain join from the ref set flips to a
                -- parallel seq scan of all 472M ma_tx_out rows.
                SELECT mto.ident AS ref_id, txo.inline_datum_id, txo.data_hash
                FROM ma_tx_out mto
                JOIN tx_out txo ON txo.id = mto.tx_out_id
                WHERE mto.ident = ANY(ARRAY(SELECT DISTINCT ref_id FROM ref))
                  AND txo.tx_id <= $1
                  AND (txo.consumed_by_tx_id IS NULL OR txo.consumed_by_tx_id > $1)
            )
            SELECT ref.policy AS "policy!", ref.user_name AS "name!",
                   e->'k'->>'bytes' AS "key",
                   e->'v'->>'int' AS "int_value",
                   e->'v'->>'bytes' AS "bytes_value"
            FROM held
            JOIN ref ON ref.ref_id = held.ref_id
            LEFT JOIN datum di ON di.id = held.inline_datum_id
            LEFT JOIN datum dh ON dh.hash = held.data_hash
            CROSS JOIN LATERAL jsonb_array_elements(
                COALESCE(di.value, dh.value)->'fields'->0->'map'
            ) AS e
            -- 646563696d616c73 = "decimals", 7469636b6572 = "ticker". Both keys are
            -- read in one pass; splitting them into two queries would repeat the whole
            -- reference-token join, which is the expensive part.
            WHERE (e->'k') @> '{"bytes":"646563696d616c73"}'
               OR (e->'k') @> '{"bytes":"7469636b6572"}'"#,
            last_tx_id
        )
        .fetch_all(&self.db)
        .await?;

        // One row per key, so fold the pair back into one entry per token.
        let mut by_token: std::collections::HashMap<
            (Vec<u8>, Vec<u8>),
            (Option<i32>, Option<String>),
        > = std::collections::HashMap::new();
        for r in rows {
            let entry = by_token.entry((r.policy, r.name)).or_default();
            match r.key.as_deref() {
                Some("646563696d616c73") => entry.0 = r.int_value.and_then(|v| v.parse().ok()),
                Some("7469636b6572") => {
                    entry.1 = r
                        .bytes_value
                        .and_then(|hex| hex::decode(hex).ok())
                        .and_then(|b| String::from_utf8(b).ok())
                        .filter(|s| !s.is_empty())
                }
                _ => {}
            }
        }
        Ok(by_token
            .into_iter()
            .map(|((policy, name), (decimals, ticker))| (policy, name, decimals, ticker))
            .collect())
    }

    /// Find the most recent block at or before the given slot.
    /// Used at startup to find a valid intersection point for backfill.
    /// Fetch all current ADA Handle owners for the given policy IDs.
    /// Returns (handle_name, address, optional_datum_bytes) tuples.
    /// For classic and CIP-68 (222) handles, address is the token holder.
    /// For virtual (000) handles, datum_bytes contains the inline datum to parse.
    pub async fn handles(
        &self,
        policies: &[&[u8]],
    ) -> Result<Vec<(String, String, Option<Vec<u8>>)>, sqlx::Error> {
        let mut results = Vec::new();
        let mut classic = 0usize;
        let mut cip68 = 0usize;
        let mut virtual_count = 0usize;
        let mut skipped = 0usize;
        for policy in policies {
            let rows = sqlx::query!(
                r#"SELECT ma.name AS "name!", a.address AS "address!",
                    d.bytes AS "datum?"
                FROM tx_out
                JOIN ma_tx_out ON ma_tx_out.tx_out_id = tx_out.id
                JOIN multi_asset ma ON ma.id = ma_tx_out.ident
                JOIN address a ON a.id = tx_out.address_id
                LEFT JOIN datum d ON d.id = tx_out.inline_datum_id
                WHERE ma.policy = $1
                AND tx_out.consumed_by_tx_id IS NULL
                AND ma.name != '' AND ma.name IS NOT NULL
                AND substring(ma.name from 1 for 4) != '\x000643b0'"#,
                *policy as &[u8]
            )
            .fetch_all(&self.db)
            .await?;
            for r in rows {
                let (handle, is_virtual) = match parse_handle_name(&r.name) {
                    Some(parsed) => parsed,
                    None => {
                        skipped += 1;
                        continue;
                    }
                };
                let datum = if is_virtual {
                    virtual_count += 1;
                    r.datum
                } else if r.name.starts_with(CIP67_LABEL_222) {
                    cip68 += 1;
                    None
                } else {
                    classic += 1;
                    None
                };
                results.push((handle, r.address, datum));
            }
        }
        tracing::info!(
            classic,
            cip68,
            virtual_count,
            skipped,
            total = results.len(),
            "fetched ADA Handles from db-sync"
        );
        Ok(results)
    }

    /// Fetch governance action titles: "tx_hash#index" → title (or type as fallback).
    pub async fn gov_action_titles(
        &self,
    ) -> Result<std::collections::HashMap<String, String>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT encode(tx.hash, 'hex') AS "tx_hash!",
                    gap.index AS "index!",
                    gap.type AS "type!: String",
                    ovgad.title AS "title?"
            FROM gov_action_proposal gap
            JOIN tx ON tx.id = gap.tx_id
            LEFT JOIN voting_anchor va ON va.id = gap.voting_anchor_id
            LEFT JOIN off_chain_vote_data ovd ON ovd.voting_anchor_id = va.id
            LEFT JOIN off_chain_vote_gov_action_data ovgad ON ovgad.off_chain_vote_data_id = ovd.id"#
        )
        .fetch_all(&self.db)
        .await?;
        let mut map = std::collections::HashMap::new();
        for r in rows {
            let key = format!("{}#{}", r.tx_hash, r.index);
            let title = r.title.unwrap_or_else(|| r.r#type.clone());
            map.insert(key, title);
        }
        Ok(map)
    }

    pub async fn boundary_block(&self, boundary_slot: u64) -> Option<(u64, String)> {
        let row = sqlx::query!(
            r#"SELECT slot_no AS "slot!", encode(hash, 'hex') AS "hash!"
            FROM block WHERE slot_no <= $1 ORDER BY slot_no DESC LIMIT 1"#,
            boundary_slot as i64
        )
        .fetch_optional(&self.db)
        .await
        .ok()??;
        Some((row.slot as u64, row.hash))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `after_connect` settings apply per connection, so a typo or a rejected `SET` would only
    /// surface in production — where a missing `statement_timeout` means a wedged query parks
    /// its stage forever, which is the failure mode this exists to prevent. `#[ignore]`d because
    /// it opens a real connection rather than testing pure logic.
    ///
    ///     cargo test -- --ignored connection_settings_are_applied
    #[test]
    #[ignore]
    fn connection_settings_are_applied() {
        let url = Url::parse(&std::env::var("DATABASE_URL").expect("DATABASE_URL")).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // The pool is built inside the runtime: `connect_lazy_with` registers with the current
        // tokio context, which is the same reason `db_handle()` creates one pool per runtime.
        let (timeout, app): (String, String) = runtime.block_on(async {
            let db = DbSync::new(&url).expect("pool");
            let row: (String,) = sqlx::query_as("SHOW statement_timeout")
                .fetch_one(&db.db)
                .await
                .unwrap();
            let app: (String,) = sqlx::query_as("SHOW application_name")
                .fetch_one(&db.db)
                .await
                .unwrap();
            (row.0, app.0)
        });
        println!("statement_timeout={timeout} application_name={app}");
        assert_ne!(timeout, "0", "statement_timeout left unlimited");
        assert_eq!(app, APPLICATION_NAME);
    }
}
