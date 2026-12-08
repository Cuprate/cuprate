use std::ops::Range;

use strum::VariantArray;
use tower::ServiceExt;
use tracing::instrument;

use cuprate_consensus_rules::{HFVotes, HFsInfo, HardFork};
use cuprate_helper::{network::Network, time::current_unix_timestamp};
use cuprate_types::{
    blockchain::{BlockchainReadRequest, BlockchainResponse},
    rpc::HardForkInfo,
    Chain,
};

use crate::{ContextCacheError, Database};

/// The default amount of hard-fork votes to track to decide on activation of a hard-fork.
///
/// ref: <https://cuprate.github.io/monero-docs/consensus_rules/hardforks.html#accepting-a-fork>
const DEFAULT_WINDOW_SIZE: usize = 10080; // supermajority window check length - a week

/// Configuration for hard-forks.
///
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct HardForkConfig {
    /// Information about every hard-fork Monero has had.
    pub info: HFsInfo,
    /// The amount of votes we are taking into account to decide on a fork activation.
    pub window: usize,
    /// The network we are on.
    pub network: Network,
}

impl HardForkConfig {
    /// Config for main-net.
    pub const fn main_net() -> Self {
        Self {
            info: HFsInfo::main_net(),
            window: DEFAULT_WINDOW_SIZE,
            network: Network::Mainnet,
        }
    }

    /// Config for stage-net.
    pub const fn stage_net() -> Self {
        Self {
            info: HFsInfo::stage_net(),
            window: DEFAULT_WINDOW_SIZE,
            network: Network::Stagenet,
        }
    }

    /// Config for test-net.
    pub const fn test_net() -> Self {
        Self {
            info: HFsInfo::test_net(),
            window: DEFAULT_WINDOW_SIZE,
            network: Network::Testnet,
        }
    }

    /// Config for fake-chain (regtest).
    pub const fn fake_chain() -> Self {
        Self {
            info: HFsInfo::fake_chain(),
            window: DEFAULT_WINDOW_SIZE,
            network: Network::FakeChain,
        }
    }
}

/// A struct that keeps track of the current hard-fork and current votes.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HardForkState {
    /// The current active hard-fork.
    pub current_hardfork: HardFork,

    /// The hard-fork config.
    pub config: HardForkConfig,
    /// The votes in the current window.
    pub votes: HFVotes,

    /// The last block height accounted for.
    pub last_height: usize,
}

impl HardForkState {
    /// Initialize the [`HardForkState`] from the specified chain height.
    #[instrument(name = "init_hardfork_state", skip(config, database), level = "info")]
    pub async fn init_from_chain_height<D: Database + Clone>(
        chain_height: usize,
        config: HardForkConfig,
        mut database: D,
    ) -> Result<Self, ContextCacheError> {
        tracing::info!("Initializing hard-fork state this may take a while.");

        let block_start = chain_height.saturating_sub(config.window);

        let votes =
            get_votes_in_range(database.clone(), block_start..chain_height, config.window).await?;

        if chain_height > config.window {
            debug_assert_eq!(votes.total_votes(), config.window);
        }

        let BlockchainResponse::BlockExtendedHeader(ext_header) = database
            .ready()
            .await?
            .call(BlockchainReadRequest::BlockExtendedHeader(chain_height - 1))
            .await?
        else {
            panic!("Database sent incorrect response!");
        };

        let current_hardfork = ext_header.version;

        let mut hfs = Self {
            config,
            current_hardfork,
            votes,
            last_height: chain_height - 1,
        };

        hfs.check_set_new_hf();

        tracing::info!(
            "Initialized Hfs, current fork: {:?}, {}",
            hfs.current_hardfork,
            hfs.votes
        );

        Ok(hfs)
    }

    /// Pop some blocks from the top of the cache.
    ///
    /// The cache will be returned to the state it would have been in `numb_blocks` ago.
    ///
    /// # Invariant
    ///
    /// This _must_ only be used on a main-chain cache.
    pub async fn pop_blocks_main_chain<D: Database + Clone>(
        &mut self,
        numb_blocks: usize,
        database: D,
    ) -> Result<(), ContextCacheError> {
        let Some(retained_blocks) = self.votes.total_votes().checked_sub(numb_blocks) else {
            *self = Self::init_from_chain_height(
                self.last_height + 1 - numb_blocks,
                self.config,
                database,
            )
            .await?;

            return Ok(());
        };

        let current_chain_height = self.last_height + 1;

        let oldest_votes = get_votes_in_range(
            database.clone(),
            current_chain_height
                .saturating_sub(self.config.window)
                .saturating_sub(numb_blocks)
                ..current_chain_height
                    .saturating_sub(numb_blocks)
                    .saturating_sub(retained_blocks),
            numb_blocks,
        )
        .await?;
        let BlockchainResponse::BlockExtendedHeader(ext_header) = database
            .oneshot(BlockchainReadRequest::BlockExtendedHeader(
                self.last_height - numb_blocks,
            ))
            .await?
        else {
            panic!("Database sent incorrect response!");
        };

        self.votes.reverse_blocks(numb_blocks, oldest_votes);
        self.last_height -= numb_blocks;
        self.current_hardfork = ext_header.version;
        self.check_set_new_hf();

        Ok(())
    }

    /// Add a new block to the cache.
    pub fn new_block(&mut self, vote: HardFork, height: usize) {
        // We don't _need_ to take in `height` but it's for safety, so we don't silently lose track
        // of blocks.
        assert_eq!(self.last_height + 1, height);
        self.last_height += 1;

        tracing::debug!(
            "Accounting for new block's vote, height: {}, vote: {:?}",
            self.last_height,
            vote
        );

        // This function remove votes outside the window as well.
        self.votes.add_vote_for_hf(&vote);

        if height > self.config.window {
            debug_assert_eq!(self.votes.total_votes(), self.config.window);
        }

        self.check_set_new_hf();
    }

    /// Checks if the next hard-fork should be activated and activates it if it should.
    ///
    /// <https://cuprate.github.io/monero-docs/consensus_rules/hardforks.html#accepting-a-fork>
    fn check_set_new_hf(&mut self) {
        self.current_hardfork = self.votes.current_fork(
            &self.current_hardfork,
            self.last_height + 1,
            self.config.window,
            &self.config.info,
        );
    }

    /// Returns info on all hard-forks.
    pub fn hardfork_infos(&self) -> Vec<HardForkInfo> {
        let current = self.current_hardfork;
        // `voting` is the highest version blocks can vote for.
        // ref: <https://github.com/monero-project/monero/blob/cc73fe71162d564ffda8e549b79a350bca53c454/src/cryptonote_basic/hardfork.cpp#L421>
        let voting = HardFork::LATEST.as_u8();
        let state = u32::from(self.config.info.hard_fork_state(current_unix_timestamp()));
        let window = u32::try_from(self.votes.total_votes()).unwrap();

        let threshold = u32::try_from(
            (self.votes.total_votes() * self.config.info.info_for_hf(&current).threshold())
                .div_ceil(100),
        )
        .unwrap();

        HardFork::VARIANTS
            .iter()
            .map(|hf| {
                let info = self.config.info.info_for_hf(hf);
                HardForkInfo {
                    earliest_height: info.height() as u64,
                    enabled: current >= *hf,
                    state,
                    threshold,
                    version: hf.as_u8(),
                    votes: u32::try_from(self.votes.votes_for_hf(hf)).unwrap(),
                    voting,
                    window,
                }
            })
            .collect()
    }

    /// Returns the current hard-fork.
    pub const fn current_hardfork(&self) -> HardFork {
        self.current_hardfork
    }
}

/// Returns the block votes for blocks in the specified range.
#[instrument(name = "get_votes", skip(database))]
async fn get_votes_in_range<D: Database>(
    database: D,
    block_heights: Range<usize>,
    window_size: usize,
) -> Result<HFVotes, ContextCacheError> {
    let mut votes = HFVotes::new(window_size);

    let BlockchainResponse::BlockExtendedHeaderInRange(vote_list) = database
        .oneshot(BlockchainReadRequest::BlockExtendedHeaderInRange(
            block_heights,
            Chain::Main,
        ))
        .await?
    else {
        panic!("Database sent incorrect response!");
    };

    for hf_info in vote_list {
        votes.add_vote_for_hf(&HardFork::from_vote(hf_info.vote));
    }

    Ok(votes)
}
