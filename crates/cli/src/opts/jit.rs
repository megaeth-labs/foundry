//! CLI arguments for configuring native EVM JIT compilation.

use clap::Parser;
use foundry_config::{
    JitCompilePolicy, JitCompileUnit, JitConfig,
    figment::value::{Dict, Value},
};
use serde::Serialize;

/// CLI arguments for native EVM JIT compilation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Parser)]
#[command(about = None, long_about = None)]
pub struct JitArgs {
    /// Enable native JIT compilation for EVM execution.
    ///
    /// Overrides `FOUNDRY_JIT` and `foundry.toml` for this command. Falls back transparently to
    /// the interpreter on unsupported platforms or when opcode-level stepping inspectors are
    /// active.
    #[arg(long, conflicts_with = "no_jit", help_heading = "EVM options")]
    #[serde(skip)]
    pub jit: bool,

    /// Disable native JIT compilation for EVM execution.
    ///
    /// Overrides `FOUNDRY_JIT` and `foundry.toml` for this command.
    #[arg(long, conflicts_with = "jit", help_heading = "EVM options")]
    #[serde(skip)]
    pub no_jit: bool,

    /// Granularity at which EVM bytecode is compiled (`function` or `contract`).
    #[arg(long, value_enum, value_name = "UNIT", help_heading = "EVM options")]
    #[serde(skip)]
    pub jit_unit: Option<JitCompileUnit>,

    /// Compilation trigger and code-cache policy (`adaptive` or `immediate`).
    #[arg(long, value_enum, value_name = "POLICY", help_heading = "EVM options")]
    #[serde(skip)]
    pub jit_policy: Option<JitCompilePolicy>,

    /// Maximum resident JIT native code-cache size in MiB (default: 128).
    #[arg(long, value_name = "MB", help_heading = "EVM options")]
    #[serde(skip)]
    pub jit_cache_mb: Option<usize>,
}

impl JitArgs {
    /// Applies explicit CLI JIT flags onto `base` (`CLI > base`).
    pub fn resolve(&self, base: &JitConfig) -> JitConfig {
        let mut jit = *base;
        if self.no_jit {
            jit.enabled = false;
        } else if self.jit {
            jit.enabled = true;
        }
        if let Some(unit) = self.jit_unit {
            jit.unit = unit;
        }
        if let Some(policy) = self.jit_policy {
            jit.policy = policy;
        }
        if let Some(cache_mb) = self.jit_cache_mb {
            jit.cache_mb = Some(cache_mb);
        }
        jit
    }

    /// Inserts only explicitly passed CLI JIT flags into a `Profile::Global` Figment dict so that
    /// CLI flags override both `FOUNDRY_JIT*` environment variables and `foundry.toml` without
    /// clobbering unset fields.
    pub fn apply_to_global_dict(&self, global: &mut Dict) {
        let mut jit_dict = Dict::new();
        if self.no_jit {
            jit_dict.insert("enabled".to_string(), Value::from(false));
        } else if self.jit {
            jit_dict.insert("enabled".to_string(), Value::from(true));
        }
        if let Some(unit) = self.jit_unit {
            jit_dict.insert("unit".to_string(), Value::from(unit.to_string()));
        }
        if let Some(policy) = self.jit_policy {
            jit_dict.insert("policy".to_string(), Value::from(policy.to_string()));
        }
        if let Some(cache_mb) = self.jit_cache_mb {
            jit_dict.insert("cache_mb".to_string(), Value::from(cache_mb));
        }
        if !jit_dict.is_empty() {
            global.insert("jit".to_string(), Value::from(jit_dict));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opts::EvmArgs;
    use foundry_config::Config;

    #[test]
    fn cli_env_toml_precedence_for_jit_options() {
        foundry_config::figment::Jail::expect_with(|jail| {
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

            // Env overrides foundry.toml, and omitting CLI flags preserves Env + toml.
            jail.set_env("FOUNDRY_JIT", "true");
            jail.set_env("FOUNDRY_JIT_UNIT", "contract");
            jail.set_env("FOUNDRY_JIT_POLICY", "immediate");
            jail.set_env("FOUNDRY_JIT_CACHE_MB", "96");

            let empty_cli = EvmArgs::parse_from(["test"]);
            let cfg = Config::from_provider(Config::figment().merge(&empty_cli)).unwrap();
            assert!(cfg.jit.enabled);
            assert_eq!(cfg.jit.unit, JitCompileUnit::Contract);
            assert_eq!(cfg.jit.policy, JitCompilePolicy::Immediate);
            assert_eq!(cfg.jit.cache_mb, Some(96));

            // CLI overrides Env + toml selectively without clobbering unset fields.
            let unit_only = EvmArgs::parse_from(["test", "--jit-unit", "function"]);
            let cfg = Config::from_provider(Config::figment().merge(&unit_only)).unwrap();
            assert!(cfg.jit.enabled, "omitting --jit must not clobber FOUNDRY_JIT=true");
            assert_eq!(cfg.jit.unit, JitCompileUnit::Function);
            assert_eq!(cfg.jit.policy, JitCompilePolicy::Immediate);
            assert_eq!(cfg.jit.cache_mb, Some(96));

            // `--no-jit` overrides FOUNDRY_JIT=true.
            let disable_cli = EvmArgs::parse_from([
                "test",
                "--no-jit",
                "--jit-policy",
                "adaptive",
                "--jit-cache-mb",
                "256",
            ]);
            let cfg = Config::from_provider(Config::figment().merge(&disable_cli)).unwrap();
            assert!(!cfg.jit.enabled);
            assert_eq!(cfg.jit.unit, JitCompileUnit::Contract);
            assert_eq!(cfg.jit.policy, JitCompilePolicy::Adaptive);
            assert_eq!(cfg.jit.cache_mb, Some(256));

            // `--jit` overrides FOUNDRY_JIT=false.
            jail.set_env("FOUNDRY_JIT", "false");
            let enable_cli = EvmArgs::parse_from(["test", "--jit"]);
            let cfg = Config::from_provider(Config::figment().merge(&enable_cli)).unwrap();
            assert!(cfg.jit.enabled);
            Ok(())
        });
    }

    #[test]
    fn resolve_applies_cli_overrides_over_base() {
        let base = JitConfig {
            enabled: true,
            unit: JitCompileUnit::Contract,
            policy: JitCompilePolicy::Immediate,
            cache_mb: Some(64),
        };
        assert_eq!(JitArgs::default().resolve(&base), base);

        let args = JitArgs {
            jit: false,
            no_jit: true,
            jit_unit: Some(JitCompileUnit::Function),
            jit_policy: Some(JitCompilePolicy::Adaptive),
            jit_cache_mb: Some(256),
        };
        assert_eq!(
            args.resolve(&base),
            JitConfig {
                enabled: false,
                unit: JitCompileUnit::Function,
                policy: JitCompilePolicy::Adaptive,
                cache_mb: Some(256),
            }
        );
    }
}
