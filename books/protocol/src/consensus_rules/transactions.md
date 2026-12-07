# Transaction Rules

## Introduction

This chapter does not include miner, coinbase, transactions as they are handled elsewhere, the rules for them are under [blocks](blocks.md)

## Index

1. [Miscellaneous Rules](#miscellaneous-rules)
2. [Input Rules](./transactions/inputs.md)
3. [Output Rules](./transactions/outputs.md)
4. [Unlock Time](./transactions/unlock_time.md)
5. [Ring Signatures](./transactions/ring_signatures.md)
6. [RingCT](./transactions/ring_ct.md)

## Miscellaneous Rules

### Version

Version 0 is never allowed[^tx-v0].

The max transaction version is 1 up to hard fork 4 then the max is 2[^max-tx-version].

The minimum tx version is 1 up until version 6 then if the [number of un-mixable inputs](./transactions/inputs.md#mixable-and-un-mixable-inputs)
is 0 the minimum is 2 otherwise 1[^min-tx-version] so a version 1 transaction is allowed if the amount
it's spending does not have enough outputs with the same amount to mix with.

### Transaction Size

The size of the `transaction blob` must not be bigger than 1 million bytes[^tx-size-limit].

From v8, the transaction's _weight_ must not be bigger than half of the [block penalty free zone](./blocks/weights.md#penalty-free-zone) minus 600[^tx-weight_limit].

#### Calculating Transaction Weight

Start with the size in bytes of the full serialized transaction. This is its weight unless it uses Bulletproofs or Bulletproofs+, in which case add the clawback calculated below.[^bp-tx-weight]

Let \\(P\\) be the smallest power of two greater than or equal to the number of outputs. If \\(P \le 2\\), the clawback is zero.

Otherwise, each of the proof vectors \\(L\\) and \\(R\\) has \\(r = 6 + \log_2(P)\\) elements. Let \\(f = 9\\) for Bulletproofs and \\(f = 6\\) for Bulletproofs+. Both sizes below are in bytes.

- The baseline per output is half the size of a two-output proof, \\(B = 32(f + 2 \times 7) / 2\\).
- The proof size used for the clawback is \\(S = 32(f + 2r)\\).

Add \\(\left\lfloor 4(BP - S) / 5 \right\rfloor\\) to the transaction size.[^clawback]

For example, a Bulletproofs+ transaction with three outputs has \\(P = 4\\) and \\(r = 8\\). With \\(B = 320\\) and \\(S = 704\\), the clawback adds 460 to the transaction weight.

---

[^tx-v0]: <https://github.com/monero-project/monero/blob/eac1b86bb2818ac552457380c9dd421fb8935e5b/src/cryptonote_core/tx_pool.cpp#L152>

[^max-tx-version]: <https://github.com/monero-project/monero/blob/eac1b86bb2818ac552457380c9dd421fb8935e5b/src/cryptonote_core/blockchain.cpp#L3418>

[^min-tx-version]: <https://github.com/monero-project/monero/blob/eac1b86bb2818ac552457380c9dd421fb8935e5b/src/cryptonote_core/blockchain.cpp#L3425>

[^tx-size-limit]: <https://github.com/monero-project/monero/blob/eac1b86bb2818ac552457380c9dd421fb8935e5b/src/cryptonote_core/cryptonote_core.cpp#L791>
    and <https://github.com/monero-project/monero/blob/eac1b86bb2818ac552457380c9dd421fb8935e5b/src/cryptonote_basic/cryptonote_basic_impl.cpp#L78>

[^tx-weight_limit]: <https://github.com/monero-project/monero/blob/eac1b86bb2818ac552457380c9dd421fb8935e5b/src/cryptonote_core/tx_pool.cpp#L117> && <https://github.com/monero-project/monero/blob/eac1b86bb2818ac552457380c9dd421fb8935e5b/src/cryptonote_core/tx_pool.cpp#L221>

[^bp-tx-weight]: <https://github.com/monero-project/monero/blob/ac02af92867590ca80b2779a7bbeafa99ff94dcb/src/cryptonote_basic/cryptonote_format_utils.cpp#L446-L457>

[^clawback]: <https://github.com/monero-project/monero/blob/ac02af92867590ca80b2779a7bbeafa99ff94dcb/src/cryptonote_basic/cryptonote_format_utils.cpp#L106-L123>
