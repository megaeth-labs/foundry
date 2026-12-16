//! Integration tests verifying native Myelin JIT execution inside Foundry's `Executor`,
//! `Backend`, `ExecutionLifecycle`, and `Cheatcodes` inspector stack.

use alloy_network::TransactionBuilder;
use alloy_primitives::{Address, Bytes, U256};
use alloy_rpc_types::TransactionRequest;
use alloy_sol_types::SolCall;
use evm2::bytecode::Bytecode;
use foundry_cheatcodes::CheatsConfig;
use foundry_config::{Config, JitCompilePolicy, JitCompileUnit, JitConfig};
use foundry_evm::{
    executors::{Executor, ExecutorBuilder},
    opts::EvmOpts,
};
use foundry_evm_core::{
    abi::Vm::warpCall,
    backend::Backend,
    constants::{CALLER, CHEATCODE_ADDRESS},
    evm::{EthEvmNetwork, EvmEnv, FoundryEvmFactory},
    jit::SharedJitRunner,
};
use foundry_evm_networks::NetworkConfigs;
use std::sync::Arc;

/// Builds a compute-loop contract that computes `sum_{i=0..n} (3*i + 1)`, calls
/// `vm.warp(warped_ts)` via `CHEATCODE_ADDRESS`, adds the new `TIMESTAMP`, writes the result to
/// storage slot 0, and returns it as a 32-byte word.
fn build_loop_and_warp_contract(warped_ts: u64) -> Bytes {
    let warp_calldata = warpCall { newTimestamp: U256::from(warped_ts) }.abi_encode();
    let len = u8::try_from(warp_calldata.len()).expect("warp calldata fits u8");

    let mut code = Vec::new();
    // [sum=0, i=0, n=calldataload(0)]
    code.extend_from_slice(&[0x5f, 0x5f, 0x5f, 0x35]);
    let loop_head = code.len();
    // JUMPDEST; DUP1; DUP3; LT; ISZERO; PUSH1 <loop_end>; JUMPI
    code.extend_from_slice(&[0x5b, 0x80, 0x82, 0x10, 0x15, 0x60]);
    let loop_end_patch = code.len();
    code.push(0x00);
    code.push(0x57);
    // Body: sum += 3*i + 1; i += 1; JUMP loop_head
    code.extend_from_slice(&[
        0x81,
        0x60,
        0x03,
        0x02,
        0x60,
        0x01,
        0x01,
        0x83,
        0x01,
        0x92,
        0x50,
        0x90,
        0x60,
        0x01,
        0x01,
        0x90,
        0x60,
        loop_head as u8,
        0x56,
    ]);
    let loop_end = code.len();
    code[loop_end_patch] = u8::try_from(loop_end).expect("loop_end fits u8");
    // JUMPDEST; POP (n); POP (i) -> [sum]
    code.extend_from_slice(&[0x5b, 0x50, 0x50]);
    // Copy warp_calldata into memory[0..len]
    code.extend_from_slice(&[0x60, len, 0x61]);
    let data_off_patch = code.len();
    code.extend_from_slice(&[0x00, 0x00, 0x5f, 0x39]);
    // CALL(gas, CHEATCODE_ADDRESS, 0, 0, len, 0, 0); POP
    code.extend_from_slice(&[0x5f, 0x5f, 0x60, len, 0x5f, 0x5f, 0x73]);
    code.extend_from_slice(CHEATCODE_ADDRESS.as_slice());
    code.extend_from_slice(&[0x5a, 0xf1, 0x50]);
    // TIMESTAMP; ADD; DUP1; PUSH0; SSTORE; PUSH0; MSTORE; PUSH1 32; PUSH0; RETURN
    code.extend_from_slice(&[0x42, 0x01, 0x80, 0x5f, 0x55, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
    let data_off = u16::try_from(code.len()).expect("data_off fits u16");
    code[data_off_patch..data_off_patch + 2].copy_from_slice(&data_off.to_be_bytes());
    code.extend_from_slice(&warp_calldata);

    assert_eq!(code[loop_head], 0x5b);
    assert_eq!(code[loop_end], 0x5b);
    code.into()
}

fn make_executor(jit: Option<SharedJitRunner>, line_coverage: bool) -> Executor<EthEvmNetwork> {
    let config = Config::default();
    let cheats_config = Arc::new(CheatsConfig::new(&config, EvmOpts::default(), None, None, false));
    let factory = foundry_evm_core::evm::EthEvmFactory::default();
    let spec = evm2::SpecId::OSAKA;
    let env = EvmEnv::new(spec, factory.version(spec, 1), Default::default());
    let backend = Backend::<EthEvmNetwork>::spawn(None, env).expect("spawn backend");
    ExecutorBuilder::<EthEvmNetwork>::new()
        .jit_runner(jit)
        .gas_limit(10_000_000)
        .inspectors(|stack| stack.cheatcodes(cheats_config).line_coverage(line_coverage))
        .build(
            env,
            TransactionRequest::default().with_from(CALLER),
            backend,
            NetworkConfigs::default(),
        )
}

#[test]
fn jit_executes_native_with_cheatcodes_across_unit_and_policy_matrix() {
    let target = Address::repeat_byte(0x42);
    let warped_ts = 123_456u64;
    let n = 200u64;
    let code = Bytecode::new_raw(build_loop_and_warp_contract(warped_ts));
    let calldata = Bytes::from(U256::from(n).to_be_bytes_vec());
    // sum_{i=0..200} (3*i + 1) + 123_456 = 3 * (199*200/2) + 200 + 123_456 = 59_700 + 200 + 123_456
    let expected = U256::from(3 * (n * (n - 1) / 2) + n + warped_ts);

    let mut interp_exec = make_executor(None, false);
    interp_exec.set_code(target, code.clone()).unwrap();
    let mut interp_gas = [0u64; 4];
    for slot in &mut interp_gas {
        let interp_res =
            interp_exec.transact_raw(CALLER, target, calldata.clone(), U256::ZERO).unwrap();
        assert!(!interp_res.reverted, "interpreter call reverted: {interp_res:?}");
        assert_eq!(U256::from_be_slice(&interp_res.result), expected);
        assert_eq!(interp_exec.backend().storage(target, U256::ZERO).unwrap(), expected);
        *slot = interp_res.gas_used;
    }
    let interp_call_gas =
        interp_exec.call_raw(CALLER, target, calldata.clone(), U256::ZERO).unwrap().gas_used;

    for (unit, policy) in [
        (JitCompileUnit::Function, JitCompilePolicy::Immediate),
        (JitCompileUnit::Contract, JitCompilePolicy::Immediate),
        (JitCompileUnit::Function, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Contract, JitCompilePolicy::Adaptive),
    ] {
        let jit_cfg = JitConfig { enabled: true, unit, policy, cache_mb: Some(32) };
        let jit = SharedJitRunner::from_config(&jit_cfg);
        if SharedJitRunner::is_supported() {
            assert!(jit.is_some(), "expected SharedJitRunner for ({unit:?}, {policy:?})");
        }
        let mut jit_exec = make_executor(jit.clone(), false);
        jit_exec.set_code(target, code.clone()).unwrap();

        // Execute 4 times so Adaptive policies cross hot_threshold + gas_breakeven and hit cache.
        for (iter, &expected_gas) in interp_gas.iter().enumerate() {
            let res = jit_exec.transact_raw(CALLER, target, calldata.clone(), U256::ZERO).unwrap();
            assert!(!res.reverted, "JIT ({unit:?}, {policy:?}) iter {iter} reverted: {res:?}");
            assert_eq!(
                U256::from_be_slice(&res.result),
                expected,
                "return mismatch for ({unit:?}, {policy:?}) iter {iter}"
            );
            assert_eq!(
                res.gas_used, expected_gas,
                "gas mismatch for ({unit:?}, {policy:?}) iter {iter}"
            );
            assert_eq!(
                jit_exec.backend().storage(target, U256::ZERO).unwrap(),
                expected,
                "storage mismatch for ({unit:?}, {policy:?}) iter {iter}"
            );
        }

        if let Some(jit) = jit {
            let stats = jit.stats();
            assert!(
                stats.frames_executed_native > 0,
                "expected native execution for ({unit:?}, {policy:?}), got {stats:?}"
            );
            // Verify block-end reclaim hook runs cleanly without breaking subsequent execution.
            jit.on_block_end(1);
            jit.on_block_end(2);
            let post_res = jit_exec.call_raw(CALLER, target, calldata.clone(), U256::ZERO).unwrap();
            assert!(!post_res.reverted);
            assert_eq!(U256::from_be_slice(&post_res.result), expected);
            assert_eq!(post_res.gas_used, interp_call_gas);
        }
    }
}

#[test]
fn jit_shares_cache_across_backend_clones_and_falls_back_under_stepping() {
    let jit_cfg = JitConfig {
        enabled: true,
        unit: JitCompileUnit::Contract,
        policy: JitCompilePolicy::Immediate,
        cache_mb: Some(32),
    };
    let Some(jit) = SharedJitRunner::from_config(&jit_cfg) else {
        return;
    };

    let target = Address::repeat_byte(0x77);
    let code = Bytecode::new_raw(build_loop_and_warp_contract(999_999));
    let calldata = Bytes::from(U256::from(50u64).to_be_bytes_vec());
    let expected = U256::from(3 * (50 * 49 / 2) + 50 + 999_999);

    let mut exec1 = make_executor(Some(jit.clone()), false);
    exec1.set_code(target, code.clone()).unwrap();
    let res1 = exec1.call_raw(CALLER, target, calldata.clone(), U256::ZERO).unwrap();
    assert_eq!(U256::from_be_slice(&res1.result), expected);

    // Clone the backend (as parallel fuzzing & test runners do) and verify the shared JIT cache is
    // reused without recompiling.
    let cloned_backend = exec1.backend().clone();
    assert!(cloned_backend.jit_runner().is_some());
    let empty_clone = exec1.backend().clone_empty_with_env(*exec1.evm_env());
    assert!(empty_clone.jit_runner().is_some());

    let exec2 = exec1.clone();
    let res2 = exec2.call_raw(CALLER, target, calldata.clone(), U256::ZERO).unwrap();
    assert_eq!(U256::from_be_slice(&res2.result), expected);
    let stats_after_clone = jit.stats();
    assert!(
        stats_after_clone.frames_cache_hits > 0,
        "expected shared cache hit across cloned executors, got {stats_after_clone:?}"
    );

    // Stepping inspector (`line_coverage`) must cleanly bypass native JIT into the interpreter
    // while preserving exact execution semantics and recording coverage hits.
    let native_before_step = stats_after_clone.frames_executed_native;
    let mut stepped_exec = make_executor(Some(jit.clone()), true);
    stepped_exec.set_code(target, code).unwrap();
    let stepped_res = stepped_exec.call_raw(CALLER, target, calldata, U256::ZERO).unwrap();
    assert!(!stepped_res.reverted);
    assert_eq!(U256::from_be_slice(&stepped_res.result), expected);
    assert_eq!(stepped_res.gas_used, res1.gas_used);
    assert!(stepped_res.line_coverage.is_some(), "expected coverage hits when stepping");
    let stats_after_step = jit.stats();
    assert_eq!(
        stats_after_step.frames_executed_native, native_before_step,
        "stepped frame must run in the interpreter, not native JIT: before={native_before_step}, after={stats_after_step:?}"
    );
}
