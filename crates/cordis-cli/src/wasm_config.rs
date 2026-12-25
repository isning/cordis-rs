//! Wasm guest build flags, load-time `.cwasm` caching hints, and low-RSS
//! runtime metadata for `cordis build --target wasm`.

use std::process::Command;

use cordis_bundle::{
    DEFAULT_WASM_MEMORY_CAP_BYTES, SafeRelPath, WASM_GUEST_OPT_LEVEL, WASM_GUEST_STACK_SIZE_BYTES,
    WasmBundleExtension,
};

use crate::cmd::take_opt_value;

/// Wasm build, load-time `.cwasm` cache hint, and hibernation configuration parsed
/// from `cordis build --target wasm` CLI flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmBuildConfig {
    /// Guest stack size passed via `-C link-arg=-zstack-size=<bytes>` (default: 32768).
    pub stack_size_bytes: u32,
    /// Optimization level enforced for Wasm guest builds (default: `"z"`).
    pub opt_level: String,
    /// Load-time hint requesting the host to cache the compiled `.cwasm` artifact on disk.
    pub cache_compiled_module: bool,
    /// Optional confined relative subdirectory hint under the host's `.cwasm` cache root.
    pub cwasm_cache_subdir: Option<SafeRelPath>,
    /// Whether the plugin explicitly opts into idle `Store` hibernation (`rehydrate()`).
    pub hibernatable: bool,
    /// Per-plugin linear memory ceiling in bytes (default: 2 MiB).
    pub max_memory_bytes: usize,
}

impl Default for WasmBuildConfig {
    fn default() -> Self {
        Self {
            stack_size_bytes: WASM_GUEST_STACK_SIZE_BYTES,
            opt_level: WASM_GUEST_OPT_LEVEL.to_owned(),
            cache_compiled_module: false,
            cwasm_cache_subdir: None,
            hibernatable: false,
            max_memory_bytes: DEFAULT_WASM_MEMORY_CAP_BYTES,
        }
    }
}

impl WasmBuildConfig {
    /// Returns the linker flag enforcing the Wasm guest stack cap.
    pub fn stack_size_rustflag(&self) -> String {
        format!("-C link-arg=-zstack-size={}", self.stack_size_bytes)
    }

    /// Merges the enforced guest stack-size flag into an optional existing
    /// `CARGO_TARGET_WASM32_WASIP2_RUSTFLAGS` value, replacing any prior `-zstack-size=`
    /// entry so explicit CLI flags always take precedence.
    pub fn merged_rustflags(&self, existing: Option<&str>) -> String {
        let required = self.stack_size_rustflag();
        let Some(prev) = existing.map(str::trim).filter(|s| !s.is_empty()) else {
            return required;
        };

        let tokens: Vec<&str> = prev.split_ascii_whitespace().collect();
        let mut out: Vec<String> = Vec::with_capacity(tokens.len() + 2);
        let mut replaced = false;
        let mut i = 0;
        while i < tokens.len() {
            if tokens[i] == "-C"
                && let Some(next) = tokens.get(i + 1)
                && next.starts_with("link-arg=-zstack-size=")
            {
                if !replaced {
                    out.push("-C".to_owned());
                    out.push(format!("link-arg=-zstack-size={}", self.stack_size_bytes));
                    replaced = true;
                }
                i += 2;
                continue;
            }
            if tokens[i].starts_with("-Clink-arg=-zstack-size=") {
                if !replaced {
                    out.push(format!("-Clink-arg=-zstack-size={}", self.stack_size_bytes));
                    replaced = true;
                }
                i += 1;
                continue;
            }
            out.push(tokens[i].to_owned());
            i += 1;
        }
        if !replaced {
            out.push(required);
        }
        out.join(" ")
    }

    /// Formats the Cargo `--config` override for `profile.<profile>.opt-level`,
    /// emitting unquoted TOML integers for `"0"`..=`"3"` and quoted strings for `"s"`/`"z"`.
    pub fn cargo_opt_level_config(&self, release: bool) -> String {
        let profile = if release { "release" } else { "dev" };
        if matches!(self.opt_level.as_str(), "0" | "1" | "2" | "3") {
            format!("profile.{profile}.opt-level={}", self.opt_level)
        } else {
            format!("profile.{profile}.opt-level=\"{}\"", self.opt_level)
        }
    }

    /// Applies low-RSS guest build flags (`-C link-arg=-zstack-size=...` and
    /// `opt-level`) to a `cargo build --target wasm32-wasip2` command.
    pub fn apply_to_cargo_command(&self, cmd: &mut Command, release: bool) {
        let existing = std::env::var("CARGO_TARGET_WASM32_WASIP2_RUSTFLAGS").ok();
        let merged = self.merged_rustflags(existing.as_deref());
        cmd.env("CARGO_TARGET_WASM32_WASIP2_RUSTFLAGS", merged);

        let opt_cfg = self.cargo_opt_level_config(release);
        cmd.args(["--config", &opt_cfg]);
    }

    /// Converts this build config into the canonical [`WasmBundleExtension`].
    pub fn to_bundle_extension(&self) -> WasmBundleExtension {
        WasmBundleExtension {
            stack_size_bytes: self.stack_size_bytes,
            opt_level: self.opt_level.clone(),
            max_memory_bytes: self.max_memory_bytes,
            hibernatable: self.hibernatable,
            cache_compiled_module: self.cache_compiled_module,
            cwasm_cache_subdir: self.cwasm_cache_subdir.clone(),
        }
    }

    /// Validates configured options via [`WasmBundleExtension::validate`].
    pub fn validate(&self) -> Result<(), String> {
        self.to_bundle_extension()
            .validate()
            .map_err(|e| e.to_string())
    }

    /// Tries to consume a Wasm-specific flag from `cordis build` arguments.
    pub fn try_parse_flag(
        &mut self,
        flag: &str,
        inline: Option<&str>,
        args: &[String],
        i: &mut usize,
    ) -> Result<bool, String> {
        match flag {
            "--wasm-stack-size" => {
                let raw = take_opt_value(args, i, inline, "--wasm-stack-size")?;
                self.stack_size_bytes = raw
                    .parse::<u32>()
                    .map_err(|_| format!("invalid integer '{raw}' for --wasm-stack-size"))?;
                Ok(true)
            }
            "--wasm-opt-level" => {
                self.opt_level = take_opt_value(args, i, inline, "--wasm-opt-level")?;
                Ok(true)
            }
            "--cache-compiled-module" => {
                if inline.is_some() {
                    return Err("option '--cache-compiled-module' does not take a value".to_owned());
                }
                self.cache_compiled_module = true;
                Ok(true)
            }
            "--cwasm-cache-subdir" => {
                let raw = take_opt_value(args, i, inline, "--cwasm-cache-subdir")?;
                let rel = SafeRelPath::parse(&raw)
                    .map_err(|e| format!("invalid --cwasm-cache-subdir '{raw}': {e}"))?;
                self.cwasm_cache_subdir = Some(rel);
                self.cache_compiled_module = true;
                Ok(true)
            }
            "--hibernatable" => {
                if inline.is_some() {
                    return Err("option '--hibernatable' does not take a value".to_owned());
                }
                self.hibernatable = true;
                Ok(true)
            }
            "--wasm-max-memory" => {
                let raw = take_opt_value(args, i, inline, "--wasm-max-memory")?;
                self.max_memory_bytes = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid integer '{raw}' for --wasm-max-memory"))?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_wasm_build_config_enforces_low_rss_and_replaces_stack_size() {
        let mut cfg = WasmBuildConfig::default();
        assert_eq!(cfg.stack_size_bytes, 32_768);
        assert_eq!(cfg.opt_level, "z");
        assert_eq!(cfg.max_memory_bytes, 2 * 1024 * 1024);
        assert!(!cfg.hibernatable);
        assert!(!cfg.cache_compiled_module);
        assert_eq!(
            cfg.merged_rustflags(None),
            "-C link-arg=-zstack-size=32768"
        );
        assert_eq!(
            cfg.merged_rustflags(Some("-C target-feature=+simd128")),
            "-C target-feature=+simd128 -C link-arg=-zstack-size=32768"
        );

        // Explicit stack size must replace existing `-zstack-size=` in RUSTFLAGS.
        cfg.stack_size_bytes = 65_536;
        assert_eq!(
            cfg.merged_rustflags(Some("-C link-arg=-zstack-size=32768 -C target-feature=+simd128")),
            "-C link-arg=-zstack-size=65536 -C target-feature=+simd128"
        );
        assert_eq!(
            cfg.merged_rustflags(Some("-Clink-arg=-zstack-size=32768")),
            "-Clink-arg=-zstack-size=65536"
        );
    }

    #[test]
    fn numeric_opt_level_is_unquoted_in_cargo_toml_config() {
        let mut cfg = WasmBuildConfig::default();
        assert_eq!(
            cfg.cargo_opt_level_config(true),
            "profile.release.opt-level=\"z\""
        );
        cfg.opt_level = "2".to_owned();
        assert_eq!(
            cfg.cargo_opt_level_config(true),
            "profile.release.opt-level=2"
        );
        assert_eq!(cfg.cargo_opt_level_config(false), "profile.dev.opt-level=2");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn parses_load_time_cache_hints_and_hibernatable_flags() {
        let mut cfg = WasmBuildConfig::default();
        let args: Vec<String> = vec![
            "--cwasm-cache-subdir".into(),
            "v1/plugins".into(),
            "--hibernatable".into(),
            "--wasm-max-memory=1048576".into(),
        ];
        let mut i = 0;
        while i < args.len() {
            let (flag, inline) = crate::cmd::split_long_flag(&args[i]);
            assert!(cfg.try_parse_flag(flag, inline, &args, &mut i).unwrap());
            i += 1;
        }
        assert!(cfg.cache_compiled_module);
        assert!(cfg.hibernatable);
        assert_eq!(
            cfg.cwasm_cache_subdir.as_ref().map(SafeRelPath::as_str),
            Some("v1/plugins")
        );
        assert_eq!(cfg.max_memory_bytes, 1_048_576);
        assert!(cfg.validate().is_ok());
    }
}
