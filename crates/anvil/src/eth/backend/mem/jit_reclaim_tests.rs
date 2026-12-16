//! In-process Anvil unit tests and benchmarks for Myelin JIT multi-block parity,
//! `on_block_end` adaptive cache reclaim, and sustained throughput / slab residency.

use super::Backend;
use crate::{
    NodeConfig,
    eth::{fees::FeeDetails, pool::transactions::PoolTransaction},
};
use alloy_consensus::TxLegacy;
use alloy_network::ReceiptResponse;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256};
use alloy_rpc_types::{TransactionRequest, state::EvmOverrides};
use alloy_serde::WithOtherFields;
use anvil_core::eth::transaction::PendingTransaction;
use foundry_config::{JitCompilePolicy, JitCompileUnit, JitConfig};
use foundry_evm_core::jit::SharedJitRunner;
use foundry_primitives::{FoundryNetwork, FoundryTypedTx};
use std::{sync::Arc, time::Instant};

/// Builds a distinct compute-heavy EVM contract keyed by `variant_id`.
///
/// Calldata layout: 32-byte `n` (loop iterations).
/// Behavior:
/// 1. Executes `extra_mix_rounds` distinct arithmetic stages (producing unique native code per
///    `variant_id` so tight slab caches fill and trigger generational reclaim).
/// 2. Runs a hot loop `sum_{i=0..n} ((i * (3 + (variant_id & 7))) + seed)`.
/// 3. Stores `acc` into storage slot 0 (if `write_storage`) and returns `acc`.
fn build_compute_contract(variant_id: u32, extra_mix_rounds: usize, write_storage: bool) -> Bytes {
    let mut code = Vec::with_capacity(512 + extra_mix_rounds * 16);
    let mul_k = 3u8 + ((variant_id & 7) as u8);
    let seed = (variant_id.wrapping_mul(2654435761) | 1) as u64;

    // Initial seed on stack: [acc = seed]
    let seed_bytes = seed.to_be_bytes();
    code.push(0x67); // PUSH8
    code.extend_from_slice(&seed_bytes);

    // Distinct arithmetic mixing stages so each contract has a unique CFG/code footprint.
    for round in 0..extra_mix_rounds {
        let c = ((variant_id as u64).wrapping_mul(31).wrapping_add(round as u64 * 17) | 1) & 0xffff;
        code.push(0x61); // PUSH2 c
        code.extend_from_slice(&(c as u16).to_be_bytes());
        code.push(0x01); // ADD
        code.push(0x80); // DUP1
        code.push(0x60);
        code.push(((round & 3) as u8) + 1);
        code.push(0x1c); // SHR
        code.push(0x18); // XOR
    }

    // Stack: [acc, i=0, n=calldataload(0)]
    code.extend_from_slice(&[0x5f, 0x5f, 0x35]);
    let loop_head = code.len();
    // JUMPDEST; DUP1 (n); DUP3 (i); LT; ISZERO; PUSH2 loop_end; JUMPI
    code.extend_from_slice(&[0x5b, 0x80, 0x82, 0x10, 0x15, 0x61]);
    let loop_end_patch = code.len();
    code.extend_from_slice(&[0x00, 0x00, 0x57]);
    // acc += i * mul_k + 1; i += 1; JUMP loop_head
    code.extend_from_slice(&[
        0x81, // DUP2 -> i
        0x60, mul_k, 0x02, // * mul_k
        0x60, 0x01, 0x01, // + 1
        0x83, 0x01, // + acc
        0x92, 0x50, // SWAP3; POP
        0x90, // SWAP1
        0x60, 0x01, 0x01, // i + 1
        0x90, // SWAP1
        0x61,
    ]);
    code.extend_from_slice(&(loop_head as u16).to_be_bytes());
    code.push(0x56); // JUMP
    let loop_end = code.len();
    code[loop_end_patch..loop_end_patch + 2].copy_from_slice(&(loop_end as u16).to_be_bytes());
    // JUMPDEST; POP (n); POP (i) -> [acc]
    code.extend_from_slice(&[0x5b, 0x50, 0x50]);

    if write_storage {
        // DUP1; PUSH0; SSTORE
        code.extend_from_slice(&[0x80, 0x5f, 0x55]);
    }
    // PUSH0; MSTORE; PUSH1 32; PUSH0; RETURN
    code.extend_from_slice(&[0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
    code.into()
}

async fn setup_in_process_backend(jit: Option<JitConfig>) -> (Backend<FoundryNetwork>, Address) {
    let mut cfg = NodeConfig::test().with_jit(jit.unwrap_or_default());
    let sender = cfg.genesis_accounts.first().expect("genesis account").address();
    let (backend, _) = cfg.setup::<FoundryNetwork>().await.expect("setup anvil backend");
    backend.auto_impersonate_account(true);
    (backend, sender)
}

async fn make_pool_tx(
    backend: &Backend<FoundryNetwork>,
    sender: Address,
    nonce: u64,
    to: Address,
    input: Bytes,
) -> Arc<PoolTransaction<foundry_primitives::FoundryTxEnvelope>> {
    let gas_price = backend.fees().raw_gas_price();
    let tx = FoundryTypedTx::Legacy(TxLegacy {
        chain_id: Some(backend.chain_id().to::<u64>()),
        nonce,
        gas_price,
        gas_limit: 5_000_000,
        to: TxKind::Call(to),
        value: U256::ZERO,
        input,
    });
    let env = backend.impersonated_transaction(tx, sender).await.expect("impersonate tx");
    let pending = PendingTransaction::with_impersonated(env, sender);
    Arc::new(PoolTransaction::new(pending))
}

fn make_call_req(
    sender: Address,
    to: Address,
    input: Bytes,
) -> WithOtherFields<TransactionRequest> {
    let mut req = TransactionRequest::default();
    req.from = Some(sender);
    req.to = Some(TxKind::Call(to));
    req.input = input.into();
    req.gas = Some(5_000_000);
    WithOtherFields::new(req)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anvil_jit_multiblock_parity_and_adaptive_reclaim() {
    if !SharedJitRunner::is_supported() {
        return;
    }

    // Deploy 96 distinct medium-sized compute contracts so compiling them under a tight 1 MiB slab
    // cap crosses the 85% high watermark and exercises real generational `on_block_end` reclaim.
    let num_contracts: usize = 96;
    let blocks_to_mine: usize = 24; // 4 distinct contracts per block, each invoked 3 times => 12 tx/blk
    let loop_iters = 250u64;
    let calldata = Bytes::from(U256::from(loop_iters).to_be_bytes_vec());

    let contracts: Vec<(Address, Bytes)> = (0..num_contracts)
        .map(|idx| {
            let mut raw = [0u8; 20];
            raw[0] = 0x99;
            raw[16..20].copy_from_slice(&(idx as u32 + 1).to_be_bytes());
            let addr = Address::from(raw);
            // 180 mixing stages (~1.8 KiB EVM -> ~16-24 KiB native code per contract).
            let code = build_compute_contract(idx as u32 + 1, 180, true);
            (addr, code)
        })
        .collect();

    // 1. Run baseline interpreter Anvil backend.
    let (interp_backend, interp_sender) = setup_in_process_backend(None).await;
    for (addr, code) in &contracts {
        interp_backend.set_code(*addr, code.clone()).await.unwrap();
    }

    let mut interp_receipts: Vec<(bool, u64)> = Vec::new();
    let mut interp_storage: Vec<B256> = Vec::new();
    let mut interp_calls: Vec<(Bytes, u128)> = Vec::new();
    let mut nonce = 0u64;

    for blk in 0..blocks_to_mine {
        let mut txs = Vec::with_capacity(12);
        for offset in 0..4 {
            let (addr, _) = &contracts[blk * 4 + offset];
            // 3 calls per contract so Adaptive policies cross hot_threshold=2 and execute natively.
            for _ in 0..3 {
                txs.push(
                    make_pool_tx(&interp_backend, interp_sender, nonce, *addr, calldata.clone())
                        .await,
                );
                nonce += 1;
            }
        }
        let outcome = interp_backend.mine_block(txs).await.unwrap();
        assert_eq!(outcome.included.len(), 12);
        assert!(outcome.invalid.is_empty());
        for tx in &outcome.included {
            let receipt = interp_backend
                .transaction_receipt(B256::from(*tx.hash()))
                .await
                .unwrap()
                .expect("mined receipt");
            interp_receipts.push((receipt.status(), receipt.gas_used()));
        }
        let (call_addr, _) = &contracts[blk * 4];
        let call_out = interp_backend
            .call(
                make_call_req(interp_sender, *call_addr, calldata.clone()),
                FeeDetails::zero(),
                None,
                EvmOverrides::default(),
            )
            .await
            .unwrap();
        interp_calls.push((call_out.output, call_out.gas_used));
    }
    for (addr, _) in &contracts {
        let val = interp_backend.storage_at(*addr, U256::ZERO, None).await.unwrap();
        interp_storage.push(val);
    }

    // 2. Run JIT Anvil backends across both Adaptive compile units under tight 1 MiB cache cap.
    for unit in [JitCompileUnit::Contract, JitCompileUnit::Function] {
        let jit_cfg = JitConfig {
            enabled: true,
            unit,
            policy: JitCompilePolicy::Adaptive,
            cache_mb: Some(1),
        };
        let (jit_backend, jit_sender) = setup_in_process_backend(Some(jit_cfg)).await;
        for (addr, code) in &contracts {
            jit_backend.set_code(*addr, code.clone()).await.unwrap();
        }

        let mut jit_nonce = 0u64;
        let mut receipt_idx = 0usize;
        let mut peak_resident_bytes = 0usize;

        for blk in 0..blocks_to_mine {
            let mut txs = Vec::with_capacity(12);
            for offset in 0..4 {
                let (addr, _) = &contracts[blk * 4 + offset];
                for _ in 0..3 {
                    txs.push(
                        make_pool_tx(&jit_backend, jit_sender, jit_nonce, *addr, calldata.clone())
                            .await,
                    );
                    jit_nonce += 1;
                }
            }
            let outcome = jit_backend.mine_block(txs).await.unwrap();
            assert_eq!(outcome.included.len(), 12);
            assert!(outcome.invalid.is_empty());
            for tx in &outcome.included {
                let receipt = jit_backend
                    .transaction_receipt(B256::from(*tx.hash()))
                    .await
                    .unwrap()
                    .expect("mined receipt");
                assert_eq!(
                    (receipt.status(), receipt.gas_used()),
                    interp_receipts[receipt_idx],
                    "Anvil receipt/gas mismatch for unit={unit:?} tx #{receipt_idx}"
                );
                receipt_idx += 1;
            }
            let (call_addr, _) = &contracts[blk * 4];
            let call_out = jit_backend
                .call(
                    make_call_req(jit_sender, *call_addr, calldata.clone()),
                    FeeDetails::zero(),
                    None,
                    EvmOverrides::default(),
                )
                .await
                .unwrap();
            assert_eq!(
                (call_out.output, call_out.gas_used),
                interp_calls[blk],
                "Anvil eth_call mismatch for unit={unit:?} blk {blk}"
            );
            let st = jit_backend.jit_runner().unwrap().stats();
            peak_resident_bytes = peak_resident_bytes.max(st.resident_slab_bytes);
        }

        for (idx, (addr, _)) in contracts.iter().enumerate() {
            let val = jit_backend.storage_at(*addr, U256::ZERO, None).await.unwrap();
            assert_eq!(
                val, interp_storage[idx],
                "Anvil final storage mismatch for unit={unit:?} contract #{idx}"
            );
        }

        let stats = jit_backend.jit_runner().unwrap().stats();
        assert!(
            stats.frames_executed_native > 0,
            "expected native execution on Anvil ({unit:?}), got {stats:?}"
        );
        assert!(
            stats.block_ends >= blocks_to_mine as u64,
            "expected on_block_end called for every mined block ({unit:?}), got {stats:?}"
        );
        assert!(
            stats.reclaim_evicted > 0 || stats.reclaim_rotations > 0,
            "expected real adaptive reclaim under 1 MiB slab cap ({unit:?}), got {stats:?}"
        );
        // Tight 1 MiB cap: resident slab bytes must stay strictly bounded by 1 MiB.
        assert!(
            peak_resident_bytes <= 1024 * 1024,
            "resident slab exceeded 1 MiB cap ({unit:?}): peak={peak_resident_bytes}, stats={stats:?}"
        );
    }
}

/// Quiet-CPU release benchmark comparing Anvil default interpreter vs Myelin JIT across sustained
/// multi-block transaction mining, repeated `eth_call` latency, and tight-cap slab residency.
///
/// Run with:
/// `taskpolicy -t 0 -l 0 cargo test --offline --release -p anvil --lib bench_anvil_sustained_throughput -- --ignored --nocapture`
#[ignore = "benchmark"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bench_anvil_sustained_throughput() {
    let working_set = 16usize;
    let blocks = 32usize;
    let txs_per_block = 16usize;
    let eth_calls_total = 256usize;
    let loop_iters = 4_000u64;
    let calldata = Bytes::from(U256::from(loop_iters).to_be_bytes_vec());

    let contracts: Vec<(Address, Bytes)> = (0..working_set)
        .map(|idx| {
            let mut raw = [0u8; 20];
            raw[0] = 0xb0;
            raw[16..20].copy_from_slice(&(idx as u32 + 1).to_be_bytes());
            let addr = Address::from(raw);
            let code = build_compute_contract(idx as u32 + 1, 24, true);
            (addr, code)
        })
        .collect();

    let modes: Vec<(&str, Option<JitConfig>)> = vec![
        ("interp", None),
        (
            "function+adaptive",
            Some(JitConfig {
                enabled: true,
                unit: JitCompileUnit::Function,
                policy: JitCompilePolicy::Adaptive,
                cache_mb: Some(128),
            }),
        ),
        (
            "contract+adaptive",
            Some(JitConfig {
                enabled: true,
                unit: JitCompileUnit::Contract,
                policy: JitCompilePolicy::Adaptive,
                cache_mb: Some(128),
            }),
        ),
        (
            "contract+immediate",
            Some(JitConfig {
                enabled: true,
                unit: JitCompileUnit::Contract,
                policy: JitCompilePolicy::Immediate,
                cache_mb: Some(128),
            }),
        ),
    ];

    println!("=== Anvil Sustained Multi-Block Throughput Benchmark ===");
    println!(
        "workload: {working_set} contracts, {blocks} blocks x {txs_per_block} tx/blk ({} txs), {eth_calls_total} eth_calls, {loop_iters} loop iters/call",
        blocks * txs_per_block
    );

    let mut baseline_mine_ms = 0.0f64;
    let mut baseline_call_ms = 0.0f64;
    let mut expected_outputs: Vec<Bytes> = Vec::new();

    for (label, jit_cfg) in modes {
        let (backend, sender) = setup_in_process_backend(jit_cfg).await;
        for (addr, code) in &contracts {
            backend.set_code(*addr, code.clone()).await.unwrap();
        }

        // Pre-build all block tx vectors so tx creation/impersonation isn't billed to mining time.
        let mut block_txs = Vec::with_capacity(blocks);
        let mut nonce = 0u64;
        for blk in 0..blocks {
            let mut txs = Vec::with_capacity(txs_per_block);
            for slot in 0..txs_per_block {
                let (addr, _) = &contracts[(blk * txs_per_block + slot) % working_set];
                txs.push(make_pool_tx(&backend, sender, nonce, *addr, calldata.clone()).await);
                nonce += 1;
            }
            block_txs.push(txs);
        }

        let mine_start = Instant::now();
        let mut block_latencies_us = Vec::with_capacity(blocks);
        for txs in block_txs {
            let t0 = Instant::now();
            let outcome = backend.mine_block(txs).await.unwrap();
            assert_eq!(outcome.included.len(), txs_per_block);
            block_latencies_us.push(t0.elapsed().as_secs_f64() * 1e6);
        }
        let mine_ms = mine_start.elapsed().as_secs_f64() * 1e3;

        let call_start = Instant::now();
        let mut call_latencies_us = Vec::with_capacity(eth_calls_total);
        for i in 0..eth_calls_total {
            let (addr, _) = &contracts[i % working_set];
            let t0 = Instant::now();
            let out = backend
                .call(
                    make_call_req(sender, *addr, calldata.clone()),
                    FeeDetails::zero(),
                    None,
                    EvmOverrides::default(),
                )
                .await
                .unwrap();
            call_latencies_us.push(t0.elapsed().as_secs_f64() * 1e6);
            if label == "interp" {
                expected_outputs.push(out.output);
            } else {
                assert_eq!(out.output, expected_outputs[i], "eth_call output mismatch in {label}");
            }
        }
        let call_ms = call_start.elapsed().as_secs_f64() * 1e3;

        block_latencies_us.sort_by(|a, b| a.total_cmp(b));
        call_latencies_us.sort_by(|a, b| a.total_cmp(b));
        let blk_p50 = block_latencies_us[block_latencies_us.len() / 2] / 1e3;
        let blk_p95 = block_latencies_us[(block_latencies_us.len() * 95) / 100] / 1e3;
        let call_p50 = call_latencies_us[call_latencies_us.len() / 2];
        let call_p95 = call_latencies_us[(call_latencies_us.len() * 95) / 100];
        let txs_sec = (blocks * txs_per_block) as f64 / (mine_ms / 1e3);
        let calls_sec = eth_calls_total as f64 / (call_ms / 1e3);

        if label == "interp" {
            baseline_mine_ms = mine_ms;
            baseline_call_ms = call_ms;
        }
        let mine_speedup = baseline_mine_ms / mine_ms;
        let call_speedup = baseline_call_ms / call_ms;

        if let Some(jit) = backend.jit_runner() {
            let st = jit.stats();
            println!(
                "{label:20} | mine={mine_ms:7.2}ms ({txs_sec:7.1} tx/s, {mine_speedup:5.2}x, blk p50={blk_p50:.2}ms p95={blk_p95:.2}ms) | eth_call={call_ms:7.2}ms ({calls_sec:8.1} call/s, {call_speedup:5.2}x, p50={call_p50:.1}us p95={call_p95:.1}us) | native={}/{} hits={} compiled={} slab={}KiB block_ends={} evict={} rot={}",
                st.frames_executed_native,
                st.frames_seen,
                st.frames_cache_hits,
                st.frames_compiled,
                st.resident_slab_bytes / 1024,
                st.block_ends,
                st.reclaim_evicted,
                st.reclaim_rotations,
            );
        } else {
            println!(
                "{label:20} | mine={mine_ms:7.2}ms ({txs_sec:7.1} tx/s,  1.00x, blk p50={blk_p50:.2}ms p95={blk_p95:.2}ms) | eth_call={call_ms:7.2}ms ({calls_sec:8.1} call/s,  1.00x, p50={call_p50:.1}us p95={call_p95:.1}us) | interpreter baseline"
            );
        }
    }

    // Tight-cap residency stress test: 160 distinct contracts across 40 mined blocks under 1 MiB cap.
    println!("=== Anvil Tight-Cap (1 MiB) Reclaim & Residency Stress ===");
    let stress_contracts: Vec<(Address, Bytes)> = (0..160)
        .map(|idx| {
            let mut raw = [0u8; 20];
            raw[0] = 0xc0;
            raw[16..20].copy_from_slice(&(idx as u32 + 1).to_be_bytes());
            (Address::from(raw), build_compute_contract(idx as u32 + 1, 180, true))
        })
        .collect();
    let stress_calldata = Bytes::from(U256::from(300u64).to_be_bytes_vec());
    for (label, unit) in [
        ("function+adaptive@1MiB", JitCompileUnit::Function),
        ("contract+adaptive@1MiB", JitCompileUnit::Contract),
    ] {
        let jit_cfg = JitConfig {
            enabled: true,
            unit,
            policy: JitCompilePolicy::Adaptive,
            cache_mb: Some(1),
        };
        let (backend, sender) = setup_in_process_backend(Some(jit_cfg)).await;
        for (addr, code) in &stress_contracts {
            backend.set_code(*addr, code.clone()).await.unwrap();
        }
        let mut nonce = 0u64;
        let mut peak_slab = 0usize;
        let t0 = Instant::now();
        for blk in 0..40 {
            let mut txs = Vec::with_capacity(12);
            for offset in 0..4 {
                let (addr, _) = &stress_contracts[blk * 4 + offset];
                for _ in 0..3 {
                    txs.push(
                        make_pool_tx(&backend, sender, nonce, *addr, stress_calldata.clone()).await,
                    );
                    nonce += 1;
                }
            }
            let outcome = backend.mine_block(txs).await.unwrap();
            assert_eq!(outcome.included.len(), 12);
            peak_slab = peak_slab.max(backend.jit_runner().unwrap().stats().resident_slab_bytes);
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
        let st = backend.jit_runner().unwrap().stats();
        println!(
            "{label:24} | 40 blks / 480 txs / 160 distinct contracts in {elapsed_ms:.2}ms | native={}/{} compiled={} peak_slab={}KiB final_slab={}KiB block_ends={} evict={} rot={}",
            st.frames_executed_native,
            st.frames_seen,
            st.frames_compiled,
            peak_slab / 1024,
            st.resident_slab_bytes / 1024,
            st.block_ends,
            st.reclaim_evicted,
            st.reclaim_rotations,
        );
        assert!(peak_slab <= 1024 * 1024, "peak slab exceeded 1 MiB: {peak_slab}");
        assert!(st.reclaim_evicted > 0 || st.reclaim_rotations > 0);
    }
}
