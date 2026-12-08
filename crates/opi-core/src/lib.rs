pub mod brc20;
pub mod metrics;

use std::collections::BTreeMap;

/// Most blocks a module rolls back in one step: the scheduler refuses a
/// deeper disagreement with the journal, `OPI_PRUNE` keeps at least this
/// many blocks, and the API's push feed bounds its rollbacks and
/// confirmations by it.
pub const MAX_ROLLBACK_DEPTH: u32 = 1000;

/// Most parameter bytes a module sends in one batched statement. A block's
/// rows go out in as many statements as this takes, inside the block's
/// transaction, which keeps each well under Postgres' 1 GB message limit.
pub const BATCH_BYTES: usize = 64 << 20;

/// Bytes a row carries besides its variable-length columns, for
/// [`byte_chunks`].
pub const ROW_BYTES: usize = 128;

/// Splits `items` into consecutive runs whose `size` sums stay within
/// `budget`. An item larger than `budget` makes a run of its own, and an
/// empty `items` makes no run.
pub fn byte_chunks<'a, T>(
    items: &'a [T],
    budget: usize,
    size: impl Fn(&T) -> usize + 'a,
) -> impl Iterator<Item = &'a [T]> + 'a {
    let mut rest = items;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let mut total = 0usize;
        let mut len = 0;
        for item in rest {
            let item_size = size(item);
            if len > 0 && total.saturating_add(item_size) > budget {
                break;
            }
            total = total.saturating_add(item_size);
            len += 1;
        }
        let (chunk, tail) = rest.split_at(len);
        rest = tail;
        Some(chunk)
    })
}

/// How much of its history a module keeps, from `<MODULE>_HISTORY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum History {
    /// Every event since the module's start height.
    #[default]
    Full,
    /// Current state, and the events of the last [`MAX_ROLLBACK_DEPTH`]
    /// blocks that a rollback reads.
    Window,
}

impl History {
    /// Parses `value` of the variable `var`: `full` (the default when unset)
    /// or `window`.
    pub fn parse(var: &str, value: Option<&str>) -> anyhow::Result<History> {
        match value {
            None | Some("full") => Ok(History::Full),
            Some("window") => Ok(History::Window),
            Some(other) => anyhow::bail!("{var} is {other}; expected full or window"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            History::Full => "full",
            History::Window => "window",
        }
    }
}

/// Block-level metadata for one finalized height.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockInfo {
    pub height: u32,
    pub hash: String,
    pub time: u32,
}

/// Static facts about one inscription, keyed by its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InscriptionInfo {
    pub inscription_id: String,
    pub inscription_number: i32,
    pub cursed_for_brc20: bool,
    pub parent_id: Option<String>,
    pub is_json: bool,
    pub content: Vec<u8>,
    pub content_type: Vec<u8>,
    pub metaprotocol: Vec<u8>,
}

/// One inscription movement within a block.
///
/// `idx` orders movements inside `height`. `old_satpoint` is `None` for
/// creations. Inscription ids use the `txidi<index>` form and satpoints the
/// `txid:vout:offset` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InscriptionRecord {
    pub height: u32,
    pub idx: u32,
    pub inscription_id: String,
    pub old_satpoint: Option<String>,
    pub new_satpoint: String,
    pub sent_as_fee: bool,
    pub new_output_value: u64,
    pub txid: String,
    pub new_pkscript: Vec<u8>,
}

/// A height and the block hash a module stored for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockRef {
    pub height: u32,
    pub hash: String,
}

/// The inscription movements of one block in idx order, with the info of
/// every inscription they reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InscriptionFeed {
    pub records: Vec<InscriptionRecord>,
    pub infos: BTreeMap<String, InscriptionInfo>,
}

/// Creation facts of an inscription, carried by its creation move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InscriptionGenesis {
    /// ord's inscription number; negative for a cursed inscription.
    pub number: i32,
    /// ord's charm bits at creation.
    pub charms: u16,
    /// The envelope's content type as inscribed, `None` when it has none.
    pub content_type: Option<Vec<u8>>,
}

/// One creation or transfer of a bound inscription, as ord emits it. Every
/// one is in the feed, not only the BRC-20 ones. `satpoint` is where the
/// inscription lands, in `txid:vout:offset` form, and `pkscript` the script
/// of that output (empty for the null outpoint).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InscriptionMove {
    pub inscription_id: String,
    pub sequence_number: u32,
    /// `Some` for a creation.
    pub genesis: Option<InscriptionGenesis>,
    pub satpoint: String,
    pub pkscript: Vec<u8>,
}

/// Kind of a rune balance event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuneEventKind {
    Input,
    NewAllocation,
    Mint,
    Output,
    Burn,
}

impl RuneEventKind {
    /// Name of the kind in event hash strings.
    pub fn name(self) -> &'static str {
        match self {
            RuneEventKind::Input => "input",
            RuneEventKind::NewAllocation => "new_rune_allocation",
            RuneEventKind::Mint => "mint",
            RuneEventKind::Output => "output",
            RuneEventKind::Burn => "burn",
        }
    }

    /// Id of the kind in the `runes_event_types` table, 0 to 4.
    pub fn id(self) -> i16 {
        match self {
            RuneEventKind::Input => 0,
            RuneEventKind::NewAllocation => 1,
            RuneEventKind::Mint => 2,
            RuneEventKind::Output => 3,
            RuneEventKind::Burn => 4,
        }
    }
}

/// One rune balance event of a transaction. `outpoint` is `txid:vout` and
/// `rune_id` is `block:tx`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuneEvent {
    pub kind: RuneEventKind,
    pub txid: String,
    pub outpoint: Option<String>,
    pub pkscript: Option<Vec<u8>>,
    pub rune_id: String,
    pub amount: u128,
}

/// Mint terms of an etched rune.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuneTerms {
    pub amount: Option<u128>,
    pub cap: Option<u128>,
    pub height: (Option<u64>, Option<u64>),
    pub offset: (Option<u64>, Option<u64>),
}

/// A rune etched in a block. `rune` is the name's letters without spacers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuneEtching {
    pub rune_id: String,
    pub block: u64,
    pub divisibility: u8,
    pub etching: String,
    pub terms: Option<RuneTerms>,
    pub number: u64,
    pub premine: u128,
    pub rune: String,
    pub spacers: u32,
    pub symbol: Option<char>,
    pub timestamp: u64,
    pub turbo: bool,
}

/// Running burned and mint totals of a rune after a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuneCounter {
    pub rune_id: String,
    pub burned: u128,
    pub mints: u128,
}

/// Every outpoint a transaction with rune events spends, in input order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuneSpend {
    pub txid: String,
    pub outpoints: Vec<String>,
}

/// The rune records of one block, in the order the journal stores them.
///
/// `events` holds every event but the inputs, which name what a spent
/// outpoint carried: the runes module reads that from its own outpoint
/// balances, for the outpoints `spent` lists, and puts the input events at
/// the head of each transaction's events. The block's counter rows follow
/// from its mint and burn events and the module's running totals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuneFeed {
    pub events: Vec<RuneEvent>,
    pub etchings: Vec<RuneEtching>,
    pub spent: Vec<RuneSpend>,
}

/// Everything a module needs to index one finalized block, read from a single
/// consistent snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockView {
    pub height: u32,
    pub hash: String,
    pub time: u32,
    pub inscriptions: InscriptionFeed,
    pub runes: RuneFeed,
    /// Every inscription creation and transfer of the block in ord's
    /// emission order; empty unless the journal keeps them.
    pub inscription_moves: Vec<InscriptionMove>,
}

/// An indexer driven block by block by the scheduler.
#[async_trait::async_trait]
pub trait Module: Send {
    fn name(&self) -> &'static str;
    /// First height this module indexes on its network.
    fn start_height(&self) -> u32;
    /// Last block the module has applied.
    async fn cursor(&mut self) -> anyhow::Result<Option<BlockRef>>;
    /// Hash the module stored for `height`.
    async fn block_hash(&mut self, height: u32) -> anyhow::Result<Option<String>>;
    /// Drops every block above `height`.
    async fn rollback_to(&mut self, height: u32) -> anyhow::Result<()>;
    async fn apply(&mut self, block: &BlockView) -> anyhow::Result<()>;
    /// Deletes the module's history below `height` that neither the module
    /// nor the API reads: a rollback to `height` or above, and every API
    /// route, answer as before. Keeps everything by default.
    async fn prune_below(&mut self, _height: u32) -> anyhow::Result<()> {
        Ok(())
    }
    /// The connections of the module's database pool, for the process
    /// metrics; `None` when the module reports none.
    fn pool_stats(&self) -> Option<metrics::PoolStats> {
        None
    }
}

/// Read access to indexed block data, independent of the backing store.
pub trait BlockSource: Send + Sync {
    /// Highest finalized height.
    fn tip(&self) -> anyhow::Result<Option<u32>>;
    fn block_info(&self, height: u32) -> anyhow::Result<Option<BlockInfo>>;
    /// Records of `height` in idx order.
    fn inscription_records(&self, height: u32) -> anyhow::Result<Vec<InscriptionRecord>>;
    /// Header, records and referenced infos of `height` from one snapshot.
    /// `None` above the final tip.
    fn block_view(&self, height: u32) -> anyhow::Result<Option<BlockView>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_chunks_keep_order_and_the_budget() {
        let sizes = [3, 4, 2, 10, 1, 1];
        let chunks: Vec<&[usize]> = byte_chunks(&sizes, 7, |&s| s).collect();
        assert_eq!(chunks, vec![&[3, 4][..], &[2][..], &[10][..], &[1, 1][..]]);
        assert_eq!(byte_chunks(&[] as &[usize], 7, |&s| s).count(), 0);
        let all: Vec<&[usize]> = byte_chunks(&sizes, usize::MAX, |&s| s).collect();
        assert_eq!(all, vec![&sizes[..]]);
    }

    struct StubSource;

    impl BlockSource for StubSource {
        fn tip(&self) -> anyhow::Result<Option<u32>> {
            Ok(Some(840_000))
        }

        fn block_info(&self, height: u32) -> anyhow::Result<Option<BlockInfo>> {
            Ok(Some(BlockInfo {
                height,
                hash: "00".repeat(32),
                time: 1_700_000_000,
            }))
        }

        fn inscription_records(&self, _height: u32) -> anyhow::Result<Vec<InscriptionRecord>> {
            Ok(Vec::new())
        }

        fn block_view(&self, _height: u32) -> anyhow::Result<Option<BlockView>> {
            Ok(None)
        }
    }

    #[test]
    fn block_source_is_object_safe() {
        let source: Box<dyn BlockSource> = Box::new(StubSource);
        assert_eq!(source.tip().unwrap(), Some(840_000));
        assert_eq!(source.block_info(7).unwrap().unwrap().height, 7);
        assert!(source.inscription_records(7).unwrap().is_empty());
    }
}
