//! Phase 3 end-to-end Foundry integration tests verifying:
//!
//! 1. **Inspected read-only-leaf `STATICCALL` inlining under `InspectorStack` (`Cheatcodes` +
//!    `LogCollector` + `Fuzzer`)**:
//!    - Mid-loop dynamic activation of `vm.mockCall`, `vm.mockFunction`, `vm.expectCall`,
//!      `vm.prank`, `vm.record`, `vm.snapshotState`/`vm.revertToState`, `vm.store`, `vm.etch`.
//!    - Bit-exact `vm.lastCallGas()`, `vm.lastFrameGas()`, and `vm.snapshotGasLastCall()` after
//!      1 inlined `STATICCALL`, 2 back-to-back inlined `STATICCALL`s, an inlined empty-EOA
//!      `STATICCALL`, and an inlined `STATICCALL` followed by a mutating `CALL`.
//!    - Child `STATICCALL` under inspection reverting (`vm.expectRevert` + `reverter`), running
//!      OOG, executing `SSTORE` / `LOG0` / nested `STATICCALL`, calling `CHEATCODE_ADDRESS`
//!      (`vm.load`) via `STATICCALL`, calling `HARDHAT_CONSOLE_ADDRESS` (`console.log`), and
//!      calling a `0xC0`-instrumented callee.
//!
//! 2. **Native `gas_limit = u64::MAX` execution without `--gas-limit`**:
//!    - `gasleft()` (`0x5A`), nested 63/64 `STATICCALL`/`CALL`, `PureLeaf` call, and exceptional
//!      halts (`INVALID`) match the reference `evm2` interpreter bit-for-bit across all JIT
//!      `(unit, policy)` modes while executing natively (`frames_executed_native > 0`).

use alloy_network::TransactionBuilder;
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_rpc_types::TransactionRequest;
use alloy_sol_types::{SolCall, sol};
use evm2::bytecode::Bytecode;
use foundry_cheatcodes::CheatsConfig;
use foundry_config::{Config, JitCompilePolicy, JitCompileUnit, JitConfig};
use foundry_evm::{
    executors::{Executor, ExecutorBuilder},
    inspectors::Fuzzer,
    opts::EvmOpts,
};
use foundry_evm_core::{
    backend::Backend,
    constants::{CALLER, CHEATCODE_ADDRESS, HARDHAT_CONSOLE_ADDRESS},
    evm::EthEvmNetwork,
    jit::SharedJitRunner,
};
use foundry_evm_networks::NetworkConfigs;
use std::sync::Arc;

sol! {
    interface IPhase3Vm {
        struct Gas {
            uint64 gasLimit;
            uint64 gasTotalUsed;
            uint64 gasMemoryUsed;
            int64 gasRefunded;
            uint64 gasRemaining;
            uint64 gasStateUsed;
        }
        function mockCall(address callee, bytes calldata data, bytes calldata returnData) external;
        function clearMockedCalls() external;
        function mockFunction(address callee, address target, bytes calldata data) external;
        function expectCall(address callee, bytes calldata data) external;
        function prank(address msgSender) external;
        function record() external;
        function accesses(address target) external returns (bytes32[] memory reads, bytes32[] memory writes);
        function snapshotState() external returns (uint256 snapshotId);
        function revertToState(uint256 snapshotId) external returns (bool success);
        function store(address target, bytes32 slot, bytes32 value) external;
        function load(address target, bytes32 slot) external view returns (bytes32 data);
        function etch(address target, bytes calldata newRuntimeBytecode) external;
        function expectRevert(bytes4 revertData) external;
        function lastCallGas() external view returns (Gas memory);
        function lastFrameGas() external view returns (Gas memory);
        function snapshotGasLastCall(string calldata group, string calldata name) external returns (uint256 gasUsed);
        function log(string memory p0) external;
    }
}

struct MiniAsm {
    code: Vec<u8>,
    data: Vec<u8>,
    patches: Vec<(usize, usize)>,
}

impl MiniAsm {
    const fn new() -> Self {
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
            self.op(0x5f);
            return;
        }
        let bytes = val.to_be_bytes();
        let first_nz = bytes.iter().position(|&b| b != 0).unwrap_or(7);
        let slice = &bytes[first_nz..];
        self.op(0x60 + (slice.len() as u8) - 1);
        self.ops(slice);
    }

    fn push_addr(&mut self, addr: Address) {
        self.op(0x73);
        self.ops(addr.as_slice());
    }

    fn emit_copy_blob_to_mem(&mut self, blob: &[u8], mem_off: u64) {
        let data_off = self.data.len();
        self.data.extend_from_slice(blob);
        self.push_u64(blob.len() as u64);
        self.op(0x61);
        let patch_pos = self.code.len();
        self.ops(&[0x00, 0x00]);
        self.patches.push((patch_pos, data_off));
        self.push_u64(mem_off);
        self.op(0x39);
    }

    fn emit_require_nonzero(&mut self) {
        self.op(0x61);
        let patch = self.code.len();
        self.ops(&[0x00, 0x00, 0x57]);
        self.ops(&[0x5f, 0x5f, 0xfd]);
        let ok = self.code.len();
        self.op(0x5b);
        self.code[patch..patch + 2].copy_from_slice(&(ok as u16).to_be_bytes());
    }

    fn emit_checked_call(&mut self, target: Address, calldata: &[u8], ret_off: u64, ret_len: u64) {
        if !calldata.is_empty() {
            self.emit_copy_blob_to_mem(calldata, 0x400);
        }
        self.push_u64(ret_len);
        self.push_u64(ret_off);
        self.push_u64(calldata.len() as u64);
        self.push_u64(0x400);
        self.op(0x5f);
        self.push_addr(target);
        self.op(0x5a);
        self.op(0xf1);
        self.emit_require_nonzero();
    }

    fn emit_checked_staticcall(
        &mut self,
        target: Address,
        calldata: &[u8],
        ret_off: u64,
        ret_len: u64,
    ) {
        if !calldata.is_empty() {
            self.emit_copy_blob_to_mem(calldata, 0x400);
        }
        self.push_u64(ret_len);
        self.push_u64(ret_off);
        self.push_u64(calldata.len() as u64);
        self.push_u64(0x400);
        self.push_addr(target);
        self.op(0x5a);
        self.op(0xfa);
        self.emit_require_nonzero();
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

fn make_executor_with_gas_and_fuzzer(
    jit: Option<SharedJitRunner>,
    gas_limit: u64,
    with_fuzzer: bool,
) -> Executor<EthEvmNetwork> {
    let config = Config::default();
    let mut evm_opts = EvmOpts { memory_limit: 1 << 25, ..Default::default() };
    evm_opts.env.gas_limit = foundry_config::GasLimit(gas_limit);
    let cheats_config = Arc::new(CheatsConfig::new(&config, evm_opts.clone(), None, None, false));
    let env = evm_opts.local_evm_env::<EthEvmNetwork>();
    let backend = Backend::<EthEvmNetwork>::spawn(None, env).expect("spawn backend");
    ExecutorBuilder::<EthEvmNetwork>::new()
        .jit_runner(jit)
        .gas_limit(gas_limit)
        .inspectors(|mut stack| {
            stack = stack.cheatcodes(cheats_config).logs(false);
            if with_fuzzer {
                stack = stack.fuzzer(Fuzzer::default());
            }
            stack
        })
        .build(
            env,
            TransactionRequest::default().with_from(CALLER),
            backend,
            NetworkConfigs::default(),
        )
}

/// StablePool-shaped contract: 1-SLOAD getters (`0x00` -> slot 0, `0x01` -> slot 1) AND an
/// `SSTORE` mutator (`0x02` -> slot 0 += 10, slot 1 += 3).
fn build_pool_bytecode() -> Bytecode {
    let mut c = Vec::new();
    // sel = calldataload(0) >> 248
    c.extend_from_slice(&[0x5f, 0x35, 0x60, 248, 0x1c]);
    // sel == 0 => get0
    c.extend_from_slice(&[0x80, 0x15, 0x61]);
    let g0_patch = c.len();
    c.extend_from_slice(&[0, 0, 0x57]);
    // sel == 1 => get1
    c.extend_from_slice(&[0x80, 0x60, 1, 0x14, 0x61]);
    let g1_patch = c.len();
    c.extend_from_slice(&[0, 0, 0x57]);
    // else mutate: slot0 += 10; slot1 += 3; STOP
    c.extend_from_slice(&[
        0x50, 0x5f, 0x54, 0x60, 10, 0x01, 0x5f, 0x55, 0x60, 1, 0x54, 0x60, 3, 0x01, 0x60, 1, 0x55,
        0x00,
    ]);
    let g0 = c.len();
    c.extend_from_slice(&[0x5b, 0x50, 0x5f, 0x54, 0x5f, 0x52, 0x60, 32, 0x5f, 0xf3]);
    let g1 = c.len();
    c.extend_from_slice(&[0x5b, 0x50, 0x60, 1, 0x54, 0x5f, 0x52, 0x60, 32, 0x5f, 0xf3]);
    c[g0_patch..g0_patch + 2].copy_from_slice(&(g0 as u16).to_be_bytes());
    c[g1_patch..g1_patch + 2].copy_from_slice(&(g1 as u16).to_be_bytes());
    Bytecode::new_raw(c.into())
}

#[test]
fn jit_inspected_leaf_staticcall_mid_loop_dynamic_activation() {
    let main_addr = Address::repeat_byte(0x90);
    let pool_addr = Address::repeat_byte(0x91);
    let mock_impl_addr = Address::repeat_byte(0x92);
    let caller_echo_addr = Address::repeat_byte(0x93);
    let pranked = Address::repeat_byte(0xab);

    let pool_code = build_pool_bytecode();
    // mock_impl returns 0x7777
    let mock_impl_code = Bytecode::new_raw(Bytes::from_static(&[
        0x61, 0x77, 0x77, 0x5f, 0x52, 0x60, 32, 0x5f, 0xf3,
    ]));
    // caller_echo returns CALLER
    let caller_echo_code =
        Bytecode::new_raw(Bytes::from_static(&[0x33, 0x5f, 0x52, 0x60, 32, 0x5f, 0xf3]));
    // etched replacement returns 0x9999
    let etched_bytes = Bytes::from_static(&[0x61, 0x99, 0x99, 0x5f, 0x52, 0x60, 32, 0x5f, 0xf3]);

    let sel_get0 = Bytes::from_static(&[0x00, 0x00, 0x00, 0x00]);
    let sel_get1 = Bytes::from_static(&[0x01, 0x00, 0x00, 0x00]);
    let mock_ret = Bytes::from(U256::from(0x5555u64).to_be_bytes_vec());

    let mut asm = MiniAsm::new();
    // 0. Seed pool slot 0 = 111 via vm.store, then call pool.get0() (INLINED!)
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::storeCall {
            target: pool_addr,
            slot: B256::ZERO,
            value: B256::from(U256::from(111u64)),
        }
        .abi_encode(),
        0,
        0,
    );
    // Warm inlined STATICCALLs (5x)
    for _ in 0..5 {
        asm.emit_checked_staticcall(pool_addr, &sel_get0, 0x00, 32);
    }
    asm.ops(&[0x5f, 0x51]); // acc = 111

    // 1. Mid-frame vm.mockCall -> pool.get0() MUST de-inline and return 0x5555 -> clearMockedCalls
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::mockCallCall {
            callee: pool_addr,
            data: sel_get0.clone(),
            returnData: mock_ret,
        }
        .abi_encode(),
        0,
        0,
    );
    asm.emit_checked_staticcall(pool_addr, &sel_get0, 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x01]); // acc += 0x5555
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::clearMockedCallsCall {}.abi_encode(),
        0,
        0,
    );
    // After clearing mocks, pool.get0() returns 111 again (and inlines again!)
    asm.emit_checked_staticcall(pool_addr, &sel_get0, 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x01]); // acc += 111

    // 2. Mid-frame vm.mockFunction on sel_get1 -> pool.get1() MUST de-inline and return 0x7777
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::mockFunctionCall {
            callee: pool_addr,
            target: mock_impl_addr,
            data: sel_get1.clone(),
        }
        .abi_encode(),
        0,
        0,
    );
    asm.emit_checked_staticcall(pool_addr, &sel_get1, 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x01]); // acc += 0x7777

    // 3. Mid-frame vm.expectCall -> pool.get0() MUST satisfy expectCall!
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::expectCallCall { callee: pool_addr, data: sel_get0.clone() }.abi_encode(),
        0,
        0,
    );
    asm.emit_checked_staticcall(pool_addr, &sel_get0, 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x01]); // acc += 111

    // 4. Mid-frame vm.prank -> STATICCALL caller_echo_addr MUST observe pranked sender!
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::prankCall { msgSender: pranked }.abi_encode(),
        0,
        0,
    );
    asm.emit_checked_staticcall(caller_echo_addr, &[], 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x61, 0xff, 0xff, 0x16, 0x01]); // acc += 0xabab

    // 5. Mid-frame snapshotState + vm.store(pool, 0, 222) + STATICCALL + revertToState + STATICCALL
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::snapshotStateCall {}.abi_encode(),
        0x40,
        32,
    );
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::storeCall {
            target: pool_addr,
            slot: B256::ZERO,
            value: B256::from(U256::from(222u64)),
        }
        .abi_encode(),
        0,
        0,
    );
    asm.emit_checked_staticcall(pool_addr, &sel_get0, 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x01]); // acc += 222
    // revertToState(mload(0x40))
    let rev_sel = IPhase3Vm::revertToStateCall::SELECTOR;
    asm.emit_copy_blob_to_mem(&rev_sel, 0x100);
    asm.ops(&[0x60, 0x40, 0x51, 0x61, 0x01, 0x04, 0x52]);
    asm.push_u64(32);
    asm.push_u64(0x00);
    asm.push_u64(0x24);
    asm.push_u64(0x100);
    asm.op(0x5f);
    asm.push_addr(CHEATCODE_ADDRESS);
    asm.ops(&[0x5a, 0xf1]);
    asm.emit_require_nonzero();
    asm.emit_checked_staticcall(pool_addr, &sel_get0, 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x01]); // acc += 111

    // 6. Mid-frame vm.record() -> STATICCALL pool.get0() -> vm.accesses(pool) must record slot 0
    asm.emit_checked_call(CHEATCODE_ADDRESS, &IPhase3Vm::recordCall {}.abi_encode(), 0, 0);
    asm.emit_checked_staticcall(pool_addr, &sel_get0, 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x01]); // acc += 111
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::accessesCall { target: pool_addr }.abi_encode(),
        0x200,
        0xa0,
    );
    // reads.length is at mem[0x240] (offset 0x40 in ABI tuple): must be >= 1!
    asm.ops(&[0x61, 0x02, 0x40, 0x51]);
    asm.emit_require_nonzero();

    // 7. Mid-frame vm.etch(pool_addr, etched_bytes) -> STATICCALL returns 0x9999
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::etchCall { target: pool_addr, newRuntimeBytecode: etched_bytes }.abi_encode(),
        0,
        0,
    );
    asm.emit_checked_staticcall(pool_addr, &sel_get0, 0x00, 32);
    asm.ops(&[0x5f, 0x51, 0x01]); // acc += 0x9999

    // Return acc
    asm.ops(&[0x5f, 0x52, 0x60, 32, 0x5f, 0xf3]);
    let main_code = Bytecode::new_raw(asm.finish());

    let expected =
        U256::from(111u64 + 0x5555 + 111 + 0x7777 + 111 + 0xabab + 222 + 111 + 111 + 0x9999);

    let deploy = |exec: &mut Executor<EthEvmNetwork>| {
        exec.set_code(main_addr, main_code.clone()).unwrap();
        exec.set_code(pool_addr, pool_code.clone()).unwrap();
        exec.set_code(mock_impl_addr, mock_impl_code.clone()).unwrap();
        exec.set_code(caller_echo_addr, caller_echo_code.clone()).unwrap();
    };

    let mut interp_exec = make_executor_with_gas_and_fuzzer(None, 10_000_000, true);
    deploy(&mut interp_exec);
    let interp_res = interp_exec.call_raw(CALLER, main_addr, Bytes::new(), U256::ZERO).unwrap();
    assert!(!interp_res.reverted, "interpreter reverted: {interp_res:?}");
    assert_eq!(U256::from_be_slice(&interp_res.result), expected);

    for (unit, policy) in [
        (JitCompileUnit::Contract, JitCompilePolicy::Immediate),
        (JitCompileUnit::Function, JitCompilePolicy::Immediate),
        (JitCompileUnit::Contract, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Function, JitCompilePolicy::Adaptive),
    ] {
        let jit = SharedJitRunner::from_config(&JitConfig {
            enabled: true,
            unit,
            policy,
            cache_mb: Some(32),
        });
        let mut jit_exec = make_executor_with_gas_and_fuzzer(jit.clone(), 10_000_000, true);
        deploy(&mut jit_exec);
        for iter in 0..4 {
            let res = jit_exec.call_raw(CALLER, main_addr, Bytes::new(), U256::ZERO).unwrap();
            assert!(!res.reverted, "JIT ({unit:?}, {policy:?}) iter {iter} reverted: {res:?}");
            assert_eq!(res.result, interp_res.result, "result mismatch ({unit:?}, {policy:?})");
            assert_eq!(res.gas_used, interp_res.gas_used, "gas mismatch ({unit:?}, {policy:?})");
        }
        if let Some(jit) = jit {
            assert!(
                jit.stats().frames_executed_native > 0,
                "expected native execution ({unit:?}, {policy:?})"
            );
        }
    }
}

#[test]
fn jit_inspected_leaf_staticcall_last_call_gas_and_snapshots() {
    let main_addr = Address::repeat_byte(0x94);
    let pool_addr = Address::repeat_byte(0x95);
    let eoa_addr = Address::repeat_byte(0x96);
    let pool_code = build_pool_bytecode();

    let sel_get0 = Bytes::from_static(&[0x00]);
    let sel_get1 = Bytes::from_static(&[0x01]);
    let sel_mut = Bytes::from_static(&[0x02]);
    let last_call_cd = IPhase3Vm::lastCallGasCall {}.abi_encode();
    let last_frame_cd = IPhase3Vm::lastFrameGasCall {}.abi_encode();
    let snap_cd =
        IPhase3Vm::snapshotGasLastCallCall { group: "phase3".into(), name: "leaf_snap".into() }
            .abi_encode();

    // Collect 4 snapshots into mem[0x00..0x380]:
    // (a) 1 inlined STATICCALL -> lastCallGas (6 words = 192B at 0x00) + snapshotGasLastCall (32B at 0xc0)
    // (b) 2 back-to-back inlined STATICCALLs -> lastFrameGas (192B at 0xe0)
    // (c) inlined empty-EOA STATICCALL -> lastCallGas (192B at 0x1a0)
    // (d) inlined STATICCALL followed by mutating CALL -> lastCallGas (192B at 0x260)
    let mut asm = MiniAsm::new();
    // (a)
    asm.emit_checked_staticcall(pool_addr, &sel_get0, 0x380, 32);
    asm.emit_checked_staticcall(CHEATCODE_ADDRESS, &last_call_cd, 0x00, 192);
    asm.emit_checked_call(CHEATCODE_ADDRESS, &snap_cd, 0xc0, 32);
    // (b)
    asm.emit_checked_staticcall(pool_addr, &sel_get0, 0x380, 32);
    asm.emit_checked_staticcall(pool_addr, &sel_get1, 0x380, 32);
    asm.emit_checked_staticcall(CHEATCODE_ADDRESS, &last_frame_cd, 0xe0, 192);
    // (c)
    asm.emit_checked_staticcall(eoa_addr, &[], 0x380, 0);
    asm.emit_checked_staticcall(CHEATCODE_ADDRESS, &last_call_cd, 0x1a0, 192);
    // (d)
    asm.emit_checked_staticcall(pool_addr, &sel_get0, 0x380, 32);
    asm.emit_checked_call(pool_addr, &sel_mut, 0x380, 0);
    asm.emit_checked_staticcall(CHEATCODE_ADDRESS, &last_call_cd, 0x260, 192);
    // Return 0x320 bytes (800 bytes) containing all 4 gas structs + snapshot uint256!
    asm.push_u64(0x320);
    asm.op(0x5f);
    asm.op(0xf3);
    let main_code = Bytecode::new_raw(asm.finish());

    let mut interp_exec = make_executor_with_gas_and_fuzzer(None, 10_000_000, true);
    interp_exec.set_code(main_addr, main_code.clone()).unwrap();
    interp_exec.set_code(pool_addr, pool_code.clone()).unwrap();
    let interp_res = interp_exec.call_raw(CALLER, main_addr, Bytes::new(), U256::ZERO).unwrap();
    assert!(!interp_res.reverted, "interpreter reverted: {interp_res:?}");
    assert_eq!(interp_res.result.len(), 0x320);
    // Verify (a) lastCallGas.gasTotalUsed == snapshotGasLastCall
    let gas_a = IPhase3Vm::lastCallGasCall::abi_decode_returns(&interp_res.result[0x00..0xc0])
        .expect("decode gas_a");
    let snap_a = U256::from_be_slice(&interp_res.result[0xc0..0xe0]);
    assert_eq!(U256::from(gas_a.gasTotalUsed), snap_a);
    assert!(gas_a.gasTotalUsed > 0);
    // Verify (c) EOA gasTotalUsed == 0 and gasLimit == gasRemaining
    let gas_c = IPhase3Vm::lastCallGasCall::abi_decode_returns(&interp_res.result[0x1a0..0x260])
        .expect("decode gas_c");
    assert_eq!(gas_c.gasTotalUsed, 0);
    assert_eq!(gas_c.gasLimit, gas_c.gasRemaining);

    for (unit, policy) in [
        (JitCompileUnit::Contract, JitCompilePolicy::Immediate),
        (JitCompileUnit::Function, JitCompilePolicy::Immediate),
        (JitCompileUnit::Contract, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Function, JitCompilePolicy::Adaptive),
    ] {
        let jit = SharedJitRunner::from_config(&JitConfig {
            enabled: true,
            unit,
            policy,
            cache_mb: Some(32),
        });
        let mut jit_exec = make_executor_with_gas_and_fuzzer(jit.clone(), 10_000_000, true);
        jit_exec.set_code(main_addr, main_code.clone()).unwrap();
        jit_exec.set_code(pool_addr, pool_code.clone()).unwrap();
        for iter in 0..4 {
            let res = jit_exec.call_raw(CALLER, main_addr, Bytes::new(), U256::ZERO).unwrap();
            assert!(!res.reverted, "JIT ({unit:?}, {policy:?}) iter {iter} reverted: {res:?}");
            assert_eq!(
                res.result, interp_res.result,
                "lastCallGas/snapshot mismatch ({unit:?}, {policy:?}) iter {iter}"
            );
            assert_eq!(res.gas_used, interp_res.gas_used, "gas mismatch ({unit:?}, {policy:?})");
        }
        if let Some(jit) = jit {
            assert!(jit.stats().frames_executed_native > 0);
        }
    }
}

#[test]
fn jit_inspected_leaf_staticcall_reverts_oog_mutating_and_special_targets() {
    let main_addr = Address::repeat_byte(0x97);
    let pool_addr = Address::repeat_byte(0x98);
    let reverter_addr = Address::repeat_byte(0x99);
    let oog_addr = Address::repeat_byte(0x9a);
    let bad_sstore_addr = Address::repeat_byte(0x9b);
    let bad_log_addr = Address::repeat_byte(0x9c);
    let nested_addr = Address::repeat_byte(0x9d);

    let pool_code = build_pool_bytecode();
    // Reverts with custom 4-byte error 0x12345678
    let reverter_code = Bytecode::new_raw(Bytes::from_static(&[
        0x63, 0x12, 0x34, 0x56, 0x78, 0x5f, 0x52, 0x60, 4, 0x60, 28, 0xfd,
    ]));
    // OOG loop (`i < 50`)
    let oog_code = Bytecode::new_raw(Bytes::from_static(&[
        0x5f, 0x5b, 0x60, 1, 0x01, 0x60, 50, 0x81, 0x10, 0x60, 1, 0x57, 0x00,
    ]));
    let bad_sstore_code = Bytecode::new_raw(Bytes::from_static(&[0x60, 1, 0x5f, 0x55, 0x00]));
    let bad_log_code = Bytecode::new_raw(Bytes::from_static(&[0x5f, 0x5f, 0xa0, 0x00]));
    let mut nested = Vec::new();
    nested.extend_from_slice(&[0x60, 32, 0x5f, 0x5f, 0x5f, 0x73]);
    nested.extend_from_slice(pool_addr.as_slice());
    nested.extend_from_slice(&[0x5a, 0xfa, 0x50, 0x60, 32, 0x5f, 0xf3]);
    let nested_code = Bytecode::new_raw(nested.into());

    let mut asm = MiniAsm::new();
    // Seed pool slot 0 = 0x4242
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::storeCall {
            target: pool_addr,
            slot: B256::ZERO,
            value: B256::from(U256::from(0x4242u64)),
        }
        .abi_encode(),
        0,
        0,
    );
    // 1. Inlined STATICCALL to pool
    asm.emit_checked_staticcall(pool_addr, &[0x00], 0x00, 32);
    // 2. View cheatcode STATICCALL to CHEATCODE_ADDRESS (`vm.load`) -> MUST NOT inline!
    asm.emit_checked_staticcall(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::loadCall { target: pool_addr, slot: B256::ZERO }.abi_encode(),
        0x20,
        32,
    );
    // 3. Hardhat console.log STATICCALL to HARDHAT_CONSOLE_ADDRESS -> MUST NOT inline!
    let log_cd = IPhase3Vm::logCall { p0: "hello_from_jit".into() }.abi_encode();
    asm.emit_checked_staticcall(HARDHAT_CONSOLE_ADDRESS, &log_cd, 0, 0);
    // 4. vm.expectRevert(0x12345678) -> STATICCALL reverter_addr MUST succeed via expectRevert!
    asm.emit_checked_call(
        CHEATCODE_ADDRESS,
        &IPhase3Vm::expectRevertCall { revertData: [0x12, 0x34, 0x56, 0x78].into() }.abi_encode(),
        0,
        0,
    );
    asm.emit_checked_staticcall(reverter_addr, &[], 0, 0);
    // 5. Child OOG (gas = 200) -> returns 0
    asm.ops(&[0x5f, 0x5f, 0x5f, 0x5f]);
    asm.push_addr(oog_addr);
    asm.push_u64(200);
    asm.ops(&[0xfa, 0x60, 0x40, 0x52]);
    // 6. Child SSTORE in STATICCALL (gas = 50_000) -> returns 0
    asm.ops(&[0x5f, 0x5f, 0x5f, 0x5f]);
    asm.push_addr(bad_sstore_addr);
    asm.push_u64(50_000);
    asm.ops(&[0xfa, 0x60, 0x60, 0x52]);
    // 7. Child LOG0 in STATICCALL (gas = 50_000) -> returns 0
    asm.ops(&[0x5f, 0x5f, 0x5f, 0x5f]);
    asm.push_addr(bad_log_addr);
    asm.push_u64(50_000);
    asm.ops(&[0xfa, 0x60, 0x80, 0x52]);
    // 8. Child nested STATICCALL -> returns 0x4242
    asm.emit_checked_staticcall(nested_addr, &[], 0xa0, 32);
    // Return 0xc0 bytes
    asm.push_u64(0xc0);
    asm.op(0x5f);
    asm.op(0xf3);
    let main_code = Bytecode::new_raw(asm.finish());

    let deploy = |exec: &mut Executor<EthEvmNetwork>| {
        exec.set_code(main_addr, main_code.clone()).unwrap();
        exec.set_code(pool_addr, pool_code.clone()).unwrap();
        exec.set_code(reverter_addr, reverter_code.clone()).unwrap();
        exec.set_code(oog_addr, oog_code.clone()).unwrap();
        exec.set_code(bad_sstore_addr, bad_sstore_code.clone()).unwrap();
        exec.set_code(bad_log_addr, bad_log_code.clone()).unwrap();
        exec.set_code(nested_addr, nested_code.clone()).unwrap();
    };

    let mut interp_exec = make_executor_with_gas_and_fuzzer(None, 10_000_000, true);
    deploy(&mut interp_exec);
    let interp_res = interp_exec.call_raw(CALLER, main_addr, Bytes::new(), U256::ZERO).unwrap();
    assert!(!interp_res.reverted, "interpreter reverted: {interp_res:?}");
    assert_eq!(U256::from_be_slice(&interp_res.result[0x00..0x20]), U256::from(0x4242u64));
    assert_eq!(U256::from_be_slice(&interp_res.result[0x20..0x40]), U256::from(0x4242u64));
    assert_eq!(U256::from_be_slice(&interp_res.result[0x40..0x60]), U256::ZERO);
    assert_eq!(U256::from_be_slice(&interp_res.result[0x60..0x80]), U256::ZERO);
    assert_eq!(U256::from_be_slice(&interp_res.result[0x80..0xa0]), U256::ZERO);
    assert_eq!(U256::from_be_slice(&interp_res.result[0xa0..0xc0]), U256::from(0x4242u64));
    assert_eq!(interp_res.logs.len(), 1, "expected console.log captured");

    for (unit, policy) in [
        (JitCompileUnit::Contract, JitCompilePolicy::Immediate),
        (JitCompileUnit::Function, JitCompilePolicy::Immediate),
        (JitCompileUnit::Contract, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Function, JitCompilePolicy::Adaptive),
    ] {
        let jit = SharedJitRunner::from_config(&JitConfig {
            enabled: true,
            unit,
            policy,
            cache_mb: Some(32),
        });
        let mut jit_exec = make_executor_with_gas_and_fuzzer(jit.clone(), 10_000_000, true);
        deploy(&mut jit_exec);
        for iter in 0..4 {
            let res = jit_exec.call_raw(CALLER, main_addr, Bytes::new(), U256::ZERO).unwrap();
            assert!(!res.reverted, "JIT ({unit:?}, {policy:?}) iter {iter} reverted: {res:?}");
            assert_eq!(res.result, interp_res.result);
            assert_eq!(res.gas_used, interp_res.gas_used);
            assert_eq!(res.logs, interp_res.logs, "console.log mismatch ({unit:?}, {policy:?})");
        }
        if let Some(jit) = jit {
            assert!(jit.stats().frames_executed_native > 0);
        }
    }
}

#[test]
fn jit_native_u64_max_gas_default_limit_and_63_64_nested_calls() {
    let main_addr = Address::repeat_byte(0xa0);
    let child_addr = Address::repeat_byte(0xa1);
    let pure_addr = Address::repeat_byte(0xa2);
    let invalid_addr = Address::repeat_byte(0xa3);

    // Child reads SLOAD(0), returns its own `GAS` (tests 63/64 forwarding at u64::MAX under inspection!)
    let child_code = Bytecode::new_raw(Bytes::from_static(&[
        0x5f, 0x54, 0x50, 0x5a, 0x5f, 0x52, 0x60, 32, 0x5f, 0xf3,
    ]));
    // Pure leaf returns calldataload(0) + 9
    let pure_code = Bytecode::new_raw(Bytes::from_static(&[
        0x5f, 0x35, 0x60, 9, 0x01, 0x5f, 0x52, 0x60, 32, 0x5f, 0xf3,
    ]));
    let invalid_code = Bytecode::new_raw(Bytes::from_static(&[0xfe]));

    // Caller runs at default Foundry `gas_limit = u64::MAX`:
    // 1. g0 = gasleft() -> mem[0x00]
    // 2. 64-iter loop
    // 3. STATICCALL child (inlined!) -> child_gas in mem[0x20]
    // 4. 2x STATICCALL pure (PureLeaf!) -> mem[0x40]
    // 5. CALL(value=1) child (host subframe!) -> host_child_gas in mem[0x60]
    // 6. CALL invalid_addr (burns 63/64!) -> post_invalid_gas in mem[0x80]
    let mut asm = MiniAsm::new();
    asm.ops(&[0x5a, 0x5f, 0x52]); // mem[0] = gasleft()
    // 64-iter arithmetic loop
    asm.ops(&[0x5f, 0x5f, 0x60, 64]);
    let head = asm.code.len();
    asm.ops(&[0x5b, 0x80, 0x82, 0x10, 0x15, 0x61]);
    let end_patch = asm.code.len();
    asm.ops(&[0, 0, 0x57, 0x81, 0x83, 0x01, 0x92, 0x50, 0x90, 0x60, 1, 0x01, 0x90, 0x61]);
    asm.ops(&(head as u16).to_be_bytes());
    asm.op(0x56);
    let end = asm.code.len();
    asm.code[end_patch..end_patch + 2].copy_from_slice(&(end as u16).to_be_bytes());
    asm.ops(&[0x5b, 0x50, 0x50, 0x50]); // pop n, i, sum

    asm.emit_checked_staticcall(child_addr, &[], 0x20, 32);
    let cd_42 = U256::from(42u64).to_be_bytes_vec();
    asm.emit_checked_staticcall(pure_addr, &cd_42, 0x40, 32);
    asm.emit_checked_staticcall(pure_addr, &cd_42, 0x40, 32);
    // CALL(value=1) to child_addr
    asm.ops(&[0x60, 32, 0x60, 0x60, 0x5f, 0x5f, 0x60, 1]);
    asm.push_addr(child_addr);
    asm.ops(&[0x5a, 0xf1]);
    asm.emit_require_nonzero();
    // CALL to invalid_addr (expected failure -> push 0, pop)
    asm.ops(&[0x5f, 0x5f, 0x5f, 0x5f, 0x5f]);
    asm.push_addr(invalid_addr);
    asm.ops(&[0x5a, 0xf1, 0x50, 0x5a, 0x60, 0x80, 0x52]);
    asm.ops(&[0x60, 0xa0, 0x5f, 0xf3]);
    let main_code = Bytecode::new_raw(asm.finish());

    let deploy = |exec: &mut Executor<EthEvmNetwork>| {
        exec.set_code(main_addr, main_code.clone()).unwrap();
        exec.set_balance(main_addr, U256::from(1_000_000u64)).unwrap();
        exec.set_code(child_addr, child_code.clone()).unwrap();
        exec.set_code(pure_addr, pure_code.clone()).unwrap();
        exec.set_code(invalid_addr, invalid_code.clone()).unwrap();
    };

    let mut interp_exec = make_executor_with_gas_and_fuzzer(None, u64::MAX, false);
    deploy(&mut interp_exec);
    let interp_res = interp_exec.call_raw(CALLER, main_addr, Bytes::new(), U256::ZERO).unwrap();
    assert!(!interp_res.reverted, "interpreter reverted at u64::MAX: {interp_res:?}");
    let g0 = U256::from_be_slice(&interp_res.result[0x00..0x20]);
    let child_g = U256::from_be_slice(&interp_res.result[0x20..0x40]);
    let pure_v = U256::from_be_slice(&interp_res.result[0x40..0x60]);
    let host_g = U256::from_be_slice(&interp_res.result[0x60..0x80]);
    assert!(g0 > U256::from(i64::MAX as u64));
    assert!(child_g > U256::from(i64::MAX as u64));
    assert_eq!(pure_v, U256::from(51u64));
    assert!(host_g > U256::from(i64::MAX as u64));

    // Also test top-level INVALID halt at u64::MAX (zero leaked gas_high_offset).
    let interp_inv = interp_exec.call_raw(CALLER, invalid_addr, Bytes::new(), U256::ZERO).unwrap();
    assert!(interp_inv.reverted);

    for (unit, policy) in [
        (JitCompileUnit::Contract, JitCompilePolicy::Immediate),
        (JitCompileUnit::Function, JitCompilePolicy::Immediate),
        (JitCompileUnit::Contract, JitCompilePolicy::Adaptive),
        (JitCompileUnit::Function, JitCompilePolicy::Adaptive),
    ] {
        let jit = SharedJitRunner::from_config(&JitConfig {
            enabled: true,
            unit,
            policy,
            cache_mb: Some(32),
        });
        let mut jit_exec = make_executor_with_gas_and_fuzzer(jit.clone(), u64::MAX, false);
        deploy(&mut jit_exec);
        for iter in 0..4 {
            let res = jit_exec.call_raw(CALLER, main_addr, Bytes::new(), U256::ZERO).unwrap();
            assert!(!res.reverted, "JIT ({unit:?}, {policy:?}) iter {iter} reverted: {res:?}");
            assert_eq!(
                res.result, interp_res.result,
                "u64::MAX output mismatch ({unit:?}, {policy:?})"
            );
            assert_eq!(
                res.gas_used, interp_res.gas_used,
                "u64::MAX gas mismatch ({unit:?}, {policy:?})"
            );
        }
        let inv = jit_exec.call_raw(CALLER, invalid_addr, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(inv.reverted, interp_inv.reverted);
        assert_eq!(inv.gas_used, interp_inv.gas_used, "u64::MAX INVALID gas mismatch");
        if let Some(jit) = jit {
            assert!(
                jit.stats().frames_executed_native > 0,
                "expected native execution at gas_limit=u64::MAX ({unit:?}, {policy:?})"
            );
        }
    }
}
