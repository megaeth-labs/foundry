//! Configuration for native EVM JIT compilation.

use clap::ValueEnum;
use figment::{
    Error, Figment, Metadata, Profile, Provider,
    providers::{Env, Serialized},
    value::{Dict, Map, Value},
};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

/// Default maximum executable JIT code cache size in MiB.
pub const DEFAULT_JIT_CACHE_MB: usize = 128;

/// Granularity at which EVM bytecode is compiled to native machine code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum JitCompileUnit {
    /// Compile only invoked function/selector units on demand.
    #[default]
    Function,
    /// Compile the entire contract bytecode as a single native unit.
    Contract,
}

impl fmt::Display for JitCompileUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Function => f.write_str("function"),
            Self::Contract => f.write_str("contract"),
        }
    }
}

impl FromStr for JitCompileUnit {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "function" | "per-function" | "per_function" => Ok(Self::Function),
            "contract" | "whole" | "whole-contract" | "whole_contract" => Ok(Self::Contract),
            other => Err(format!(
                "invalid JIT compile unit `{other}`: expected `function` or `contract`"
            )),
        }
    }
}

/// Compilation trigger and code-cache lifecycle policy for the EVM JIT.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum JitCompilePolicy {
    /// Compile hot units after crossing invocation and compute-gas thresholds, with adaptive
    /// cache reclaim.
    #[default]
    Adaptive,
    /// Compile immediately on the first invocation.
    Immediate,
}

impl fmt::Display for JitCompilePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Adaptive => f.write_str("adaptive"),
            Self::Immediate => f.write_str("immediate"),
        }
    }
}

impl FromStr for JitCompilePolicy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "adaptive" => Ok(Self::Adaptive),
            "immediate" => Ok(Self::Immediate),
            other => Err(format!(
                "invalid JIT compile policy `{other}`: expected `adaptive` or `immediate`"
            )),
        }
    }
}

/// Configuration for native EVM JIT compilation: the `[jit]` section.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JitConfig {
    /// Whether native EVM JIT compilation is enabled.
    ///
    /// Off by default. Enable it here, with `FOUNDRY_JIT=true` (or `FOUNDRY_JIT_ENABLED=true`),
    /// or for one command with `--jit`. On unsupported platforms or when opcode-level stepping
    /// inspectors (such as `-vvvv` traces, coverage, or the debugger) are active, execution falls
    /// back transparently to the interpreter.
    pub enabled: bool,
    /// Granularity at which bytecode is compiled (`function` or `contract`).
    ///
    /// - `function`: compiles only invoked function/selector units on demand, minimizing compile
    ///   latency across large test suites and diverse workloads.
    /// - `contract`: compiles the full contract bytecode as a single unit, maximizing steady-state
    ///   throughput for hot contracts.
    pub unit: JitCompileUnit,
    /// Compilation trigger and code-cache lifecycle policy (`adaptive` or `immediate`).
    ///
    /// - `adaptive`: compiles once invocation and compute-gas thresholds are met and reclaims
    ///   stale code caches automatically.
    /// - `immediate`: compiles on first invocation without waiting for warm-up thresholds.
    pub policy: JitCompilePolicy,
    /// Maximum resident native code-cache size in MiB.
    ///
    /// Defaults to `128` MiB when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_mb: Option<usize>,
}

impl Default for JitConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            unit: JitCompileUnit::Function,
            policy: JitCompilePolicy::Adaptive,
            cache_mb: None,
        }
    }
}

impl JitConfig {
    /// Effective maximum native code-cache size in bytes.
    pub const fn cache_bytes(&self) -> usize {
        let mb = match self.cache_mb {
            Some(mb) if mb > 0 => mb,
            _ => DEFAULT_JIT_CACHE_MB,
        };
        mb.saturating_mul(1024 * 1024)
    }
}

/// Maps `FOUNDRY_JIT` to `jit.enabled` (or the `jit` table when given a TOML inline table),
/// unless `FOUNDRY_JIT_ENABLED` is explicitly set and non-empty.
pub(crate) struct FoundryJitEnvProvider;

impl Provider for FoundryJitEnvProvider {
    fn metadata(&self) -> Metadata {
        Env::prefixed("FOUNDRY_").metadata()
    }

    fn data(&self) -> Result<Map<Profile, Dict>, Error> {
        if Env::var("FOUNDRY_JIT_ENABLED").is_some_and(|v| !v.is_empty()) {
            return Ok(Map::new());
        }
        let mut figment = Figment::new();
        let env = Env::prefixed("FOUNDRY_").only(&["JIT"]).ignore_empty(true);
        for (_, value) in env.iter() {
            let parsed = match value.trim().to_ascii_lowercase().as_str() {
                "1" | "true" => Value::from(true),
                "0" | "false" => Value::from(false),
                _ => value.parse::<Value>().expect("infallible"),
            };
            let key = if parsed.as_dict().is_some() { "jit" } else { "jit.enabled" };
            figment = figment.zipmerge(Serialized::global(key, parsed));
        }
        figment.data()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    #[test]
    fn default_jit_config() {
        let cfg = JitConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.unit, JitCompileUnit::Function);
        assert_eq!(cfg.policy, JitCompilePolicy::Adaptive);
        assert_eq!(cfg.cache_mb, None);
        assert_eq!(cfg.cache_bytes(), DEFAULT_JIT_CACHE_MB * 1024 * 1024);
    }

    #[test]
    fn parse_jit_standalone_and_profile_sections() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [jit]
                enabled = true
                unit = "contract"
                policy = "immediate"
                cache_mb = 64

                [profile.custom.jit]
                unit = "function"
                cache_mb = 256
                "#,
            )?;

            let default_cfg = Config::load().unwrap();
            assert!(default_cfg.jit.enabled);
            assert_eq!(default_cfg.jit.unit, JitCompileUnit::Contract);
            assert_eq!(default_cfg.jit.policy, JitCompilePolicy::Immediate);
            assert_eq!(default_cfg.jit.cache_mb, Some(64));
            assert_eq!(default_cfg.jit.cache_bytes(), 64 * 1024 * 1024);

            jail.set_env("FOUNDRY_PROFILE", "custom");
            let custom_cfg = Config::load().unwrap();
            assert!(custom_cfg.jit.enabled);
            assert_eq!(custom_cfg.jit.unit, JitCompileUnit::Function);
            assert_eq!(custom_cfg.jit.policy, JitCompilePolicy::Immediate);
            assert_eq!(custom_cfg.jit.cache_mb, Some(256));
            Ok(())
        });
    }

    #[test]
    fn env_overrides_foundry_toml_for_all_jit_fields() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "foundry.toml",
                r#"
                [profile.default.jit]
                enabled = false
                unit = "function"
                policy = "adaptive"
                cache_mb = 32
                "#,
            )?;

            jail.set_env("FOUNDRY_JIT", "true");
            jail.set_env("FOUNDRY_JIT_UNIT", "contract");
            jail.set_env("FOUNDRY_JIT_POLICY", "immediate");
            jail.set_env("FOUNDRY_JIT_CACHE_MB", "192");

            let cfg = Config::load().unwrap();
            assert!(cfg.jit.enabled);
            assert_eq!(cfg.jit.unit, JitCompileUnit::Contract);
            assert_eq!(cfg.jit.policy, JitCompilePolicy::Immediate);
            assert_eq!(cfg.jit.cache_mb, Some(192));

            // `FOUNDRY_JIT_ENABLED` takes precedence over shorthand `FOUNDRY_JIT`.
            jail.set_env("FOUNDRY_JIT_ENABLED", "false");
            let cfg = Config::load().unwrap();
            assert!(!cfg.jit.enabled);
            assert_eq!(cfg.jit.unit, JitCompileUnit::Contract);

            // Numeric shorthand `FOUNDRY_JIT=1` / `0` also works.
            jail.set_env("FOUNDRY_JIT_ENABLED", "");
            jail.set_env("FOUNDRY_JIT", "1");
            assert!(Config::load().unwrap().jit.enabled);
            jail.set_env("FOUNDRY_JIT", "0");
            assert!(!Config::load().unwrap().jit.enabled);
            Ok(())
        });
    }
}
