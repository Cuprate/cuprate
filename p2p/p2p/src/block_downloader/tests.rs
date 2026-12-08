use std::{
    collections::VecDeque,
    fmt::{Debug, Formatter},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use futures::{FutureExt, StreamExt};
use indexmap::IndexMap;
use monero_oxide::{
    block::{Block, BlockHeader},
    transaction::{Input, Timelock, Transaction, TransactionPrefix},
};
use proptest::{collection::vec, prelude::*};
use tokio::{sync::mpsc, time::timeout};
use tower::{buffer::Buffer, service_fn, Service, ServiceExt};

use cuprate_fixed_bytes::ByteArrayVec;
use cuprate_p2p_core::{
    client::{mock_client, Client, InternalPeerID, PeerInformation},
    ClearNet, ConnectionDirection, PeerRequest, PeerResponse, ProtocolRequest, ProtocolResponse,
};
use cuprate_pruning::PruningSeed;
use cuprate_types::{BlockCompleteEntry, TransactionBlobs};
use cuprate_wire::{
    common::PeerSupportFlags,
    protocol::{ChainResponse, GetObjectsResponse},
    BasicNodeData, CoreSyncData,
};

use crate::{
    block_downloader::{
        download_blocks, BlockDownloaderConfig, BlockDownloaderHandle, ChainSvcRequest,
        ChainSvcResponse,
    },
    peer_set::PeerSet,
};

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 4,
        max_shrink_iters: 10,
        timeout: 60 * 1000,
        .. ProptestConfig::default()
    })]

    #[test]
    fn test_block_downloader(blockchain in dummy_blockchain_strategy(), peers in 1_usize..128) {
        let blockchain = Arc::new(blockchain);

        let tokio_pool = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();

        tokio_pool.block_on(async move {
            timeout(Duration::from_secs(600), async move {
                let (new_connection_tx, new_connection_rx) = mpsc::channel(peers);

                let peer_set = PeerSet::new(new_connection_rx);

                for _ in 0..peers {
                    let client = mock_block_downloader_client(Arc::clone(&blockchain));

                    new_connection_tx.try_send(client).unwrap();
                }

                let BlockDownloaderHandle { stream, task: _task } = download_blocks(
                    Buffer::new(peer_set, 10).boxed_clone(),
                    OurChainSvc {
                        genesis: *blockchain.blocks.first().unwrap().0
                    },
                    BlockDownloaderConfig {
                        buffer_bytes: 1_000,
                        in_progress_queue_bytes: 10_000,
                        check_client_pool_interval: Duration::from_secs(5),
                        target_batch_bytes: 5_000,
                        initial_batch_len: 1,
                    },
                );

                let blocks = stream.map(|blocks| blocks.blocks).concat().await;

                assert_eq!(blocks.len() + 1, blockchain.blocks.len());

                for (i, (block, txs)) in blocks.into_iter().enumerate() {
                    let expected = blockchain.blocks.get_index(i + 1).unwrap().1;
                    let txs = txs.into_iter().map(cuprate_types::Transaction::into_inner);
                    assert_eq!(&(block.into_inner(), txs.collect::<Vec<_>>()), expected);
                }
            }).await
        }).unwrap();
    }
}

#[tokio::test]
async fn initial_search_rechecks_work_when_all_blocks_are_known() {
    let block = cuprate_test_utils::data::BLOCK_V16_TX0.block.clone().into_inner();
    let genesis = block.header.previous;
    let mut blocks = IndexMap::from([(genesis, (block.clone(), vec![]))]);
    let known_chain = Arc::new(MockBlockchain {
        blocks: blocks.clone(),
    });
    blocks.insert(block.hash(), (block, vec![]));
    let longer_chain = Arc::new(MockBlockchain { blocks });

    for (current_work, should_disconnect) in [(1, true), (u128::MAX, false)] {
        let peer = mock_block_downloader_client(Arc::clone(&known_chain));
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(peer.clone()).unwrap();
        let mut peers = Buffer::new(PeerSet::new(rx), 10).boxed_clone();

        let chain = OurChainSvc { genesis }.map_response(move |response| match response {
            ChainSvcResponse::FindFirstUnknown(_) => ChainSvcResponse::FindFirstUnknown(None),
            ChainSvcResponse::CumulativeDifficulty(_) => {
                ChainSvcResponse::CumulativeDifficulty(current_work)
            }
            ChainSvcResponse::CompactHistory { .. } | ChainSvcResponse::ValidateEntries { .. } => {
                response
            }
        });
        assert!(matches!(
            super::request_chain::initial_chain_search(&mut peers, chain).await,
            Err(super::BlockDownloadError::FailedToFindAChainToFollow)
        ));
        assert_eq!(peer.info.handle.is_closed(), should_disconnect);

        if should_disconnect {
            tx.try_send(mock_block_downloader_client(Arc::clone(&longer_chain)))
                .unwrap();
            assert_eq!(
                super::request_chain::initial_chain_search(&mut peers, OurChainSvc { genesis })
                    .await
                    .unwrap()
                    .top_height(),
                2
            );
        }
    }
}

prop_compose! {
    /// Returns a strategy to generate a [`Transaction`] that is valid for the block downloader.
    fn dummy_transaction_strategy(height: usize)
        (
            extra in vec(any::<u8>(), 0..1_000),
            timelock in 1_usize..50_000_000,
        )
    -> Transaction {
        Transaction::V1 {
            prefix: TransactionPrefix {
                additional_timelock: Timelock::Block(timelock),
                inputs: vec![Input::Gen(height)],
                outputs: vec![],
                extra,
            },
            signatures: vec![],
        }
    }
}

prop_compose! {
    /// Returns a strategy to generate a [`Block`] that is valid for the block downloader.
    fn dummy_block_strategy(
            height: usize,
            previous: [u8; 32],
        )
        (
            miner_transaction in dummy_transaction_strategy(height),
            txs in vec(dummy_transaction_strategy(height), 0..25)
        )
    -> (Block, Vec<Transaction>) {
       (
           Block::new(
                 BlockHeader {
                    hardfork_version: 0,
                    hardfork_signal: 0,
                    timestamp: 0,
                    previous,
                    nonce: 0,
                },
                miner_transaction,
                 txs.iter().map(Transaction::hash).collect(),
           ).unwrap(),
           txs
       )
    }
}

/// A mock blockchain.
struct MockBlockchain {
    blocks: IndexMap<[u8; 32], (Block, Vec<Transaction>)>,
}

impl Debug for MockBlockchain {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("MockBlockchain")
    }
}

prop_compose! {
    /// Returns a strategy to generate a [`MockBlockchain`].
    fn dummy_blockchain_strategy()(
        blocks in vec(dummy_block_strategy(0, [0; 32]), 1..50_000),
    ) -> MockBlockchain {
        let mut blockchain = IndexMap::new();

        for (height, mut block) in  blocks.into_iter().enumerate() {
            if let Some(last) = blockchain.last() {
                block.0.header.previous = *last.0;
                let mut miner_transactions = block.0.miner_transaction().clone();
                miner_transactions.prefix_mut().inputs = vec![Input::Gen(height)];
                block.0 = Block::new(block.0.header, miner_transactions, block.0.transactions ).unwrap();
            }

            blockchain.insert(block.0.hash(), block);
        }

        MockBlockchain {
            blocks: blockchain
        }
    }
}

fn mock_block_downloader_client(blockchain: Arc<MockBlockchain>) -> Client<ClearNet> {
    let (connection_guard, connection_handle) =
        cuprate_p2p_core::handles::HandleBuilder::new().build();

    let request_handler = service_fn(move |req: PeerRequest| {
        let bc = Arc::clone(&blockchain);

        async move {
            match req {
                PeerRequest::Protocol(ProtocolRequest::GetChain(chain_req)) => {
                    let mut i = 0;
                    while !bc.blocks.contains_key(&chain_req.block_ids[i]) {
                        i += 1;

                        if i == chain_req.block_ids.len() {
                            i -= 1;
                            break;
                        }
                    }

                    let block_index = bc.blocks.get_index_of(&chain_req.block_ids[i]).unwrap();

                    let block_ids = bc
                        .blocks
                        .get_range(block_index..)
                        .unwrap()
                        .iter()
                        .map(|(id, _)| *id)
                        .take(200)
                        .collect::<Vec<_>>();

                    Ok(PeerResponse::Protocol(ProtocolResponse::GetChain(
                        ChainResponse {
                            start_height: 0,
                            total_height: 0,
                            cumulative_difficulty_low64: 1,
                            cumulative_difficulty_top64: 0,
                            m_block_ids: block_ids.into(),
                            m_block_weights: vec![],
                            first_block: Default::default(),
                        },
                    )))
                }

                PeerRequest::Protocol(ProtocolRequest::GetObjects(obj)) => {
                    let mut res = Vec::with_capacity(obj.blocks.len());

                    for i in 0..obj.blocks.len() {
                        let block = bc.blocks.get(&obj.blocks[i]).unwrap();

                        let block_entry = BlockCompleteEntry {
                            pruned: false,
                            block: block.0.serialize().into(),
                            txs: TransactionBlobs::Normal(
                                block
                                    .1
                                    .iter()
                                    .map(Transaction::serialize)
                                    .map(Into::into)
                                    .collect(),
                            ),
                            block_weight: 0,
                        };

                        res.push(block_entry);
                    }

                    Ok(PeerResponse::Protocol(ProtocolResponse::GetObjects(
                        GetObjectsResponse {
                            blocks: res,
                            missed_ids: ByteArrayVec::from([]),
                            current_blockchain_height: 0,
                        },
                    )))
                }
                PeerRequest::Admin(_) | PeerRequest::Protocol(_) => panic!(),
            }
        }
        .boxed()
    });

    let info = PeerInformation {
        id: InternalPeerID::Unknown(rand::random()),
        basic_node_data: BasicNodeData {
            my_port: 0,
            network_id: [0; 16],
            peer_id: 0,
            support_flags: PeerSupportFlags::FLUFFY_BLOCKS,
            rpc_port: 0,
            rpc_credits_per_hash: 0,
        },
        handle: connection_handle,
        direction: ConnectionDirection::Inbound,
        pruning_seed: PruningSeed::NotPruned,
        core_sync_data: Arc::new(Mutex::new(CoreSyncData {
            cumulative_difficulty: u64::MAX,
            cumulative_difficulty_top64: u64::MAX,
            current_height: 0,
            pruning_seed: 0,
            top_id: [0; 32],
            top_version: 0,
        })),
    };

    mock_client(info, connection_guard, request_handler)
}

struct OurChainSvc {
    genesis: [u8; 32],
}

impl Service<ChainSvcRequest<ClearNet>> for OurChainSvc {
    type Response = ChainSvcResponse<ClearNet>;
    type Error = tower::BoxError;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: ChainSvcRequest<ClearNet>) -> Self::Future {
        let genesis = self.genesis;

        async move {
            Ok(match req {
                ChainSvcRequest::CompactHistory => ChainSvcResponse::CompactHistory {
                    block_ids: vec![genesis],
                    cumulative_difficulty: 1,
                },
                ChainSvcRequest::FindFirstUnknown(_) => {
                    ChainSvcResponse::FindFirstUnknown(Some((1, 1)))
                }
                ChainSvcRequest::CumulativeDifficulty => ChainSvcResponse::CumulativeDifficulty(1),
                ChainSvcRequest::ValidateEntries(valid, _) => ChainSvcResponse::ValidateEntries {
                    valid,
                    unknown: VecDeque::new(),
                },
            })
        }
        .boxed()
    }
}
