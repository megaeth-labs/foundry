//! Integration tests verifying native Myelin JIT execution inside Foundry's `Executor`,
//! `Backend`, `ExecutionLifecycle`, `Cheatcodes` inspector stack, `FuzzedExecutor`, and
//! `InvariantExecutor`.

use alloy_json_abi::{Function, JsonAbi};
use alloy_network::TransactionBuilder;
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_rpc_types::TransactionRequest;
use alloy_sol_types::{SolCall, sol};
use evm2::bytecode::Bytecode;
use foundry_cheatcodes::CheatsConfig;
use foundry_common::contracts::{ContractsByAddress, ContractsByArtifact};
use foundry_config::{
    Config, FuzzConfig, FuzzDictionaryConfig, InvariantConfig, JitCompilePolicy, JitCompileUnit,
    JitConfig,
};
use foundry_evm::{
    executors::{
        EarlyExit, Executor, ExecutorBuilder, FuzzedExecutor, InvariantExecutor,
        fuzz::CounterexampleMinimizer,
    },
    opts::EvmOpts,
};
use foundry_evm_core::{
    abi::Vm::warpCall,
    backend::Backend,
    constants::{CALLER, CHEATCODE_ADDRESS},
    decode::RevertDecoder,
    evm::EthEvmNetwork,
    jit::SharedJitRunner,
};
use foundry_evm_fuzz::{
    CounterExample, FuzzFixtures,
    invariant::{
        FuzzRunIdentifiedContracts, InvariantContract, SenderFilters, TargetedContract,
        TargetedContracts,
    },
    strategies::EvmFuzzState,
};
use foundry_evm_networks::NetworkConfigs;
use foundry_evm_traces::TraceRequirements;
use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, TestRng, TestRunner};
use std::sync::Arc;

sol! {
    interface ICheatcodeSubset {
        function warp(uint256 newTimestamp) external;
        function roll(uint256 newHeight) external;
        function prank(address msgSender) external;
        function store(address target, bytes32 slot, bytes32 value) external;
        function snapshotState() external returns (uint256 snapshotId);
        function revertToState(uint256 snapshotId) external returns (bool success);
        function etch(address target, bytes calldata newRuntimeBytecode) external;
        function mockCall(address callee, bytes calldata data, bytes calldata returnData) external;
        function expectCall(address callee, bytes calldata data) external;
        function record() external;
        function accesses(address target) external returns (bytes32[] memory reads, bytes32[] memory writes);
        function expectRevert() external;
        function pauseGasMetering() external;
        function resumeGasMetering() external;
    }
}

/// Minimal EVM bytecode builder supporting embedded calldata blobs referenced via `CODECOPY`.
struct MiniAsm {
    code: Vec<u8>,
    data: Vec<u8>,
    /// `(patch_pos_in_code, offset_in_data)` for `PUSH2 <data_offset>` placeholders.
    patches: Vec<(usize, usize)>,
}

impl MiniAsm {
    fn new() -> Self {
        Self { code: Vec::new(), data: Vec::new(), patches: Vec::new() }
    }

    fn op(&mut self, opcode: u8) {
        self.code.push(opcode);
    }

    fn ops(&mut self, opcodes: &[u8]) {
        self.code.extend_from_slice(opcodes);
    }

    fn push_u64(&mut self, val: u64) {
        if val == 0 {
            self.op(0x5f); // PUSH0
            return;
        }
        let bytes = val.to_be_bytes();
        let first_nz = bytes.iter().position(|&b| b != 0).unwrap_or(7);
        let slice = &bytes[first_nz..];
        self.op(0x60 + (slice.len() as u8) - 1);
        self.ops(slice);
    }

    fn push_addr(&mut self, addr: Address) {
        self.op(0x73); // PUSH20
        self.ops(addr.as_slice());
    }

    /// Emits `sum_{i=0..iters} (3*i + 1)` leaving `sum` on top of stack.
    fn emit_const_loop(&mut self, iters: u64) {
        // Stack: [sum=0, i=0, n=iters]
        self.ops(&[0x5f, 0x5f]);
        self.push_u64(iters);
        let loop_head = self.code.len();
        // JUMPDEST; DUP1 (n); DUP3 (i); LT (i < n); ISZERO; PUSH2 loop_end; JUMPI
        self.ops(&[0x5b, 0x80, 0x82, 0x10, 0x15, 0x61]);
        let loop_end_patch = self.code.len();
        self.ops(&[0x00, 0x00, 0x57]);
        // sum += 3*i + 1; i += 1; JUMP loop_head
        // Stack: [sum, i, n] (top = n)
        self.ops(&[
            0x81, // DUP2 -> i
            0x60, 0x03, 0x02, // * 3
            0x60, 0x01, 0x01, // + 1
            0x83, 0x01, // + sum
            0x92, 0x50, // SWAP3; POP -> [new_sum, i, n]
            0x90, // SWAP1 -> [new_sum, n, i]
            0x60, 0x01, 0x01, // i + 1
            0x90, // SWAP1 -> [new_sum, i+1, n]
            0x61,
        ]);
        self.ops(&(loop_head as u16).to_be_bytes());
        self.op(0x56); // JUMP
        let loop_end = self.code.len();
        self.code[loop_end_patch..loop_end_patch + 2]
            .copy_from_slice(&(loop_end as u16).to_be_bytes());
        // JUMPDEST; POP (n); POP (i) -> [sum]
        self.ops(&[0x5b, 0x50, 0x50]);
    }

    /// Copies `blob` from the appended data section into memory at `mem_off`.
    fn emit_copy_blob_to_mem(&mut self, blob: &[u8], mem_off: u64) {
        let data_off = self.data.len();
        self.data.extend_from_slice(blob);
        self.push_u64(blob.len() as u64);
        self.op(0x61); // PUSH2 <code_off>
        let patch_pos = self.code.len();
        self.ops(&[0x00, 0x00]);
        self.patches.push((patch_pos, data_off));
        self.push_u64(mem_off);
        self.op(0x39); // CODECOPY
    }

    /// Calls `target` with `calldata` copied into memory at `0x200`, copying `ret_len` bytes into
    /// `ret_off`. Asserts success (`ISZERO -> REVERT`).
    fn emit_checked_call(&mut self, target: Address, calldata: &[u8], ret_off: u64, ret_len: u64) {
        self.emit_copy_blob_to_mem(calldata, 0x200);
        self.push_u64(ret_len);
        self.push_u64(ret_off);
        self.push_u64(calldata.len() as u64);
        self.push_u64(0x200);
        self.op(0x5f); // value = 0
        self.push_addr(target);
        self.op(0x5a); // GAS
        self.op(0xf1); // CALL
        self.emit_require_nonzero();
    }

    /// Executes `STATICCALL(gas, target, 0x200, len, ret_off, ret_len)` and requires success.
    fn emit_checked_staticcall(
        &mut self,
        target: Address,
        calldata: &[u8],
        ret_off: u64,
        ret_len: u64,
    ) {
        if !calldata.is_empty() {
            self.emit_copy_blob_to_mem(calldata, 0x200);
        }
        self.push_u64(ret_len);
        self.push_u64(ret_off);
        self.push_u64(calldata.len() as u64);
        self.push_u64(0x200);
        self.push_addr(target);
        self.op(0x5a); // GAS
        self.op(0xfa); // STATICCALL
        self.emit_require_nonzero();
    }

    /// Consumes top-of-stack boolean and reverts if zero.
    fn emit_require_nonzero(&mut self) {
        self.op(0x61); // PUSH2 ok
        let patch = self.code.len();
        self.ops(&[0x00, 0x00, 0x57]); // JUMPI ok
        self.ops(&[0x5f, 0x5f, 0xfd]); // PUSH0; PUSH0; REVERT
        let ok = self.code.len();
        self.op(0x5b); // JUMPDEST
        self.code[patch..patch + 2].copy_from_slice(&(ok as u16).to_be_bytes());
    }

    fn finish(mut self) -> Bytes {
        let base = self.code.len();
        for (patch_pos, data_off) in self.patches {
            let abs = u16::try_from(base + data_off).expect("data offset fits u16");
            self.code[patch_pos..patch_pos + 2].copy_from_slice(&abs.to_be_bytes());
        }
        self.code.extend_from_slice(&self.data);
        self.code.into()
    }
}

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
    make_executor_with_traces(jit, line_coverage, TraceRequirements::none())
}

fn make_executor_with_traces(
    jit: Option<SharedJitRunner>,
    line_coverage: bool,
    traces: TraceRequirements,
) -> Executor<EthEvmNetwork> {
    let config = Config::default();
    let mut evm_opts = EvmOpts::default();
    evm_opts.memory_limit = 1 << 25;
    evm_opts.env.gas_limit = foundry_config::GasLimit(30_000_000);
    let cheats_config = Arc::new(CheatsConfig::new(&config, evm_opts.clone(), None, None, false));
    let env = evm_opts.local_evm_env::<EthEvmNetwork>();
    let backend = Backend::<EthEvmNetwork>::spawn(None, env).expect("spawn backend");
    ExecutorBuilder::<EthEvmNetwork>::new()
        .jit_runner(jit)
        .gas_limit(10_000_000)
        .inspectors(|stack| {
            stack.cheatcodes(cheats_config).line_coverage(line_coverage).trace_requirements(traces)
        })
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

#[test]
fn jit_cheatcodes_adversarial_parity_and_native_proof() {
    let main_addr = Address::repeat_byte(0x50);
    let echo_caller_addr = Address::repeat_byte(0x51);
    let storage_reader_addr = Address::repeat_byte(0x52);
    let etched_addr = Address::repeat_byte(0x53);
    let mocked_addr = Address::repeat_byte(0x54);
    let pranked_sender = Address::repeat_byte(0xaa);

    // Callee 1: returns CALLER as 32-byte word.
    let echo_caller_code =
        Bytecode::new_raw(Bytes::from_static(&[0x33, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]));
    // Callee 2: returns SLOAD(1) as 32-byte word.
    let storage_reader_code = Bytecode::new_raw(Bytes::from_static(&[
        0x60, 0x01, 0x54, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
    ]));
    // Etched bytecode: returns 42 as 32-byte word.
    let return_42_bytes = Bytes::from_static(&[0x60, 0x2a, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
    let mock_selector = Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]);
    let mock_return = Bytes::from(U256::from(0x1337u64).to_be_bytes_vec());

    // Build main adversarial cheatcode contract.
    let mut asm = MiniAsm::new();
    // 1. Compute loop: sum_{i=0..200} (3*i + 1) = 59_900
    asm.emit_const_loop(200);
    // 2. vm.warp(200_000) + vm.roll(777) -> acc += TIMESTAMP + NUMBER
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &ICheatcodeSubset::warpCall { newTimestamp: U256::from(200_000u64) }.abi_encode(),
        0,
        0,
    );
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &ICheatcodeSubset::rollCall { newHeight: U256::from(777u64) }.abi_encode(),
        0,
        0,
    );
    asm.ops(&[0x42, 0x01, 0x43, 0x01]); // + TIMESTAMP + NUMBER
    // 3. vm.store(storage_reader_addr, slot 1, 0xCAFE) -> STATICCALL(storage_reader_addr)
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &ICheatcodeSubset::storeCall {
            target: storage_reader_addr,
            slot: B256::from(U256::from(1u64)),
            value: B256::from(U256::from(0xcafeu64)),
        }
        .abi_encode(),
        0,
        0,
    );
    asm.emit_checked_staticcall(storage_reader_addr, &[], 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x01]); // acc += mload(0)
    // 4. snap = vm.snapshotState(); SSTORE(2, 0xDEAD); vm.revertToState(snap); acc += SLOAD(2) (0)
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &ICheatcodeSubset::snapshotStateCall {}.abi_encode(),
        0x40,
        32,
    );
    // SSTORE(2, 0xDEAD)
    asm.push_u64(0xdead);
    asm.push_u64(2);
    asm.op(0x55);
    // Build revertToState(uint256) calldata dynamically at memory[0x100..0x124]:
    // selector = revertToStateCall::SELECTOR, arg = mload(0x40)
    let revert_sel = ICheatcodeSubset::revertToStateCall::SELECTOR;
    asm.emit_copy_blob_to_mem(&revert_sel, 0x100);
    asm.ops(&[0x60, 0x40, 0x51, 0x60, 0x04, 0x61, 0x01, 0x00, 0x01, 0x52]); // mstore(0x104, mload(0x40))
    // CALL(gas, CHEATCODE_ADDRESS, 0, 0x100, 0x24, 0x00, 32)
    asm.push_u64(32);
    asm.push_u64(0x00);
    asm.push_u64(0x24);
    asm.push_u64(0x100);
    asm.op(0x5f);
    asm.push_addr(CHEATCODE_ADDRESS);
    asm.ops(&[0x5a, 0xf1]);
    asm.emit_require_nonzero();
    // Require revertToState returned true (mload(0) != 0)
    asm.ops(&[0x5f, 0x51]);
    asm.emit_require_nonzero();
    // acc += SLOAD(2) (must be 0 after revertToState)
    asm.ops(&[0x60, 0x02, 0x54, 0x01]);
    // 5. vm.prank(pranked_sender) -> CALL(echo_caller_addr) -> acc += (mload(0) & 0xffff)
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &ICheatcodeSubset::prankCall { msgSender: pranked_sender }.abi_encode(),
        0,
        0,
    );
    asm.emit_checked_call(echo_caller_addr, &[], 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x61, 0xff, 0xff, 0x16, 0x01]); // acc += (caller & 0xffff) == 0xaaaa
    // 6. vm.etch(etched_addr, return_42_bytes) -> STATICCALL(etched_addr) -> acc += 42
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &ICheatcodeSubset::etchCall {
            target: etched_addr,
            newRuntimeBytecode: return_42_bytes.clone(),
        }
        .abi_encode(),
        0,
        0,
    );
    asm.emit_checked_staticcall(etched_addr, &[], 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x01]);
    // 7. vm.mockCall(mocked_addr, 0xdeadbeef, 0x1337) + vm.expectCall(mocked_addr, 0xdeadbeef)
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &ICheatcodeSubset::mockCallCall {
            callee: mocked_addr,
            data: mock_selector.clone(),
            returnData: mock_return,
        }
        .abi_encode(),
        0,
        0,
    );
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &ICheatcodeSubset::expectCallCall { callee: mocked_addr, data: mock_selector.clone() }
            .abi_encode(),
        0,
        0,
    );
    asm.emit_checked_call(mocked_addr, &mock_selector, 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x01]);
    // 8. SSTORE(0, acc); MSTORE(0, acc); RETURN(0, 32)
    asm.ops(&[0x80, 0x5f, 0x55, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
    let main_code = Bytecode::new_raw(asm.finish());

    let expected = U256::from(59_900u64 + 200_000 + 777 + 0xcafe + 0xaaaa + 42 + 0x1337);

    let deploy_all = |exec: &mut Executor<EthEvmNetwork>| {
        exec.set_code(main_addr, main_code.clone()).unwrap();
        exec.set_code(echo_caller_addr, echo_caller_code.clone()).unwrap();
        exec.set_code(storage_reader_addr, storage_reader_code.clone()).unwrap();
    };

    let mut interp_exec = make_executor(None, false);
    deploy_all(&mut interp_exec);
    let mut interp_gas = [0u64; 4];
    for slot in &mut interp_gas {
        let res = interp_exec.transact_raw(CALLER, main_addr, Bytes::new(), U256::ZERO).unwrap();
        assert!(!res.reverted, "interpreter adversarial cheatcodes reverted: {res:?}");
        assert_eq!(U256::from_be_slice(&res.result), expected);
        assert_eq!(interp_exec.backend().storage(main_addr, U256::ZERO).unwrap(), expected);
        assert_eq!(interp_exec.backend().storage(main_addr, U256::from(2u64)).unwrap(), U256::ZERO);
        let expected_calls =
            &interp_exec.inspector().cheatcodes.as_ref().unwrap().core.expected_calls;
        assert!(
            expected_calls
                .get(&mocked_addr)
                .is_some_and(|m| m.iter().all(|(_, (exp, actual))| *actual >= exp.count)),
            "expected vm.expectCall to be observed: {expected_calls:?}"
        );
        *slot = res.gas_used;
    }

    for (unit, policy) in [
        (JitCompileUnit::Function, JitCompilePolicy::Immediate),
        (JitCompileUnit::Contract, JitCompilePolicy::Immediate),
        (JitCompileUnit::Function, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Contract, JitCompilePolicy::Adaptive),
    ] {
        let jit_cfg = JitConfig { enabled: true, unit, policy, cache_mb: Some(32) };
        let jit = SharedJitRunner::from_config(&jit_cfg);
        let mut jit_exec = make_executor(jit.clone(), false);
        deploy_all(&mut jit_exec);

        for (iter, &expected_gas) in interp_gas.iter().enumerate() {
            let res = jit_exec.transact_raw(CALLER, main_addr, Bytes::new(), U256::ZERO).unwrap();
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
            assert_eq!(jit_exec.backend().storage(main_addr, U256::ZERO).unwrap(), expected);
            assert_eq!(
                jit_exec.backend().storage(main_addr, U256::from(2u64)).unwrap(),
                U256::ZERO
            );
            let jit_expected_calls =
                &jit_exec.inspector().cheatcodes.as_ref().unwrap().core.expected_calls;
            assert!(
                jit_expected_calls
                    .get(&mocked_addr)
                    .is_some_and(|m| m.iter().all(|(_, (exp, actual))| *actual >= exp.count)),
                "expected vm.expectCall to be observed for ({unit:?}, {policy:?}): {jit_expected_calls:?}"
            );
        }

        if let Some(jit) = jit {
            let stats = jit.stats();
            assert!(
                stats.frames_executed_native > 0,
                "expected native execution for adversarial cheatcodes ({unit:?}, {policy:?}), got {stats:?}"
            );
        }
    }
}

/// Builds a fuzz target contract with `fuzzSum(uint64)`: computes `k = (x % 60) + 60`, runs
/// `sum_{i=0..k} (3*i + 1)`, and returns `sum`.
fn build_fuzz_sum_contract() -> Bytes {
    let mut asm = MiniAsm::new();
    // x = calldataload(4); k = (x % 60) + 60
    // Stack: [sum=0, i=0, n=k]
    asm.ops(&[0x5f, 0x5f, 0x60, 0x3c, 0x60, 0x04, 0x35, 0x06, 0x60, 0x3c, 0x01]);
    let loop_head = asm.code.len();
    asm.ops(&[0x5b, 0x80, 0x82, 0x10, 0x15, 0x61]);
    let loop_end_patch = asm.code.len();
    asm.ops(&[0x00, 0x00, 0x57]);
    asm.ops(&[
        0x81, 0x60, 0x03, 0x02, 0x60, 0x01, 0x01, 0x83, 0x01, 0x92, 0x50, 0x90, 0x60, 0x01, 0x01,
        0x90, 0x61,
    ]);
    asm.ops(&(loop_head as u16).to_be_bytes());
    asm.op(0x56);
    let loop_end = asm.code.len();
    asm.code[loop_end_patch..loop_end_patch + 2].copy_from_slice(&(loop_end as u16).to_be_bytes());
    asm.ops(&[0x5b, 0x50, 0x50, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
    asm.finish()
}

/// Builds a failing fuzz target `fuzzBound(uint64)`: runs a 60-iteration loop, then reverts if
/// `x >= 100`.
fn build_fuzz_fail_contract() -> Bytes {
    let mut asm = MiniAsm::new();
    asm.emit_const_loop(60);
    asm.op(0x50); // pop sum
    // if calldataload(4) < 100 -> STOP, else REVERT
    asm.ops(&[0x60, 0x64, 0x60, 0x04, 0x35, 0x10]); // (x < 100)
    asm.op(0x61);
    let ok_patch = asm.code.len();
    asm.ops(&[0x00, 0x00, 0x57]);
    asm.ops(&[0x5f, 0x5f, 0xfd]); // REVERT
    let ok = asm.code.len();
    asm.ops(&[0x5b, 0x00]); // JUMPDEST; STOP
    asm.code[ok_patch..ok_patch + 2].copy_from_slice(&(ok as u16).to_be_bytes());
    asm.finish()
}

/// Builds an invariant handler + predicate contract supporting:
/// - `step(uint64 x)`: runs a 60-iter loop, adds `sum + (x & 0xff)` to `slot 0`, returns.
/// - `invariant_bounded()`: checks `slot 0 < 1 << 200`, returns `1` (never fails).
fn build_invariant_contract(step_sel: [u8; 4], inv_sel: [u8; 4]) -> Bytes {
    let mut asm = MiniAsm::new();
    // selector = shr(224, calldataload(0))
    asm.ops(&[0x5f, 0x35, 0x60, 0xe0, 0x1c]);
    // DUP1; PUSH4 inv_sel; EQ; PUSH2 inv_branch; JUMPI
    asm.ops(&[0x80, 0x63]);
    asm.ops(&inv_sel);
    asm.ops(&[0x14, 0x61]);
    let inv_patch = asm.code.len();
    asm.ops(&[0x00, 0x00, 0x57]);
    // PUSH4 step_sel; EQ; PUSH2 step_branch; JUMPI
    asm.op(0x63);
    asm.ops(&step_sel);
    asm.ops(&[0x14, 0x61]);
    let step_patch = asm.code.len();
    asm.ops(&[0x00, 0x00, 0x57]);
    // Unknown selector: STOP (no-op for invariant setup probes like excludeContracts/targetContracts)
    asm.op(0x00);

    // step_branch:
    let step_pc = asm.code.len();
    asm.op(0x5b); // JUMPDEST
    asm.emit_const_loop(60);
    // delta = sum + (calldataload(4) & 0xff)
    asm.ops(&[0x60, 0x04, 0x35, 0x60, 0xff, 0x16, 0x01]);
    // slot 0 += delta
    asm.ops(&[0x5f, 0x54, 0x01, 0x5f, 0x55, 0x00]);

    // inv_branch:
    let inv_pc = asm.code.len();
    asm.ops(&[0x5b, 0x50]); // JUMPDEST; POP selector
    // Return 1 (true)
    asm.ops(&[0x60, 0x01, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);

    asm.code[step_patch..step_patch + 2].copy_from_slice(&(step_pc as u16).to_be_bytes());
    asm.code[inv_patch..inv_patch + 2].copy_from_slice(&(inv_pc as u16).to_be_bytes());
    asm.finish()
}

#[test]
fn jit_fuzz_and_invariant_native_execution_hard_proof() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let rd = RevertDecoder::default();
    let fixtures = FuzzFixtures::default();

    // --- Part A: Passing stateless fuzz campaign with `minimize = Some(...)` ---
    let fuzz_sum_fn = Function::parse("fuzzSum(uint64)").unwrap();
    let fuzz_sum_addr = Address::repeat_byte(0x61);
    let fuzz_sum_code = Bytecode::new_raw(build_fuzz_sum_contract());
    let fuzz_cfg = FuzzConfig { runs: 64, seed: Some(U256::from(42)), ..FuzzConfig::default() };

    let run_passing_fuzz = |jit: Option<SharedJitRunner>| {
        let mut exec = make_executor(jit, false);
        exec.set_code(fuzz_sum_addr, fuzz_sum_code.clone()).unwrap();
        let state = EvmFuzzState::new(
            &[],
            &evm2::evm::InMemoryDB::default(),
            FuzzDictionaryConfig::default(),
            None,
        );
        let runner = TestRunner::new_with_rng(
            ProptestConfig::default(),
            TestRng::from_seed(RngAlgorithm::ChaCha, &[0x11; 32]),
        );
        let mut fuzzer = FuzzedExecutor::new(exec, runner, CALLER, fuzz_cfg.clone(), None, None);
        let noop_minimizer = |_ce: &foundry_evm_fuzz::BaseCounterExample,
                              _replay: &mut dyn FnMut(&Bytes) -> bool|
         -> Option<Bytes> { None };
        let minimizer: CounterexampleMinimizer<'_> = &noop_minimizer;
        fuzzer
            .fuzz(
                &fuzz_sum_fn,
                &fixtures,
                state,
                fuzz_sum_addr,
                &rd,
                None,
                &EarlyExit::new(false),
                rt.handle(),
                Some(minimizer),
            )
            .unwrap()
    };

    let interp_fuzz = run_passing_fuzz(None);
    assert!(interp_fuzz.success, "interpreter passing fuzz failed: {interp_fuzz:?}");
    assert_eq!(interp_fuzz.gas_by_case.len(), 64);

    for (unit, policy) in [
        (JitCompileUnit::Function, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Contract, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Contract, JitCompilePolicy::Immediate),
    ] {
        let jit = SharedJitRunner::from_config(&JitConfig {
            enabled: true,
            unit,
            policy,
            cache_mb: Some(32),
        });
        let jit_fuzz = run_passing_fuzz(jit.clone());
        assert!(jit_fuzz.success, "JIT ({unit:?}, {policy:?}) fuzz failed: {jit_fuzz:?}");
        assert_eq!(
            jit_fuzz.gas_by_case, interp_fuzz.gas_by_case,
            "fuzz gas_by_case mismatch for ({unit:?}, {policy:?})"
        );
        if let Some(jit) = jit {
            let stats = jit.stats();
            assert!(
                stats.frames_executed_native > 0,
                "expected native execution during fuzz campaign with minimize=Some ({unit:?}, {policy:?}), got {stats:?}"
            );
        }
    }

    // --- Part B: Failing fuzz campaign with deferred provenance + counterexample shrinking ---
    let fuzz_fail_fn = Function::parse("fuzzBound(uint64)").unwrap();
    let fuzz_fail_addr = Address::repeat_byte(0x62);
    let fuzz_fail_code = Bytecode::new_raw(build_fuzz_fail_contract());
    let fail_sel = fuzz_fail_fn.selector();

    let run_failing_fuzz = |jit: Option<SharedJitRunner>| {
        let mut exec = make_executor(jit, false);
        exec.set_code(fuzz_fail_addr, fuzz_fail_code.clone()).unwrap();
        let state = EvmFuzzState::new(
            &[],
            &evm2::evm::InMemoryDB::default(),
            FuzzDictionaryConfig::default(),
            None,
        );
        let runner = TestRunner::new_with_rng(
            ProptestConfig::default(),
            TestRng::from_seed(RngAlgorithm::ChaCha, &[0x22; 32]),
        );
        let mut fuzzer = FuzzedExecutor::new(exec, runner, CALLER, fuzz_cfg.clone(), None, None);
        // Binary-search shrinker on the uint64 argument down to the exact boundary (100).
        let shrinker = |ce: &foundry_evm_fuzz::BaseCounterExample,
                        replay: &mut dyn FnMut(&Bytes) -> bool|
         -> Option<Bytes> {
            let orig = U256::from_be_slice(&ce.calldata[4..36]);
            let mut hi: u64 = orig.to::<u64>();
            let mut lo: u64 = 0;
            let mut best = None;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let mut cand = Vec::with_capacity(36);
                cand.extend_from_slice(fail_sel.as_slice());
                cand.extend_from_slice(&U256::from(mid).to_be_bytes::<32>());
                let cand = Bytes::from(cand);
                if replay(&cand) {
                    hi = mid;
                    best = Some(cand);
                } else {
                    lo = mid + 1;
                }
            }
            best
        };
        let minimizer: CounterexampleMinimizer<'_> = &shrinker;
        fuzzer
            .fuzz(
                &fuzz_fail_fn,
                &fixtures,
                state,
                fuzz_fail_addr,
                &rd,
                None,
                &EarlyExit::new(false),
                rt.handle(),
                Some(minimizer),
            )
            .unwrap()
    };

    let interp_fail = run_failing_fuzz(None);
    assert!(!interp_fail.success, "expected failing fuzz test to fail");
    let interp_min_x = match &interp_fail.counterexample {
        Some(CounterExample::Single(ce)) => U256::from_be_slice(&ce.calldata[4..36]).to::<u64>(),
        other => panic!("expected Single counterexample, got {other:?}"),
    };
    assert_eq!(interp_min_x, 100, "expected shrunk boundary x == 100");

    for (unit, policy) in [
        (JitCompileUnit::Function, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Contract, JitCompilePolicy::Immediate),
    ] {
        let jit = SharedJitRunner::from_config(&JitConfig {
            enabled: true,
            unit,
            policy,
            cache_mb: Some(32),
        });
        let jit_fail = run_failing_fuzz(jit);
        assert!(!jit_fail.success, "JIT ({unit:?}, {policy:?}) failing fuzz should fail");
        let jit_min_x = match &jit_fail.counterexample {
            Some(CounterExample::Single(ce)) => {
                U256::from_be_slice(&ce.calldata[4..36]).to::<u64>()
            }
            other => panic!("expected Single counterexample, got {other:?}"),
        };
        assert_eq!(
            jit_min_x, interp_min_x,
            "shrunk counterexample mismatch for ({unit:?}, {policy:?})"
        );
    }

    // --- Part C: Invariant campaign with execution deadline / cancellation installed ---
    let step_fn = Function::parse("step(uint64)").unwrap();
    let inv_fn = Function::parse("invariant_bounded()").unwrap();
    let inv_addr = Address::repeat_byte(0x63);
    let inv_code =
        Bytecode::new_raw(build_invariant_contract(step_fn.selector().0, inv_fn.selector().0));
    let mut handler_abi = JsonAbi::new();
    handler_abi.functions.entry(step_fn.name.clone()).or_default().push(step_fn.clone());
    let mut test_abi = JsonAbi::new();
    test_abi.functions.entry(inv_fn.name.clone()).or_default().push(inv_fn.clone());

    let inv_cfg =
        InvariantConfig { runs: 16, depth: 12, timeout: None, ..InvariantConfig::default() };

    let run_invariant = |jit: Option<SharedJitRunner>, cfg: InvariantConfig| {
        let mut exec = make_executor(jit, false);
        exec.set_code(inv_addr, inv_code.clone()).unwrap();
        let state = EvmFuzzState::new(
            &[],
            &evm2::evm::InMemoryDB::default(),
            FuzzDictionaryConfig::default(),
            None,
        );
        let mut targets = TargetedContracts::new();
        targets
            .inner
            .insert(inv_addr, TargetedContract::new("Handler".into(), handler_abi.clone()));
        let identified = FuzzRunIdentifiedContracts::new(targets, false);
        let setup_contracts = ContractsByAddress::default();
        let project_contracts = ContractsByArtifact::default();
        let runner = TestRunner::new_with_rng(
            ProptestConfig::default(),
            TestRng::from_seed(RngAlgorithm::ChaCha, &[0x33; 32]),
        );
        let mut inv_exec = InvariantExecutor::new_with_fuzz_seed(
            exec,
            runner,
            Some(U256::from(7u64)),
            cfg,
            &setup_contracts,
            &project_contracts,
            1,
        );
        let inv_contract = InvariantContract::new(
            inv_addr,
            "InvariantTest",
            vec![(&inv_fn, false)],
            0,
            false,
            &test_abi,
        );
        inv_exec
            .invariant_fuzz(
                inv_contract,
                SenderFilters::default(),
                &identified,
                &fixtures,
                state,
                None,
                &EarlyExit::new(false),
                Default::default(),
            )
            .unwrap()
    };

    let interp_inv = run_invariant(None, inv_cfg.clone());
    assert!(interp_inv.errors.is_empty(), "interpreter invariant errors: {:?}", interp_inv.errors);
    assert_eq!(interp_inv.runs, 16);
    assert_eq!(interp_inv.calls, 16 * 12);
    assert_eq!(interp_inv.reverts, 0);

    for (unit, policy) in [
        (JitCompileUnit::Function, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Contract, JitCompilePolicy::Adaptive),
    ] {
        let jit = SharedJitRunner::from_config(&JitConfig {
            enabled: true,
            unit,
            policy,
            cache_mb: Some(32),
        });
        let jit_inv = run_invariant(jit.clone(), inv_cfg.clone());
        assert!(
            jit_inv.errors.is_empty(),
            "JIT ({unit:?}, {policy:?}) invariant errors: {:?}",
            jit_inv.errors
        );
        assert_eq!(jit_inv.runs, interp_inv.runs);
        assert_eq!(jit_inv.calls, interp_inv.calls);
        assert_eq!(jit_inv.reverts, interp_inv.reverts);
        if let Some(jit) = jit {
            let stats = jit.stats();
            assert!(
                stats.frames_executed_native > 0,
                "expected native execution during invariant campaign ({unit:?}, {policy:?}), got {stats:?}"
            );
        }
    }

    // Also run a short timed invariant campaign (`timeout = Some(1)`) so `EvmExecutionCancellation`
    // is actively installed, proving the deferred cancellation-polling path runs natively.
    let timed_cfg =
        InvariantConfig { runs: 16, depth: 12, timeout: Some(1), ..InvariantConfig::default() };
    let timed_jit = SharedJitRunner::from_config(&JitConfig {
        enabled: true,
        unit: JitCompileUnit::Function,
        policy: JitCompilePolicy::Adaptive,
        cache_mb: Some(32),
    });
    let timed_inv = run_invariant(timed_jit.clone(), timed_cfg);
    assert!(timed_inv.errors.is_empty(), "timed JIT invariant errors: {:?}", timed_inv.errors);
    assert!(timed_inv.runs > 0 && timed_inv.calls > 0);
    if let Some(jit) = timed_jit {
        let stats = jit.stats();
        assert!(
            stats.frames_executed_native > 0,
            "expected native execution during timed invariant campaign with cancellation installed, got {stats:?}"
        );
    }
}

#[test]
fn jit_dynamic_stepping_record_expect_revert_and_pause_gas_fallback() {
    let main_addr = Address::repeat_byte(0x80);
    let reverter_addr = Address::repeat_byte(0x81);
    let reverter_code = Bytecode::new_raw(Bytes::from_static(&[0x5f, 0x5f, 0xfd])); // REVERT(0,0)

    // Contract exercises dynamic per-opcode Cheatcodes:
    // 1. vm.record()
    // 2. SSTORE(7, 0x1111) + SLOAD(7)
    // 3. vm.pauseGasMetering() -> 150-iter loop -> vm.resumeGasMetering()
    // 4. vm.expectRevert() -> CALL(reverter_addr) (must succeed via expectRevert!)
    // 5. vm.accesses(main_addr) -> returns full ABI-encoded (bytes32[] reads, bytes32[] writes)
    let mut asm = MiniAsm::new();
    asm.emit_checked_call(CHEATCODE_ADDRESS, &ICheatcodeSubset::recordCall {}.abi_encode(), 0, 0);
    asm.push_u64(0x1111);
    asm.push_u64(7);
    asm.op(0x55); // SSTORE(7, 0x1111)
    asm.ops(&[0x60, 0x07, 0x54, 0x50]); // SLOAD(7); POP
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &ICheatcodeSubset::pauseGasMeteringCall {}.abi_encode(),
        0,
        0,
    );
    asm.emit_const_loop(150);
    asm.ops(&[0x60, 0x08, 0x55]); // SSTORE(8, sum)
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &ICheatcodeSubset::resumeGasMeteringCall {}.abi_encode(),
        0,
        0,
    );
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &ICheatcodeSubset::expectRevertCall {}.abi_encode(),
        0,
        0,
    );
    // CALL(gas, reverter_addr, 0, 0, 0, 0, 0) — expectRevert turns this revert into success=1.
    asm.ops(&[0x5f, 0x5f, 0x5f, 0x5f, 0x5f]);
    asm.push_addr(reverter_addr);
    asm.ops(&[0x5a, 0xf1]);
    asm.emit_require_nonzero();
    // Call vm.accesses(main_addr) and return full returndata via RETURNDATACOPY.
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &ICheatcodeSubset::accessesCall { target: main_addr }.abi_encode(),
        0,
        0,
    );
    // RETURNDATASIZE; PUSH0; PUSH0; RETURNDATACOPY; RETURNDATASIZE; PUSH0; RETURN
    asm.ops(&[0x3d, 0x5f, 0x5f, 0x3e, 0x3d, 0x5f, 0xf3]);
    let main_code = Bytecode::new_raw(asm.finish());

    let mut interp_exec = make_executor(None, false);
    interp_exec.set_code(main_addr, main_code.clone()).unwrap();
    interp_exec.set_code(reverter_addr, reverter_code.clone()).unwrap();
    let mut interp_results = Vec::new();
    for _ in 0..4 {
        let res = interp_exec.transact_raw(CALLER, main_addr, Bytes::new(), U256::ZERO).unwrap();
        assert!(!res.reverted, "interpreter dynamic stepping contract reverted: {res:?}");
        assert!(!res.result.is_empty(), "expected non-empty vm.accesses() return data");
        interp_results.push((res.result, res.gas_used));
    }

    for (unit, policy) in [
        (JitCompileUnit::Function, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Contract, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Contract, JitCompilePolicy::Immediate),
    ] {
        let jit = SharedJitRunner::from_config(&JitConfig {
            enabled: true,
            unit,
            policy,
            cache_mb: Some(32),
        });
        let mut jit_exec = make_executor(jit, false);
        jit_exec.set_code(main_addr, main_code.clone()).unwrap();
        jit_exec.set_code(reverter_addr, reverter_code.clone()).unwrap();

        for (iter, (expected_ret, expected_gas)) in interp_results.iter().enumerate() {
            let res = jit_exec.transact_raw(CALLER, main_addr, Bytes::new(), U256::ZERO).unwrap();
            assert!(
                !res.reverted,
                "JIT ({unit:?}, {policy:?}) dynamic stepping iter {iter} reverted: {res:?}"
            );
            assert_eq!(
                &res.result, expected_ret,
                "vm.accesses() mismatch for ({unit:?}, {policy:?}) iter {iter}"
            );
            assert_eq!(
                res.gas_used, *expected_gas,
                "pauseGasMetering/expectRevert gas mismatch for ({unit:?}, {policy:?}) iter {iter}"
            );
        }
    }

    // Verify `-vvvv` step tracing (`with_calls(true).with_all_steps(true)`) bypasses native JIT
    // even when a warm compiled program is already cached, while producing identical output & steps.
    let trace_target = Address::repeat_byte(0x82);
    let trace_code = Bytecode::new_raw(build_loop_and_warp_contract(55_555));
    let trace_calldata = Bytes::from(U256::from(80u64).to_be_bytes_vec());
    let trace_reqs = TraceRequirements::none().with_calls(true).with_all_steps(true);

    let mut interp_trace_exec = make_executor_with_traces(None, false, trace_reqs);
    interp_trace_exec.set_code(trace_target, trace_code.clone()).unwrap();
    let interp_trace_res = interp_trace_exec
        .call_raw(CALLER, trace_target, trace_calldata.clone(), U256::ZERO)
        .unwrap();
    assert!(!interp_trace_res.reverted);
    let interp_step_count: usize = interp_trace_res
        .traces
        .as_ref()
        .expect("expected step traces")
        .arena
        .nodes()
        .iter()
        .map(|n| n.trace.steps.len())
        .sum();
    assert!(interp_step_count > 100, "expected rich step trace, got {interp_step_count}");

    for (unit, policy) in [
        (JitCompileUnit::Function, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Contract, JitCompilePolicy::Immediate),
    ] {
        let Some(jit) = SharedJitRunner::from_config(&JitConfig {
            enabled: true,
            unit,
            policy,
            cache_mb: Some(32),
        }) else {
            continue;
        };
        // Warm the cache first without step tracing.
        let mut warm_exec = make_executor(Some(jit.clone()), false);
        warm_exec.set_code(trace_target, trace_code.clone()).unwrap();
        for _ in 0..4 {
            let _ = warm_exec
                .call_raw(CALLER, trace_target, trace_calldata.clone(), U256::ZERO)
                .unwrap();
        }
        let native_before = jit.stats().frames_executed_native;
        assert!(native_before > 0, "expected warmed native execution before step-trace check");

        // Now execute with `-vvvv` step tracing enabled.
        let mut traced_exec = make_executor_with_traces(Some(jit.clone()), false, trace_reqs);
        traced_exec.set_code(trace_target, trace_code.clone()).unwrap();
        let traced_res =
            traced_exec.call_raw(CALLER, trace_target, trace_calldata.clone(), U256::ZERO).unwrap();
        assert!(!traced_res.reverted);
        assert_eq!(traced_res.result, interp_trace_res.result);
        assert_eq!(traced_res.gas_used, interp_trace_res.gas_used);
        let jit_step_count: usize = traced_res
            .traces
            .as_ref()
            .expect("expected step traces under JIT")
            .arena
            .nodes()
            .iter()
            .map(|n| n.trace.steps.len())
            .sum();
        assert_eq!(jit_step_count, interp_step_count, "step trace count mismatch");
        assert_eq!(
            jit.stats().frames_executed_native,
            native_before,
            "step-traced frame must execute in interpreter, not native JIT"
        );
    }
}
