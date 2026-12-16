//! Native EVM JIT runner integration for Foundry.
//!
//! Wraps [`evm2_myelin::MyelinRunner`] behind the optional `jit` Cargo feature so all Foundry
//! tools (`forge`, `anvil`, `cast`, `chisel`) can share a single process/session-wide JIT code
//! cache without duplicating compilation across transactions, tests, or worker threads.

use foundry_config::JitConfig;
#[cfg(feature = "jit")]
use foundry_config::{JitCompilePolicy, JitCompileUnit};
#[cfg(feature = "jit")]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Snapshot of runtime counters recorded by [`SharedJitRunner`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JitStats {
    /// Total frames observed by the JIT runner.
    pub frames_seen: u64,
    /// Frames executed natively by compiled machine code.
    pub frames_executed_native: u64,
    /// New bytecode units compiled during execution.
    pub frames_compiled: u64,
    /// Frames hitting an already-compiled native cache entry.
    pub frames_cache_hits: u64,
    /// Compilation attempts that fell back cleanly to the interpreter.
    pub frames_compile_failed: u64,
    /// Frames dispatched to the interpreter (cold threshold, stepping inspector, unsupported spec).
    pub frames_fallback: u64,
    /// Frames that began in native code and handed off mid-frame to the interpreter.
    pub frames_mid_fallback: u64,
    /// Number of cached compiled programs currently resident.
    pub cached_programs: usize,
    /// Total resident native machine-code bytes in the JIT slab pool.
    pub cached_native_bytes: usize,
}

/// Process- or session-wide shared native EVM JIT runner.
///
/// Cloning is an O(1) `Arc` clone that shares the compiled code cache across threads, test
/// contracts, fuzz/invariant workers, and mined blocks.
#[derive(Clone, Debug)]
pub struct SharedJitRunner {
    #[cfg(feature = "jit")]
    runner: Arc<evm2_myelin::MyelinRunner>,
    config: JitConfig,
}

static WARNED_UNSUPPORTED: AtomicBool = AtomicBool::new(false);

impl SharedJitRunner {
    /// Returns whether this build and host platform support native EVM JIT execution.
    #[inline]
    pub fn is_supported() -> bool {
        #[cfg(feature = "jit")]
        {
            evm2_myelin::MyelinRunner::platform_supported()
        }
        #[cfg(not(feature = "jit"))]
        {
            false
        }
    }

    /// Creates a shared JIT runner from `config`, returning `None` when JIT is disabled, when
    /// this build omits the `jit` feature, or when the current platform is unsupported (in which
    /// case execution falls back transparently to the interpreter).
    pub fn from_config(config: &JitConfig) -> Option<Self> {
        if !config.enabled {
            return None;
        }
        #[cfg(feature = "jit")]
        {
            if !evm2_myelin::MyelinRunner::platform_supported() {
                if !WARNED_UNSUPPORTED.swap(true, Ordering::Relaxed) {
                    warn!(
                        target: "evm::jit",
                        "native EVM JIT is not supported on this platform; falling back to the interpreter"
                    );
                }
                return None;
            }
            let unit = match config.unit {
                JitCompileUnit::Function => evm2_myelin::CompileUnit::PerFunction,
                JitCompileUnit::Contract => evm2_myelin::CompileUnit::WholeContract,
            };
            let max_slab_bytes = config.cache_bytes();
            let policy = match config.policy {
                JitCompilePolicy::Adaptive => {
                    let mut adaptive = evm2_myelin::AdaptivePolicy::default();
                    adaptive.slab_max_bytes = max_slab_bytes;
                    evm2_myelin::CompilePolicy::Adaptive(adaptive)
                }
                JitCompilePolicy::Immediate => evm2_myelin::CompilePolicy::Immediate,
            };
            let myelin_config = evm2_myelin::MyelinConfig {
                unit,
                policy,
                max_slab_bytes,
                ..evm2_myelin::MyelinConfig::default()
            };
            let runner = Arc::new(evm2_myelin::MyelinRunner::with_config(myelin_config));
            Some(Self { runner, config: *config })
        }
        #[cfg(not(feature = "jit"))]
        {
            if !WARNED_UNSUPPORTED.swap(true, Ordering::Relaxed) {
                warn!(
                    target: "evm::jit",
                    "Foundry was built without the `jit` feature; falling back to the interpreter"
                );
            }
            None
        }
    }

    /// Returns the [`JitConfig`] this runner was constructed with.
    #[inline]
    pub const fn config(&self) -> JitConfig {
        self.config
    }

    /// Attaches this shared JIT runner to `evm`.
    #[inline]
    pub fn attach<T: evm2::EvmTypes>(&self, evm: &mut evm2::Evm<'_, T>) {
        #[cfg(feature = "jit")]
        {
            let runner: Arc<dyn evm2::InterpreterRunner<T>> =
                Arc::clone(&self.runner) as Arc<dyn evm2::InterpreterRunner<T>>;
            evm.set_shared_interpreter_runner(runner);
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = evm;
        }
    }

    /// Advances the JIT cache reclaim epoch at the end of a mined or replayed block.
    #[inline]
    pub fn on_block_end(&self, block_epoch: u64) {
        #[cfg(feature = "jit")]
        {
            let _ = self.runner.on_block_end(block_epoch);
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = block_epoch;
        }
    }

    /// Returns a snapshot of runtime counters and resident cache size.
    pub fn stats(&self) -> JitStats {
        #[cfg(feature = "jit")]
        {
            let st = self.runner.stats();
            JitStats {
                frames_seen: st.frames_seen,
                frames_executed_native: st.frames_executed_native,
                frames_compiled: st.frames_compiled,
                frames_cache_hits: st.frames_cache_hits,
                frames_compile_failed: st.frames_compile_failed,
                frames_fallback: st.frames_fallback,
                frames_mid_fallback: st.frames_mid_fallback,
                cached_programs: self.runner.cached_program_count(),
                cached_native_bytes: self.runner.cached_native_bytes(),
            }
        }
        #[cfg(not(feature = "jit"))]
        {
            JitStats::default()
        }
    }

    /// Returns the underlying [`evm2_myelin::MyelinRunner`].
    #[cfg(feature = "jit")]
    #[inline]
    pub const fn runner(&self) -> &Arc<evm2_myelin::MyelinRunner> {
        &self.runner
    }
}
