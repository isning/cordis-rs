//! Pluggable runtime archive fetchers and SSRF-resistant URL access policies.
//!
//! `cordis-bundle` stays strictly free of `cordis-permissions` and `tokio` by
//! accepting an injected [`UrlAccessPolicy`] trait object. Callers in `cordis-cli`
//! and `cordis-executor` can adapt `PermissionChecker::check_net_connect` to
//! [`UrlAccessPolicy`] while standalone callers can use [`PublicIpOnlyPolicy`] or
//! [`LocalMirrorFetcher`].

#[cfg(feature = "http-fetch")]
use std::borrow::Cow;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
#[cfg(feature = "http-fetch")]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(feature = "http-fetch")]
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cordis_permissions_contract::confined_path_strip_prefix;
pub use cordis_permissions_contract::is_non_public_ip;
#[cfg(feature = "http-fetch")]
use cordis_permissions_contract::{HostPortHost, parse_net_host_port_target};
use thiserror::Error;

use crate::safe_fs::{ConfinedDir, SafeFsError};
use crate::types::SafeRelPath;

/// Default maximum runtime archive download size (256 MiB).
pub const DEFAULT_MAX_FETCH_BYTES: u64 = 256 * 1024 * 1024;

/// Default TCP connect timeout for HTTP/HTTPS fetches.
pub const DEFAULT_FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default socket read/write timeout for HTTP/HTTPS fetches.
pub const DEFAULT_FETCH_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Default maximum HTTP redirect hops.
pub const DEFAULT_MAX_REDIRECTS: usize = 5;

/// Maximum number of HTTP response headers accepted per hop.
#[cfg(feature = "http-fetch")]
pub const MAX_HTTP_HEADERS: usize = 256;

/// Errors returned by [`RuntimeFetcher`] and [`UrlAccessPolicy`] implementations.
#[derive(Debug, Error)]
pub enum FetchError {
    /// URL or target address was denied by policy (e.g. SSRF guard or mirror confinement).
    #[error("fetch denied for `{url}`: {reason}")]
    Denied {
        /// Requested URL.
        url: String,
        /// Denial reason.
        reason: String,
    },
    /// URL scheme is not supported by this fetcher.
    #[error("unsupported URL scheme `{scheme}` in `{url}`")]
    UnsupportedScheme {
        /// Requested URL.
        url: String,
        /// Extracted scheme.
        scheme: String,
    },
    /// URL syntax was malformed.
    #[error("invalid URL `{url}`: {reason}")]
    InvalidUrl {
        /// Rejected URL.
        url: String,
        /// Parse failure detail.
        reason: String,
    },
    /// Response body or local file exceeded the configured maximum byte limit.
    #[error("response from `{url}` exceeded maximum allowed size of {max_bytes} bytes")]
    TooLarge {
        /// Requested URL.
        url: String,
        /// Configured byte limit.
        max_bytes: u64,
    },
    /// Redirect chain exceeded the configured hop limit.
    #[error("too many redirects ({max_redirects}) while fetching `{url}`")]
    TooManyRedirects {
        /// Last URL in the chain.
        url: String,
        /// Maximum hops allowed.
        max_redirects: usize,
    },
    /// Remote HTTP server returned a non-200 status code.
    #[error("HTTP status {status} while fetching `{url}`")]
    HttpStatus {
        /// Requested URL.
        url: String,
        /// HTTP status code.
        status: u16,
    },
    /// TLS configuration or handshake error.
    #[error("TLS error while fetching `{url}`: {detail}")]
    Tls {
        /// Requested URL.
        url: String,
        /// TLS failure detail.
        detail: String,
    },
    /// Network or filesystem I/O error.
    #[error("I/O error while fetching `{url}`: {source}")]
    Io {
        /// Requested URL.
        url: String,
        /// Underlying OS error.
        #[source]
        source: io::Error,
    },
    /// Confined filesystem error while reading from a local mirror.
    #[error("local mirror read failed for `{url}`: {source}")]
    SafeFs {
        /// Requested URL.
        url: String,
        /// Underlying `safe_fs` error.
        #[source]
        source: SafeFsError,
    },
}

/// Two-stage URL access policy hook enforced on every initial request and redirect hop:
/// 1. [`Self::check_host`] runs **before** DNS resolution so disallowed hosts, schemes,
///    ports, `localhost`/`.localhost` names, and private IP literals fail closed without
///    issuing outbound DNS queries.
/// 2. [`Self::check_connect`] runs **after** DNS resolution and **before** TCP connect
///    against the exact `SocketAddr` list used for dialing, preventing DNS-rebinding TOCTOU.
pub trait UrlAccessPolicy: Send + Sync {
    /// Pre-DNS policy check on `(host, port, is_https)`.
    fn check_host(&self, host: &str, port: u16, is_https: bool) -> Result<(), FetchError>;

    /// Post-DNS / pre-connect policy check on `(host, port, is_https)` and resolved `addrs`.
    fn check_connect(
        &self,
        host: &str,
        port: u16,
        is_https: bool,
        addrs: &[SocketAddr],
    ) -> Result<(), FetchError>;
}

/// Fail-closed policy that denies every outbound network resolution and connection.
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAllUrlPolicy;

impl UrlAccessPolicy for DenyAllUrlPolicy {
    fn check_host(&self, host: &str, port: u16, _is_https: bool) -> Result<(), FetchError> {
        Err(FetchError::Denied {
            url: format!("{host}:{port}"),
            reason: "outbound network access is disabled by policy".to_owned(),
        })
    }

    fn check_connect(
        &self,
        host: &str,
        port: u16,
        is_https: bool,
        _addrs: &[SocketAddr],
    ) -> Result<(), FetchError> {
        self.check_host(host, port, is_https)
    }
}

fn is_localhost_domain(trimmed_host: &str) -> bool {
    trimmed_host.eq_ignore_ascii_case("localhost")
        || matches!(
            trimmed_host.rsplit_once('.'),
            Some((_, tld)) if tld.eq_ignore_ascii_case("localhost")
        )
}

/// Default SSRF guard that permits only globally routable public hosts and IP addresses.
///
/// Pre-DNS [`UrlAccessPolicy::check_host`] rejects `localhost` / `*.localhost` and any
/// non-public IP literal; post-DNS [`UrlAccessPolicy::check_connect`] rejects empty
/// resolution sets and any resolved non-public IP.
#[derive(Debug, Default, Clone, Copy)]
pub struct PublicIpOnlyPolicy;

impl UrlAccessPolicy for PublicIpOnlyPolicy {
    fn check_host(&self, host: &str, port: u16, _is_https: bool) -> Result<(), FetchError> {
        let trimmed = host.trim_matches(['[', ']']).trim_end_matches('.');
        if trimmed.is_empty() || is_localhost_domain(trimmed) {
            return Err(FetchError::Denied {
                url: format!("{host}:{port}"),
                reason: format!("host `{host}` is not a public internet host"),
            });
        }
        if let Ok(ip) = trimmed.parse::<IpAddr>()
            && is_non_public_ip(ip)
        {
            return Err(FetchError::Denied {
                url: format!("{host}:{port}"),
                reason: format!("host literal `{ip}` is not a public IP"),
            });
        }
        Ok(())
    }

    fn check_connect(
        &self,
        host: &str,
        port: u16,
        is_https: bool,
        addrs: &[SocketAddr],
    ) -> Result<(), FetchError> {
        self.check_host(host, port, is_https)?;
        if addrs.is_empty() {
            return Err(FetchError::Denied {
                url: format!("{host}:{port}"),
                reason: "DNS resolution returned no addresses".to_owned(),
            });
        }
        for addr in addrs {
            if is_non_public_ip(addr.ip()) {
                return Err(FetchError::Denied {
                    url: format!("{host}:{port}"),
                    reason: format!("resolved address `{}` is not a public IP", addr.ip()),
                });
            }
        }
        Ok(())
    }
}

/// Synchronous, bounded runtime archive fetcher.
pub trait RuntimeFetcher: Send + Sync {
    /// Fetches raw archive bytes from `url`, failing closed if the payload exceeds `max_bytes`.
    fn fetch(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, FetchError>;
}

fn has_file_scheme(url: &str) -> bool {
    url.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
}

#[cfg(windows)]
fn normalize_platform_file_url_path(path_part: &str) -> &str {
    let bytes = path_part.as_bytes();
    if bytes.len() >= 4
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && bytes[3] == b'/'
    {
        &path_part[1..]
    } else {
        path_part
    }
}

#[cfg(not(windows))]
fn normalize_platform_file_url_path(path_part: &str) -> &str {
    path_part
}

/// Local-mirror-only [`RuntimeFetcher`] that reads `file://` URLs strictly confined
/// under an explicitly configured `mirror_root` via [`crate::safe_fs::ConfinedDir`].
#[derive(Debug, Clone)]
pub struct LocalMirrorFetcher {
    mirror_root: PathBuf,
}

impl LocalMirrorFetcher {
    /// Creates a [`LocalMirrorFetcher`] confined to `mirror_root`.
    #[must_use]
    pub fn new(mirror_root: impl Into<PathBuf>) -> Self {
        Self {
            mirror_root: mirror_root.into(),
        }
    }

    /// Returns the configured mirror root directory.
    #[must_use]
    pub fn mirror_root(&self) -> &Path {
        &self.mirror_root
    }

    fn extract_file_url_path(url: &str) -> Result<&str, FetchError> {
        if !has_file_scheme(url) {
            let scheme = match url.split_once("://") {
                Some((s, _)) if !s.is_empty() => s.to_ascii_lowercase(),
                _ => "<missing>".to_owned(),
            };
            return Err(FetchError::UnsupportedScheme {
                url: url.to_owned(),
                scheme,
            });
        }
        let rest = &url[7..];
        let path_part = if rest
            .get(..10)
            .is_some_and(|p| p.eq_ignore_ascii_case("localhost/"))
        {
            &rest["localhost".len()..]
        } else {
            rest
        };
        if path_part.is_empty() {
            return Err(FetchError::InvalidUrl {
                url: url.to_owned(),
                reason: "empty file:// path".to_owned(),
            });
        }
        Ok(normalize_platform_file_url_path(path_part))
    }

    fn resolve_mirror_rel(
        &self,
        url: &str,
        normalized_part: &str,
        canonical_mirror_root: &Path,
    ) -> Result<SafeRelPath, FetchError> {
        let candidate = Path::new(normalized_part);
        let rel_str = if candidate.is_absolute() {
            let stripped = confined_path_strip_prefix(candidate, canonical_mirror_root)
                .or_else(|| confined_path_strip_prefix(candidate, &self.mirror_root))
                .ok_or_else(|| FetchError::Denied {
                    url: url.to_owned(),
                    reason: format!(
                        "file:// path is outside configured mirror_root `{}`",
                        self.mirror_root.display()
                    ),
                })?;
            let raw_rel = stripped.to_str().ok_or_else(|| FetchError::InvalidUrl {
                url: url.to_owned(),
                reason: "non-UTF-8 path".to_owned(),
            })?;
            raw_rel.replace('\\', "/")
        } else {
            normalized_part.replace('\\', "/")
        };
        if rel_str.is_empty() {
            return Err(FetchError::Denied {
                url: url.to_owned(),
                reason: "file:// path resolves to mirror_root directory rather than a file"
                    .to_owned(),
            });
        }
        SafeRelPath::parse(&rel_str).map_err(|err| FetchError::Denied {
            url: url.to_owned(),
            reason: err.to_string(),
        })
    }
}

fn map_mirror_safe_fs_error(url: &str, source: SafeFsError) -> FetchError {
    match source {
        SafeFsError::TooLarge { max_bytes, .. } => FetchError::TooLarge {
            url: url.to_owned(),
            max_bytes,
        },
        SafeFsError::SymlinkOrEscape { detail, .. } => FetchError::Denied {
            url: url.to_owned(),
            reason: detail,
        },
        other => FetchError::SafeFs {
            url: url.to_owned(),
            source: other,
        },
    }
}

impl RuntimeFetcher for LocalMirrorFetcher {
    fn fetch(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, FetchError> {
        let normalized_part = Self::extract_file_url_path(url)?;
        let mirror_dir = ConfinedDir::open_root(&self.mirror_root)
            .map_err(|source| map_mirror_safe_fs_error(url, source))?;
        let rel = self.resolve_mirror_rel(url, normalized_part, mirror_dir.root())?;
        mirror_dir
            .read_file_bounded(&rel, max_bytes)
            .map_err(|source| map_mirror_safe_fs_error(url, source))
    }
}

/// Minimal synchronous bounded HTTP/1.1 GET fetcher backed by `std::net::TcpStream`,
/// process-cached `rustls::ClientConfig`, and strict RFC 9112 framing.
#[cfg(feature = "http-fetch")]
pub struct HttpRuntimeFetcher {
    policy: Arc<dyn UrlAccessPolicy>,
    connect_timeout: Duration,
    read_timeout: Duration,
    max_redirects: usize,
    allow_insecure_http: bool,
    local_mirror: Option<LocalMirrorFetcher>,
    tls_config: Arc<rustls::ClientConfig>,
    last_header_scan_steps: AtomicUsize,
}

#[cfg(feature = "http-fetch")]
impl std::fmt::Debug for HttpRuntimeFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRuntimeFetcher")
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .field("max_redirects", &self.max_redirects)
            .field("allow_insecure_http", &self.allow_insecure_http)
            .field("local_mirror", &self.local_mirror)
            .finish()
    }
}

#[cfg(feature = "http-fetch")]
impl HttpRuntimeFetcher {
    /// Creates an HTTPS-only [`HttpRuntimeFetcher`] enforcing `policy` on every hop.
    pub fn new(policy: Arc<dyn UrlAccessPolicy>) -> Self {
        Self {
            policy,
            connect_timeout: DEFAULT_FETCH_CONNECT_TIMEOUT,
            read_timeout: DEFAULT_FETCH_READ_TIMEOUT,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            allow_insecure_http: false,
            local_mirror: None,
            tls_config: default_tls_config(),
            last_header_scan_steps: AtomicUsize::new(0),
        }
    }

    /// Sets the TCP connect timeout.
    #[must_use]
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Sets the socket read/write timeout.
    #[must_use]
    pub fn with_read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = timeout;
        self
    }

    /// Sets the maximum number of HTTP redirect hops.
    #[must_use]
    pub fn with_max_redirects(mut self, max_redirects: usize) -> Self {
        self.max_redirects = max_redirects;
        self
    }

    /// Enables or disables plaintext `http://` URLs (disabled by default).
    #[must_use]
    pub fn allow_insecure_http(mut self, allow: bool) -> Self {
        self.allow_insecure_http = allow;
        self
    }

    /// Configures an optional confined [`LocalMirrorFetcher`] for `file://` URLs.
    #[must_use]
    pub fn with_local_mirror(mut self, mirror: LocalMirrorFetcher) -> Self {
        self.local_mirror = Some(mirror);
        self
    }

    /// Returns the number of 4-byte terminator window comparisons executed while
    /// scanning the response headers of the most recent HTTP hop.
    #[must_use]
    pub fn last_header_scan_steps(&self) -> usize {
        self.last_header_scan_steps.load(Ordering::Relaxed)
    }
}

#[cfg(feature = "http-fetch")]
fn default_tls_config() -> Arc<rustls::ClientConfig> {
    static DEFAULT_TLS_CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    DEFAULT_TLS_CONFIG
        .get_or_init(|| Arc::new(build_default_tls_config()))
        .clone()
}

#[cfg(feature = "http-fetch")]
fn build_default_tls_config() -> rustls::ClientConfig {
    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Ok(native_certs) = rustls_native_certs::load_native_certs() {
        let (_added, _rejected) = root_store.add_parsable_certificates(native_certs);
    }
    rustls::ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth()
}

#[cfg(feature = "http-fetch")]
#[derive(Debug, Clone)]
struct ParsedHttpUrl {
    scheme: String,
    host: String,
    ip_literal: Option<IpAddr>,
    port: u16,
    path_and_query: String,
}

#[cfg(feature = "http-fetch")]
impl ParsedHttpUrl {
    fn parse(raw: &str) -> Result<Self, FetchError> {
        if raw.bytes().any(|b| b < 0x21 || b == 0x7f) {
            return Err(FetchError::InvalidUrl {
                url: raw.to_owned(),
                reason: "URL contains control characters or whitespace".to_owned(),
            });
        }
        if raw.contains('#') {
            return Err(FetchError::InvalidUrl {
                url: raw.to_owned(),
                reason: "URL fragments (`#`) are forbidden in runtime archive URLs".to_owned(),
            });
        }
        let (scheme, rest) = raw
            .split_once("://")
            .ok_or_else(|| FetchError::InvalidUrl {
                url: raw.to_owned(),
                reason: "missing `://` scheme separator".to_owned(),
            })?;
        let scheme = scheme.to_ascii_lowercase();
        let default_port = match scheme.as_str() {
            "http" => 80u16,
            "https" => 443u16,
            other => {
                return Err(FetchError::UnsupportedScheme {
                    url: raw.to_owned(),
                    scheme: other.to_owned(),
                });
            }
        };

        let (authority, path_and_query) = match rest.find(['/', '?']) {
            Some(idx) => {
                let auth = &rest[..idx];
                let tail = &rest[idx..];
                let pq = if tail.starts_with('/') {
                    tail.to_owned()
                } else {
                    format!("/{tail}")
                };
                (auth, pq)
            }
            None => (rest, "/".to_owned()),
        };

        if authority.is_empty() || authority.contains('@') {
            return Err(FetchError::InvalidUrl {
                url: raw.to_owned(),
                reason: "empty host or embedded userinfo credentials forbidden".to_owned(),
            });
        }

        let target_input: Cow<'_, str> = if authority.starts_with('[') {
            if authority.ends_with(']') {
                Cow::Owned(format!("{authority}:{default_port}"))
            } else {
                Cow::Borrowed(authority)
            }
        } else if authority.contains(':') {
            Cow::Borrowed(authority)
        } else {
            Cow::Owned(format!("{authority}:{default_port}"))
        };

        let parsed_target =
            parse_net_host_port_target(&target_input).map_err(|reason| FetchError::InvalidUrl {
                url: raw.to_owned(),
                reason,
            })?;
        let (host, ip_literal) = match parsed_target.host {
            HostPortHost::Ip(ip) => (ip.to_string(), Some(ip)),
            HostPortHost::Domain(domain) => (domain, None),
        };

        Ok(Self {
            scheme,
            host,
            ip_literal,
            port: parsed_target.port,
            path_and_query,
        })
    }

    fn host_header(&self) -> String {
        let is_default = (self.scheme == "http" && self.port == 80)
            || (self.scheme == "https" && self.port == 443);
        let formatted_host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if is_default {
            formatted_host
        } else {
            format!("{formatted_host}:{}", self.port)
        }
    }

    fn resolve_redirect(&self, location: &str) -> Result<String, FetchError> {
        let loc = location.trim();
        if loc.is_empty()
            || loc
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err(FetchError::InvalidUrl {
                url: location.to_owned(),
                reason: "empty or control-character redirect Location".to_owned(),
            });
        }
        if let Some(colon_idx) = loc.find(':') {
            let prefix = &loc[..colon_idx];
            let has_delim_before = prefix.contains(['/', '?', '#']);
            let valid_scheme = !has_delim_before
                && !prefix.is_empty()
                && prefix.as_bytes()[0].is_ascii_alphabetic()
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
            if valid_scheme {
                if prefix.eq_ignore_ascii_case("http") || prefix.eq_ignore_ascii_case("https") {
                    if loc.get(colon_idx + 1..colon_idx + 3) != Some("//") {
                        return Err(FetchError::InvalidUrl {
                            url: loc.to_owned(),
                            reason: "redirect URL missing authority `//`".to_owned(),
                        });
                    }
                    return Ok(loc.to_owned());
                }
                return Err(FetchError::UnsupportedScheme {
                    url: loc.to_owned(),
                    scheme: prefix.to_ascii_lowercase(),
                });
            }
        }
        if loc.starts_with("//") {
            return Ok(format!("{}:{loc}", self.scheme));
        }
        let without_frag = loc.split('#').next().unwrap_or("");
        let (loc_path, loc_query) = match without_frag.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (without_frag, None),
        };
        let (base_path, base_query) = match self.path_and_query.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (self.path_and_query.as_str(), None),
        };
        let origin = format!("{}://{}", self.scheme, self.host_header());
        let (resolved_path, resolved_query) = if loc_path.is_empty() {
            (remove_dot_segments(base_path), loc_query.or(base_query))
        } else if loc_path.starts_with('/') {
            (remove_dot_segments(loc_path), loc_query)
        } else {
            let base_dir = match base_path.rsplit_once('/') {
                Some((dir, _)) => dir,
                None => "",
            };
            let merged = format!("{base_dir}/{loc_path}");
            (remove_dot_segments(&merged), loc_query)
        };
        match resolved_query {
            Some(q) => Ok(format!("{origin}{resolved_path}?{q}")),
            None => Ok(format!("{origin}{resolved_path}")),
        }
    }
}

/// RFC 3986 §5.2.4 dot-segment normalization on a URI path (never applied to `?query`).
#[cfg(feature = "http-fetch")]
fn remove_dot_segments(path: &str) -> String {
    let mut input = path;
    let mut out: Vec<&str> = Vec::new();
    let mut trailing_slash = false;
    while !input.is_empty() {
        if let Some(rest) = input.strip_prefix("../") {
            input = rest;
        } else if let Some(rest) = input.strip_prefix("./") {
            input = rest;
        } else if input.starts_with("/./") {
            input = &input[2..];
        } else if input == "/." {
            trailing_slash = true;
            break;
        } else if input.starts_with("/../") {
            out.pop();
            input = &input[3..];
        } else if input == "/.." {
            out.pop();
            trailing_slash = true;
            break;
        } else if input == "." || input == ".." {
            break;
        } else {
            let rest = input.strip_prefix('/').unwrap_or(input);
            match rest.find('/') {
                Some(idx) => {
                    out.push(&rest[..idx]);
                    input = &rest[idx..];
                }
                None => {
                    if !rest.is_empty() {
                        out.push(rest);
                        trailing_slash = false;
                    } else {
                        trailing_slash = true;
                    }
                    break;
                }
            }
        }
    }
    if out.is_empty() {
        "/".to_owned()
    } else if trailing_slash {
        format!("/{}/", out.join("/"))
    } else {
        format!("/{}", out.join("/"))
    }
}

#[cfg(feature = "http-fetch")]
impl RuntimeFetcher for HttpRuntimeFetcher {
    fn fetch(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, FetchError> {
        if has_file_scheme(url) {
            return match &self.local_mirror {
                Some(mirror) => mirror.fetch(url, max_bytes),
                None => Err(FetchError::UnsupportedScheme {
                    url: url.to_owned(),
                    scheme: "file".to_owned(),
                }),
            };
        }

        let mut current_url = url.to_owned();
        for hop in 0..=self.max_redirects {
            let parsed = ParsedHttpUrl::parse(&current_url)?;
            if parsed.scheme == "http" && !self.allow_insecure_http {
                return Err(FetchError::Denied {
                    url: current_url,
                    reason: "plaintext http:// is disabled; use https://".to_owned(),
                });
            }

            let is_https = parsed.scheme == "https";
            // Stage 1 (pre-DNS): enforce host/port/scheme policy before any DNS query.
            self.policy
                .check_host(&parsed.host, parsed.port, is_https)?;

            let addrs: Vec<SocketAddr> = match parsed.ip_literal {
                Some(ip) => vec![SocketAddr::new(ip, parsed.port)],
                None => {
                    std::net::ToSocketAddrs::to_socket_addrs(&(parsed.host.as_str(), parsed.port))
                        .map_err(|source| FetchError::Io {
                            url: current_url.clone(),
                            source,
                        })?
                        .collect()
                }
            };

            // Stage 2 (post-DNS / pre-connect): enforce SSRF policy on resolved addresses.
            self.policy
                .check_connect(&parsed.host, parsed.port, is_https, &addrs)?;

            let tcp = connect_validated_addrs(&addrs, self.connect_timeout, &current_url)?;
            tcp.set_read_timeout(Some(self.read_timeout))
                .map_err(|source| FetchError::Io {
                    url: current_url.clone(),
                    source,
                })?;
            tcp.set_write_timeout(Some(self.read_timeout))
                .map_err(|source| FetchError::Io {
                    url: current_url.clone(),
                    source,
                })?;

            let outcome = if is_https {
                let server_name = rustls::pki_types::ServerName::try_from(parsed.host.clone())
                    .map_err(|err| FetchError::Tls {
                        url: current_url.clone(),
                        detail: err.to_string(),
                    })?;
                let conn = rustls::ClientConnection::new(self.tls_config.clone(), server_name)
                    .map_err(|err| FetchError::Tls {
                        url: current_url.clone(),
                        detail: err.to_string(),
                    })?;
                let mut tls_stream = rustls::StreamOwned::new(conn, tcp);
                execute_http_get(
                    &mut tls_stream,
                    &parsed,
                    &current_url,
                    max_bytes,
                    &self.last_header_scan_steps,
                )?
            } else {
                let mut plain_stream = tcp;
                execute_http_get(
                    &mut plain_stream,
                    &parsed,
                    &current_url,
                    max_bytes,
                    &self.last_header_scan_steps,
                )?
            };

            match outcome {
                HttpOutcome::Body(bytes) => return Ok(bytes),
                HttpOutcome::Redirect(location) => {
                    if hop == self.max_redirects {
                        return Err(FetchError::TooManyRedirects {
                            url: current_url,
                            max_redirects: self.max_redirects,
                        });
                    }
                    current_url = parsed.resolve_redirect(&location)?;
                }
            }
        }

        Err(FetchError::TooManyRedirects {
            url: current_url,
            max_redirects: self.max_redirects,
        })
    }
}

#[cfg(feature = "http-fetch")]
enum HttpOutcome {
    Body(Vec<u8>),
    Redirect(String),
}

#[cfg(feature = "http-fetch")]
fn invalid_data_err(url: &str, msg: impl Into<String>) -> FetchError {
    FetchError::Io {
        url: url.to_owned(),
        source: io::Error::new(io::ErrorKind::InvalidData, msg.into()),
    }
}

#[cfg(feature = "http-fetch")]
fn connect_validated_addrs(
    addrs: &[SocketAddr],
    timeout: Duration,
    url: &str,
) -> Result<std::net::TcpStream, FetchError> {
    let mut last_err = None;
    for addr in addrs {
        match std::net::TcpStream::connect_timeout(addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(FetchError::Io {
        url: url.to_owned(),
        source: last_err.unwrap_or_else(|| {
            io::Error::new(io::ErrorKind::AddrNotAvailable, "no resolved addresses")
        }),
    })
}

#[cfg(feature = "http-fetch")]
#[derive(Debug, Clone)]
struct ParsedResponseHeaders {
    parsed_len: usize,
    status: u16,
    content_length: Option<u64>,
    chunked: bool,
    location: Option<String>,
}

#[cfg(feature = "http-fetch")]
fn verify_strict_crlf_headers(raw_headers: &[u8], url: &str) -> Result<(), FetchError> {
    for (i, &b) in raw_headers.iter().enumerate() {
        let prev = i.checked_sub(1).and_then(|p| raw_headers.get(p));
        if b == b'\n' && prev != Some(&b'\r') {
            return Err(invalid_data_err(
                url,
                "RFC 9112 violation: bare LF in HTTP response headers",
            ));
        }
        if b == b'\r' && raw_headers.get(i + 1) != Some(&b'\n') {
            return Err(invalid_data_err(
                url,
                "RFC 9112 violation: bare CR in HTTP response headers",
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "http-fetch")]
fn extract_validated_headers(
    url: &str,
    code: Option<u16>,
    parsed_len: usize,
    headers: &[httparse::Header<'_>],
) -> Result<ParsedResponseHeaders, FetchError> {
    let status = code.ok_or_else(|| invalid_data_err(url, "missing HTTP status code"))?;
    let mut content_length: Option<u64> = None;
    let mut chunked = false;
    let mut location: Option<String> = None;

    for h in headers {
        if h.name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(invalid_data_err(
                    url,
                    "duplicate Content-Length header rejected",
                ));
            }
            let s = std::str::from_utf8(h.value)
                .map_err(|_| invalid_data_err(url, "non-UTF-8 Content-Length header"))?
                .trim();
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid_data_err(url, "malformed Content-Length header"));
            }
            let n = s
                .parse::<u64>()
                .map_err(|_| invalid_data_err(url, "Content-Length integer overflow"))?;
            content_length = Some(n);
        } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
            if chunked {
                return Err(invalid_data_err(
                    url,
                    "duplicate Transfer-Encoding header rejected",
                ));
            }
            let s = std::str::from_utf8(h.value)
                .map_err(|_| invalid_data_err(url, "non-UTF-8 Transfer-Encoding header"))?
                .trim();
            if !s.eq_ignore_ascii_case("chunked") {
                return Err(invalid_data_err(
                    url,
                    format!(
                        "unsupported Transfer-Encoding `{s}`; only exact `chunked` is permitted"
                    ),
                ));
            }
            chunked = true;
        } else if h.name.eq_ignore_ascii_case("content-encoding") {
            let s = std::str::from_utf8(h.value)
                .map_err(|_| invalid_data_err(url, "non-UTF-8 Content-Encoding header"))?
                .trim();
            if !s.eq_ignore_ascii_case("identity") {
                return Err(invalid_data_err(
                    url,
                    format!("unsupported Content-Encoding `{s}`; only `identity` is permitted"),
                ));
            }
        } else if h.name.eq_ignore_ascii_case("location") {
            if location.is_some() {
                return Err(invalid_data_err(url, "duplicate Location header rejected"));
            }
            let s = std::str::from_utf8(h.value)
                .map_err(|_| invalid_data_err(url, "non-UTF-8 Location header"))?
                .trim();
            if s.is_empty() {
                return Err(invalid_data_err(url, "empty Location header rejected"));
            }
            location = Some(s.to_owned());
        }
    }

    if chunked && content_length.is_some() {
        return Err(invalid_data_err(
            url,
            "RFC 9112 smuggling guard: Transfer-Encoding and Content-Length cannot coexist",
        ));
    }

    Ok(ParsedResponseHeaders {
        parsed_len,
        status,
        content_length,
        chunked,
        location,
    })
}

#[cfg(feature = "http-fetch")]
fn parse_response_head(raw_headers: &[u8], url: &str) -> Result<ParsedResponseHeaders, FetchError> {
    verify_strict_crlf_headers(raw_headers, url)?;

    let mut fast_headers = [httparse::EMPTY_HEADER; 64];
    let mut fast_resp = httparse::Response::new(&mut fast_headers);
    match fast_resp.parse(raw_headers) {
        Ok(httparse::Status::Complete(parsed_len)) => {
            extract_validated_headers(url, fast_resp.code, parsed_len, fast_resp.headers)
        }
        Ok(httparse::Status::Partial) => {
            Err(invalid_data_err(url, "incomplete HTTP response headers"))
        }
        Err(httparse::Error::TooManyHeaders) => {
            let mut extended_headers = vec![httparse::EMPTY_HEADER; MAX_HTTP_HEADERS];
            let mut ext_resp = httparse::Response::new(&mut extended_headers);
            match ext_resp.parse(raw_headers) {
                Ok(httparse::Status::Complete(parsed_len)) => {
                    extract_validated_headers(url, ext_resp.code, parsed_len, ext_resp.headers)
                }
                Ok(httparse::Status::Partial) => {
                    Err(invalid_data_err(url, "incomplete HTTP response headers"))
                }
                Err(err) => Err(invalid_data_err(url, err.to_string())),
            }
        }
        Err(err) => Err(invalid_data_err(url, err.to_string())),
    }
}

#[cfg(feature = "http-fetch")]
fn scan_header_end_from(buf: &[u8], prev_len: usize, steps: &mut usize) -> Option<usize> {
    let start = prev_len.saturating_sub(3);
    if buf.len() < start + 4 {
        return None;
    }
    for (offset, window) in buf[start..].windows(4).enumerate() {
        *steps += 1;
        if window == b"\r\n\r\n" {
            return Some(start + offset + 4);
        }
    }
    None
}

#[cfg(feature = "http-fetch")]
fn execute_http_get<S: io::Read + io::Write>(
    stream: &mut S,
    parsed: &ParsedHttpUrl,
    url: &str,
    max_bytes: u64,
    scan_steps_sink: &AtomicUsize,
) -> Result<HttpOutcome, FetchError> {
    const MAX_HEADER_BYTES: usize = 64 * 1024;
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: cordis-bundle\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
        parsed.path_and_query,
        parsed.host_header()
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|source| FetchError::Io {
            url: url.to_owned(),
            source,
        })?;

    let mut header_buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut scan_steps = 0usize;
    let header_end = loop {
        let n = stream.read(&mut tmp).map_err(|source| FetchError::Io {
            url: url.to_owned(),
            source,
        })?;
        if n == 0 {
            scan_steps_sink.store(scan_steps, Ordering::Relaxed);
            return Err(FetchError::Io {
                url: url.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before HTTP headers completed",
                ),
            });
        }
        let prev_len = header_buf.len();
        header_buf.extend_from_slice(&tmp[..n]);
        let scan_cap = header_buf.len().min(MAX_HEADER_BYTES);
        if let Some(pos) = scan_header_end_from(&header_buf[..scan_cap], prev_len, &mut scan_steps)
        {
            break pos;
        }
        if header_buf.len() >= MAX_HEADER_BYTES {
            scan_steps_sink.store(scan_steps, Ordering::Relaxed);
            return Err(invalid_data_err(
                url,
                "HTTP response headers exceeded 64 KiB limit",
            ));
        }
    };
    scan_steps_sink.store(scan_steps, Ordering::Relaxed);

    let head = parse_response_head(&header_buf[..header_end], url)?;

    if matches!(head.status, 301 | 302 | 303 | 307 | 308) {
        let loc = head.location.ok_or(FetchError::HttpStatus {
            url: url.to_owned(),
            status: head.status,
        })?;
        return Ok(HttpOutcome::Redirect(loc));
    }

    if head.status != 200 {
        return Err(FetchError::HttpStatus {
            url: url.to_owned(),
            status: head.status,
        });
    }

    let leftover = &header_buf[head.parsed_len..];
    let mut combined = io::Read::chain(io::Cursor::new(leftover), stream);
    let body = if head.chunked {
        read_chunked_bounded(&mut combined, max_bytes, url)?
    } else {
        read_stream_bounded(&mut combined, head.content_length, max_bytes, url)?
    };
    Ok(HttpOutcome::Body(body))
}

#[cfg(feature = "http-fetch")]
fn read_stream_bounded<R: io::Read>(
    reader: &mut R,
    content_length: Option<u64>,
    max_bytes: u64,
    url: &str,
) -> Result<Vec<u8>, FetchError> {
    use io::Read as _;
    const MAX_INITIAL_CAPACITY: usize = 64 * 1024;
    let max_allowed = max_bytes.min(usize::MAX as u64);
    if let Some(expected) = content_length {
        if expected > max_allowed {
            return Err(FetchError::TooLarge {
                url: url.to_owned(),
                max_bytes,
            });
        }
        let cap = expected.min(MAX_INITIAL_CAPACITY as u64) as usize;
        let mut out = Vec::with_capacity(cap);
        io::Read::take(reader, expected)
            .read_to_end(&mut out)
            .map_err(|source| FetchError::Io {
                url: url.to_owned(),
                source,
            })?;
        if (out.len() as u64) != expected {
            return Err(FetchError::Io {
                url: url.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("expected {expected} bytes, received {}", out.len()),
                ),
            });
        }
        return Ok(out);
    }

    let mut out = Vec::new();
    let limit = max_allowed.saturating_add(1);
    io::Read::take(reader, limit)
        .read_to_end(&mut out)
        .map_err(|source| FetchError::Io {
            url: url.to_owned(),
            source,
        })?;
    if (out.len() as u64) > max_allowed {
        return Err(FetchError::TooLarge {
            url: url.to_owned(),
            max_bytes,
        });
    }
    Ok(out)
}

#[cfg(feature = "http-fetch")]
fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

#[cfg(feature = "http-fetch")]
fn read_strict_crlf_line<B: io::BufRead>(
    buf_reader: &mut B,
    line_buf: &mut Vec<u8>,
    max_line_bytes: usize,
    url: &str,
    eof_msg: &'static str,
) -> Result<(), FetchError> {
    use io::{BufRead as _, Read as _};
    line_buf.clear();
    let n = buf_reader
        .by_ref()
        .take(max_line_bytes as u64)
        .read_until(b'\n', line_buf)
        .map_err(|source| FetchError::Io {
            url: url.to_owned(),
            source,
        })?;
    if n == 0 {
        return Err(FetchError::Io {
            url: url.to_owned(),
            source: io::Error::new(io::ErrorKind::UnexpectedEof, eof_msg),
        });
    }
    if !line_buf.ends_with(b"\r\n") {
        return Err(invalid_data_err(
            url,
            "RFC 9112 violation: chunked framing line lacked CRLF terminator or exceeded maximum length",
        ));
    }
    if line_buf[..line_buf.len() - 2].contains(&b'\r') {
        return Err(invalid_data_err(
            url,
            "RFC 9112 violation: interior bare CR in chunked framing line",
        ));
    }
    Ok(())
}

#[cfg(feature = "http-fetch")]
fn has_forbidden_http_ctl(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|&b| matches!(b, 0x00..=0x08 | 0x0a..=0x1f | 0x7f))
}

#[cfg(feature = "http-fetch")]
fn validate_trailer_field(line_without_crlf: &[u8], url: &str) -> Result<(), FetchError> {
    let mut parts = line_without_crlf.splitn(2, |&b| b == b':');
    let name = parts.next().unwrap_or_default();
    let Some(val) = parts.next() else {
        return Err(invalid_data_err(
            url,
            "RFC 9112 violation: malformed chunked trailer field missing `:`",
        ));
    };
    if name.is_empty() || !name.iter().copied().all(is_tchar) {
        return Err(invalid_data_err(
            url,
            "RFC 9112 violation: invalid chunked trailer field name",
        ));
    }
    if has_forbidden_http_ctl(val) {
        return Err(invalid_data_err(
            url,
            "RFC 9112 violation: control byte in chunked trailer field value",
        ));
    }
    Ok(())
}

#[cfg(feature = "http-fetch")]
fn read_chunked_bounded<R: io::Read>(
    reader: &mut R,
    max_bytes: u64,
    url: &str,
) -> Result<Vec<u8>, FetchError> {
    use io::Read as _;
    const MAX_CHUNK_LINE_BYTES: usize = 4096;
    const MAX_TRAILER_LINES: usize = 64;
    let max_allowed = max_bytes.min(usize::MAX as u64);
    let mut buf_reader = io::BufReader::new(reader);
    let mut out = Vec::new();
    let mut line_buf = Vec::with_capacity(128);

    loop {
        read_strict_crlf_line(
            &mut buf_reader,
            &mut line_buf,
            MAX_CHUNK_LINE_BYTES,
            url,
            "unexpected EOF in chunked response",
        )?;
        let content = &line_buf[..line_buf.len() - 2];
        let mut ext_parts = content.splitn(2, |&b| b == b';');
        let size_part = ext_parts.next().unwrap_or_default();
        if let Some(ext) = ext_parts.next()
            && has_forbidden_http_ctl(ext)
        {
            return Err(invalid_data_err(
                url,
                "control character in chunk extension",
            ));
        }
        let size_trimmed = trim_ascii_ows(size_part);
        if size_trimmed.is_empty() || !size_trimmed.iter().all(u8::is_ascii_hexdigit) {
            return Err(invalid_data_err(
                url,
                "RFC 9112 violation: chunk size must be 1*HEXDIG without sign prefix",
            ));
        }
        let size_str = std::str::from_utf8(size_trimmed)
            .map_err(|_| invalid_data_err(url, "non-ASCII chunk size"))?;
        let chunk_len_u64 = u64::from_str_radix(size_str, 16)
            .map_err(|_| invalid_data_err(url, "chunk size overflowed u64"))?;
        if chunk_len_u64 == 0 {
            break;
        }
        let new_total = (out.len() as u64)
            .checked_add(chunk_len_u64)
            .ok_or_else(|| invalid_data_err(url, "cumulative chunked payload overflow"))?;
        if new_total > max_allowed {
            return Err(FetchError::TooLarge {
                url: url.to_owned(),
                max_bytes,
            });
        }
        let chunk_len = chunk_len_u64 as usize;
        let start = out.len();
        buf_reader
            .by_ref()
            .take(chunk_len_u64)
            .read_to_end(&mut out)
            .map_err(|source| FetchError::Io {
                url: url.to_owned(),
                source,
            })?;
        if out.len() - start != chunk_len {
            return Err(FetchError::Io {
                url: url.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "truncated chunk payload: expected {chunk_len} bytes, received {}",
                        out.len() - start
                    ),
                ),
            });
        }
        let mut crlf = [0u8; 2];
        buf_reader
            .read_exact(&mut crlf)
            .map_err(|source| FetchError::Io {
                url: url.to_owned(),
                source,
            })?;
        if crlf != *b"\r\n" {
            return Err(invalid_data_err(
                url,
                "invalid chunk payload terminator; expected CRLF",
            ));
        }
    }

    // Consume and validate optional trailer fields followed by terminal CRLF.
    for _ in 0..=MAX_TRAILER_LINES {
        read_strict_crlf_line(
            &mut buf_reader,
            &mut line_buf,
            MAX_CHUNK_LINE_BYTES,
            url,
            "unexpected EOF in chunked trailer section",
        )?;
        if line_buf == b"\r\n" {
            return Ok(out);
        }
        validate_trailer_field(&line_buf[..line_buf.len() - 2], url)?;
    }
    Err(invalid_data_err(
        url,
        "chunked trailer section exceeded maximum trailer count",
    ))
}

#[cfg(feature = "http-fetch")]
fn trim_ascii_ows(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|&b| !matches!(b, b' ' | b'\t'))
        .unwrap_or(bytes.len());
    let end = bytes[start..]
        .iter()
        .rposition(|&b| !matches!(b, b' ' | b'\t'))
        .map_or(start, |i| start + i + 1);
    &bytes[start..end]
}
