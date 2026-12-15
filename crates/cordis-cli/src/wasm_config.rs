//! Wasm guest build flags, `.cwasm` precompilation cache options, and low-RSS
//! runtime metadata for `cordis build --target wasm`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

/// Default Wasm guest stack size (32 KiB) enforced via `-C link-arg=-zstack-size=32768`.
pub const WASM_GUEST_STACK_SIZE_BYTES: u32 = 32_768;

/// Default Cargo `opt-level` for Wasm guest artifacts (`"z"` for minimal size/RSS).
pub const WASM_GUEST_OPT_LEVEL: &str = "z";

/// Default per-plugin linear memory ceiling in the low-footprint profile (2 MiB).
pub const DEFAULT_WASM_MEMORY_CAP_BYTES: usize = 2 * 1024 * 1024;

/// Wasm build, precompile, `.cwasm` cache, and hibernation configuration parsed
/// from `cordis build --target wasm` CLI flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmBuildConfig {
    /// Guest stack size passed via `-C link-arg=-zstack-size=<bytes>` (default: 32768).
    pub stack_size_bytes: u32,
    /// Optimization level enforced for Wasm guest builds (default: `"z"`).
    pub opt_level: String,
    /// Optional hardened `.cwasm` disk cache directory (`0o700` owner-only on Unix).
    pub cwasm_cache_dir: Option<PathBuf>,
    /// Whether load-time / build-time `.cwasm` precompilation is requested.
    pub precompile: bool,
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
            cwasm_cache_dir: None,
            precompile: false,
            hibernatable: false,
            max_memory_bytes: DEFAULT_WASM_MEMORY_CAP_BYTES,
        }
    }
}

impl WasmBuildConfig {
    /// Return the linker flag enforcing the Wasm guest stack cap.
    pub fn stack_size_rustflag(&self) -> String {
        format!("-C link-arg=-zstack-size={}", self.stack_size_bytes)
    }

    /// Merge the enforced guest stack-size flag into an optional existing
    /// `CARGO_TARGET_WASM32_WASIP2_RUSTFLAGS` value without duplicating it.
    pub fn merged_rustflags(&self, existing: Option<&str>) -> String {
        let required = self.stack_size_rustflag();
        match existing.map(str::trim).filter(|s| !s.is_empty()) {
            Some(prev) if prev.contains("-zstack-size=") => prev.to_owned(),
            Some(prev) => format!("{prev} {required}"),
            None => required,
        }
    }

    /// Apply low-RSS guest build flags (`-C link-arg=-zstack-size=32768` and
    /// `opt-level = "z"`) to a `cargo build --target wasm32-wasip2` command.
    pub fn apply_to_cargo_command(&self, cmd: &mut Command, release: bool) {
        let existing = std::env::var("CARGO_TARGET_WASM32_WASIP2_RUSTFLAGS").ok();
        let merged = self.merged_rustflags(existing.as_deref());
        cmd.env("CARGO_TARGET_WASM32_WASIP2_RUSTFLAGS", merged);

        let profile = if release { "release" } else { "dev" };
        cmd.args([
            "--config",
            &format!("profile.{profile}.opt-level=\"{}\"", self.opt_level),
        ]);
    }

    /// Validate configured options (e.g., non-zero stack size, valid opt-level).
    pub fn validate(&self) -> Result<(), String> {
        if self.stack_size_bytes == 0 {
            return Err("--wasm-stack-size must be greater than 0".to_owned());
        }
        if !matches!(self.opt_level.as_str(), "0" | "1" | "2" | "3" | "s" | "z") {
            return Err(format!(
                "invalid --wasm-opt-level '{}' (expected 0, 1, 2, 3, s, or z)",
                self.opt_level
            ));
        }
        if self.max_memory_bytes < 64 * 1024 {
            return Err("--wasm-max-memory must be at least 65536 bytes (1 Wasm page)".to_owned());
        }
        Ok(())
    }

    /// Try to consume a Wasm-specific flag from `cordis build` arguments.
    ///
    /// Returns `Ok(true)` if `flag` was recognized and applied, `Ok(false)` if
    /// `flag` is not a Wasm build flag, or `Err(msg)` on invalid syntax/value.
    pub fn try_parse_flag(
        &mut self,
        flag: &str,
        inline: Option<&str>,
        args: &[String],
        i: &mut usize,
    ) -> Result<bool, String> {
        match flag {
            "--wasm-stack-size" => {
                let raw = take_value(args, i, inline, "--wasm-stack-size")?;
                self.stack_size_bytes = raw
                    .parse::<u32>()
                    .map_err(|_| format!("invalid integer '{raw}' for --wasm-stack-size"))?;
                Ok(true)
            }
            "--wasm-opt-level" => {
                self.opt_level = take_value(args, i, inline, "--wasm-opt-level")?;
                Ok(true)
            }
            "--cwasm-cache-dir" => {
                let raw = take_value(args, i, inline, "--cwasm-cache-dir")?;
                self.cwasm_cache_dir = Some(PathBuf::from(raw));
                self.precompile = true;
                Ok(true)
            }
            "--precompile" => {
                if inline.is_some() {
                    return Err("option '--precompile' does not take a value".to_owned());
                }
                self.precompile = true;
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
                let raw = take_value(args, i, inline, "--wasm-max-memory")?;
                self.max_memory_bytes = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid integer '{raw}' for --wasm-max-memory"))?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Encode non-default or explicitly configured Wasm runtime metadata for
    /// `cordis.bundle.json` extensions.
    pub fn bundle_extensions(&self) -> BTreeMap<String, serde_json::Value> {
        let mut wasm_meta = serde_json::Map::new();
        wasm_meta.insert(
            "stack_size_bytes".to_owned(),
            serde_json::json!(self.stack_size_bytes),
        );
        wasm_meta.insert("opt_level".to_owned(), serde_json::json!(self.opt_level));
        wasm_meta.insert(
            "max_memory_bytes".to_owned(),
            serde_json::json!(self.max_memory_bytes),
        );
        wasm_meta.insert(
            "hibernatable".to_owned(),
            serde_json::json!(self.hibernatable),
        );
        wasm_meta.insert("precompile".to_owned(), serde_json::json!(self.precompile));
        if let Some(ref dir) = self.cwasm_cache_dir {
            wasm_meta.insert(
                "cwasm_cache_dir".to_owned(),
                serde_json::json!(dir.display().to_string()),
            );
        }
        let mut ext = BTreeMap::new();
        ext.insert("wasm".to_owned(), serde_json::Value::Object(wasm_meta));
        ext
    }
}

fn take_value(
    args: &[String],
    i: &mut usize,
    inline: Option<&str>,
    flag: &str,
) -> Result<String, String> {
    match inline {
        Some(v) if !v.is_empty() => Ok(v.to_owned()),
        Some(_) => Err(format!("missing value for {flag}")),
        None => {
            *i += 1;
            let val = args
                .get(*i)
                .map(String::as_str)
                .ok_or_else(|| format!("missing value for {flag}"))?;
            if val.is_empty() || val.starts_with('-') {
                return Err(format!("missing or invalid value '{val}' for {flag}"));
            }
            Ok(val.to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_wasm_build_config_enforces_low_rss_guest_flags() {
        let cfg = WasmBuildConfig::default();
        assert_eq!(cfg.stack_size_bytes, 32_768);
        assert_eq!(cfg.opt_level, "z");
        assert_eq!(cfg.max_memory_bytes, 2 * 1024 * 1024);
        assert!(!cfg.hibernatable);
        assert_eq!(
            cfg.merged_rustflags(None),
            "-C link-arg=-zstack-size=32768"
        );
        assert_eq!(
            cfg.merged_rustflags(Some("-C target-feature=+simd128")),
            "-C target-feature=+simd128 -C link-arg=-zstack-size=32768"
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn parses_cwasm_cache_precompile_and_hibernatable_flags() {
        let mut cfg = WasmBuildConfig::default();
        let args: Vec<String> = vec![
            "--cwasm-cache-dir".into(),
            "/tmp/cordis-cwasm".into(),
            "--hibernatable".into(),
            "--wasm-max-memory=1048576".into(),
        ];
        let mut i = 0;
        while i < args.len() {
            let (flag, inline) = match args[i].split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (args[i].as_str(), None),
            };
            assert!(cfg.try_parse_flag(flag, inline, &args, &mut i).unwrap());
            i += 1;
        }
        assert!(cfg.precompile);
        assert!(cfg.hibernatable);
        assert_eq!(cfg.cwasm_cache_dir, Some(PathBuf::from("/tmp/cordis-cwasm")));
        assert_eq!(cfg.max_memory_bytes, 1_048_576);
        assert!(cfg.validate().is_ok());
    }
}
