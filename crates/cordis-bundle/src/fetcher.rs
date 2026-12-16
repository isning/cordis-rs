//! Pluggable runtime archive fetchers and SSRF-resistant URL access policies.
//!
//! `cordis-bundle` stays strictly free of `cordis-permissions` and `tokio` by
//! accepting an injected [`UrlAccessPolicy`] trait object. Callers in `cordis-cli`
//! and `cordis-executor` can adapt `PermissionChecker::check_net_connect` to
//! [`UrlAccessPolicy`] while standalone callers can use [`PublicIpOnlyPolicy`] or
//! [`LocalMirrorFetcher`].

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;

use crate::safe_fs::{self, SafeFsError};
use crate::types::SafeRelPath;

/// Default maximum runtime archive download size (256 MiB).
pub const DEFAULT_MAX_FETCH_BYTES: u64 = 256 * 1024 * 1024;

/// Default TCP connect timeout for HTTP/HTTPS fetches.
pub const DEFAULT_FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default socket read/write timeout for HTTP/HTTPS fetches.
pub const DEFAULT_FETCH_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Default maximum HTTP redirect hops.
pub const DEFAULT_MAX_REDIRECTS: usize = 5;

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

/// Policy hook invoked after DNS resolution and **before** establishing a TCP connection.
///
/// Receiving the resolved `addrs` allows implementations to enforce SSRF rules against
/// private/loopback/link-local IP ranges and prevents DNS-rebinding TOCTOU when the
/// caller connects directly to the validated `SocketAddr`s.
pub trait UrlAccessPolicy: Send + Sync {
    /// Validates whether connecting to `(host, port)` via the resolved `addrs` is permitted.
    fn check_connect(
        &self,
        host: &str,
        port: u16,
        is_https: bool,
        addrs: &[SocketAddr],
    ) -> Result<(), FetchError>;
}

/// Fail-closed policy that denies every outbound network connection.
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAllUrlPolicy;

impl UrlAccessPolicy for DenyAllUrlPolicy {
    fn check_connect(
        &self,
        host: &str,
        port: u16,
        _is_https: bool,
        _addrs: &[SocketAddr],
    ) -> Result<(), FetchError> {
        Err(FetchError::Denied {
            url: format!("{host}:{port}"),
            reason: "outbound network access is disabled by policy".to_owned(),
        })
    }
}

/// Default SSRF guard that permits only globally routable public IP addresses.
///
/// Rejects loopback, RFC 1918 private, CGNAT (`100.64.0.0/10`), link-local,
/// unspecified, multicast, broadcast, IPv6 ULA (`fc00::/7`), and IPv4-mapped
/// IPv6 (`::ffff:0:0/96`) non-public addresses.
#[derive(Debug, Default, Clone, Copy)]
pub struct PublicIpOnlyPolicy;

impl UrlAccessPolicy for PublicIpOnlyPolicy {
    fn check_connect(
        &self,
        host: &str,
        port: u16,
        _is_https: bool,
        addrs: &[SocketAddr],
    ) -> Result<(), FetchError> {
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

/// Returns `true` if `ip` is loopback, private, link-local, CGNAT, ULA, multicast,
/// unspecified, broadcast, or an IPv4-mapped IPv6 address wrapping any of those.
#[must_use]
pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_v4(v4),
        IpAddr::V6(v6) => is_non_public_v6(v6),
    }
}

fn is_non_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // "This network" (0.0.0.0/8)
        || a == 0
        // Shared Address Space / CGNAT (100.64.0.0/10)
        || (a == 100 && (64..=127).contains(&b))
        // IETF Protocol Assignments (192.0.0.0/24)
        || (a == 192 && b == 0 && c == 0)
        // Benchmarking (198.18.0.0/15)
        || (a == 198 && (18..=19).contains(&b))
        // Reserved / Future use (240.0.0.0/4)
        || a >= 240
}

fn is_non_public_v6(ip: Ipv6Addr) -> bool {
    // IPv4-mapped IPv6 (::ffff:0:0/96)
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_non_public_v4(mapped);
    }
    let segs = ip.segments();
    let seg0 = segs[0];
    let seg1 = segs[1];
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique local (fc00::/7)
        || (seg0 & 0xfe00) == 0xfc00
        // Link-local unicast (fe80::/10)
        || (seg0 & 0xffc0) == 0xfe80
        // Deprecated site-local (fec0::/10)
        || (seg0 & 0xffc0) == 0xfec0
        // Discard-Only Address Block (100::/64)
        || (seg0 == 0x0100 && seg1 == 0 && segs[2] == 0 && segs[3] == 0)
        // Local-use NAT64 (64:ff9b:1::/48)
        || (seg0 == 0x0064 && seg1 == 0xff9b && segs[2] == 0x0001)
        // Teredo (2001::/32)
        || (seg0 == 0x2001 && seg1 == 0x0000)
        // Benchmarking (2001:2::/48)
        || (seg0 == 0x2001 && seg1 == 0x0002 && segs[2] == 0x0000)
        // ORCHID (2001:10::/28)
        || (seg0 == 0x2001 && (seg1 & 0xfff0) == 0x0010)
        // ORCHIDv2 (2001:20::/28)
        || (seg0 == 0x2001 && (seg1 & 0xfff0) == 0x0020)
        // Documentation (2001:db8::/32)
        || (seg0 == 0x2001 && seg1 == 0x0db8)
        // Documentation (3fff::/20)
        || (seg0 == 0x3fff && (seg1 & 0xf000) == 0x0000)
        // SRv6 SIDs (5f00::/16)
        || seg0 == 0x5f00
    {
        return true;
    }
    // Deprecated IPv4-compatible IPv6 (::/96, excluding :: and ::1 already caught above)
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
        let v4 = Ipv4Addr::from((u32::from(segs[6]) << 16) | u32::from(segs[7]));
        return is_non_public_v4(v4);
    }
    // IPv4-translated (::ffff:0:0:0/96)
    if segs[0..4] == [0, 0, 0, 0] && segs[4] == 0xffff && segs[5] == 0 {
        let v4 = Ipv4Addr::from((u32::from(segs[6]) << 16) | u32::from(segs[7]));
        return is_non_public_v4(v4);
    }
    // NAT64 well-known prefix (64:ff9b::/96)
    if seg0 == 0x0064 && seg1 == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
        let v4 = Ipv4Addr::from((u32::from(segs[6]) << 16) | u32::from(segs[7]));
        return is_non_public_v4(v4);
    }
    // 6to4 (2002::/16) — embeds IPv4 in segs[1..3]
    if seg0 == 0x2002 {
        let v4 = Ipv4Addr::from((u32::from(segs[1]) << 16) | u32::from(segs[2]));
        return is_non_public_v4(v4);
    }
    false
}

/// Synchronous, bounded runtime archive fetcher.
pub trait RuntimeFetcher: Send + Sync {
    /// Fetches raw archive bytes from `url`, failing closed if the payload exceeds `max_bytes`.
    fn fetch(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, FetchError>;
}

/// Local-mirror-only [`RuntimeFetcher`] that reads `file://` URLs strictly confined
/// under an explicitly configured `mirror_root` via [`crate::safe_fs`].
///
/// Rejects `http://`, `https://`, arbitrary filesystem paths outside `mirror_root`,
/// path traversal, and symbolic links.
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

    fn resolve_mirror_rel(&self, url: &str) -> Result<SafeRelPath, FetchError> {
        let rest = url.strip_prefix("file://").ok_or_else(|| {
            let scheme = url.split("://").next().unwrap_or("<missing>").to_owned();
            FetchError::UnsupportedScheme {
                url: url.to_owned(),
                scheme,
            }
        })?;
        // Strip optional `localhost` authority ONLY when followed by `/` (`file://localhost/path`),
        // never corrupting relative filenames like `file://localhost_runtime.so`.
        let path_part = if rest.starts_with("localhost/") {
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
        // RFC 8089 Windows drive-letter normalization: `/C:/...` -> `C:/...`.
        let normalized_part: &str = {
            let bytes = path_part.as_bytes();
            if cfg!(windows)
                && bytes.len() >= 4
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
                && bytes[3] == b'/'
            {
                &path_part[1..]
            } else {
                path_part
            }
        };
        let candidate = Path::new(normalized_part);
        let rel_str = if candidate.is_absolute() {
            let canonical_root = std::fs::canonicalize(&self.mirror_root).map_err(|source| {
                FetchError::Io {
                    url: url.to_owned(),
                    source,
                }
            })?;
            let strip_verbatim = |path: &Path| -> PathBuf {
                #[cfg(windows)]
                {
                    if let Some(s) = path.to_str() {
                        if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
                            return PathBuf::from(format!(r"\\{unc}"));
                        }
                        if let Some(rest) = s.strip_prefix(r"\\?\") {
                            return PathBuf::from(rest);
                        }
                    }
                }
                path.to_path_buf()
            };
            let canonical_root_norm = strip_verbatim(&canonical_root);
            let candidate_norm = strip_verbatim(candidate);
            let stripped = candidate_norm
                .strip_prefix(&self.mirror_root)
                .or_else(|_| candidate_norm.strip_prefix(&canonical_root))
                .or_else(|_| candidate_norm.strip_prefix(&canonical_root_norm))
                .map_err(|_| FetchError::Denied {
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
        SafeRelPath::parse(&rel_str).map_err(|err| FetchError::Denied {
            url: url.to_owned(),
            reason: err.to_string(),
        })
    }
}

impl RuntimeFetcher for LocalMirrorFetcher {
    fn fetch(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, FetchError> {
        let rel = self.resolve_mirror_rel(url)?;
        safe_fs::read_confined_file_bounded(&self.mirror_root, &rel, max_bytes).map_err(|source| {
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
        })
    }
}

/// Minimal synchronous bounded HTTP/1.1 GET fetcher backed by `std::net::TcpStream`,
/// `rustls`, `webpki-roots` / `rustls-native-certs`, and `httparse`.
#[cfg(feature = "http-fetch")]
pub struct HttpRuntimeFetcher {
    policy: std::sync::Arc<dyn UrlAccessPolicy>,
    connect_timeout: Duration,
    read_timeout: Duration,
    max_redirects: usize,
    allow_insecure_http: bool,
    local_mirror: Option<LocalMirrorFetcher>,
    tls_config: std::sync::Arc<rustls::ClientConfig>,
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
    pub fn new(policy: std::sync::Arc<dyn UrlAccessPolicy>) -> Self {
        let tls_config = std::sync::Arc::new(build_default_tls_config());
        Self {
            policy,
            connect_timeout: DEFAULT_FETCH_CONNECT_TIMEOUT,
            read_timeout: DEFAULT_FETCH_READ_TIMEOUT,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            allow_insecure_http: false,
            local_mirror: None,
            tls_config,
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
}

#[cfg(feature = "http-fetch")]
fn build_default_tls_config() -> rustls::ClientConfig {
    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Ok(native_certs) = rustls_native_certs::load_native_certs() {
        for cert in native_certs {
            let _ = root_store.add(cert);
        }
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
        let (scheme, rest) = raw.split_once("://").ok_or_else(|| FetchError::InvalidUrl {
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

        let (authority, path_and_query) = match rest.find(['/', '?', '#']) {
            Some(idx) => {
                let auth = &rest[..idx];
                let tail = &rest[idx..];
                let tail_no_frag = tail.split('#').next().unwrap_or("");
                let pq = if tail_no_frag.is_empty() {
                    "/".to_owned()
                } else if tail_no_frag.starts_with('/') {
                    tail_no_frag.to_owned()
                } else {
                    format!("/{tail_no_frag}")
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

        let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
            let close = after_open.find(']').ok_or_else(|| FetchError::InvalidUrl {
                url: raw.to_owned(),
                reason: "unterminated IPv6 host bracket".to_owned(),
            })?;
            let host = &after_open[..close];
            let port_part = &after_open[close + 1..];
            let port = if port_part.is_empty() {
                default_port
            } else if let Some(p) = port_part.strip_prefix(':') {
                p.parse::<u16>().map_err(|_| FetchError::InvalidUrl {
                    url: raw.to_owned(),
                    reason: format!("invalid port `{p}`"),
                })?
            } else {
                return Err(FetchError::InvalidUrl {
                    url: raw.to_owned(),
                    reason: "unexpected trailing characters after IPv6 host".to_owned(),
                });
            };
            (host.to_owned(), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            let port = p.parse::<u16>().map_err(|_| FetchError::InvalidUrl {
                url: raw.to_owned(),
                reason: format!("invalid port `{p}`"),
            })?;
            (h.to_owned(), port)
        } else {
            (authority.to_owned(), default_port)
        };

        if host.is_empty() {
            return Err(FetchError::InvalidUrl {
                url: raw.to_owned(),
                reason: "empty host".to_owned(),
            });
        }

        Ok(Self {
            scheme,
            host,
            port,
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
        // RFC 3986 §3.1 scheme detection: ALPHA *( ALPHA / DIGIT / "+" / "-" / "." ) ":"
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
        // Strip `#fragment` first per RFC 3986 §5.2 so `/` or `?` inside a fragment
        // never corrupts path/query resolution.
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
            (
                remove_dot_segments(base_path),
                loc_query.or(base_query),
            )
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
        } else if let Some(rest) = input.strip_prefix("/./") {
            input = &input[2..];
            let _ = rest;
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
        if url.starts_with("file://") {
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

            let addrs: Vec<SocketAddr> =
                std::net::ToSocketAddrs::to_socket_addrs(&(parsed.host.as_str(), parsed.port))
                    .map_err(|source| FetchError::Io {
                        url: current_url.clone(),
                        source,
                    })?
                    .collect();

            // Enforce SSRF policy on resolved addresses BEFORE connecting.
            let is_https = parsed.scheme == "https";
            self.policy
                .check_connect(&parsed.host, parsed.port, is_https, &addrs)?;

            // Connect directly to validated SocketAddrs (prevents DNS rebinding).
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

            let outcome = if parsed.scheme == "https" {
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
                execute_http_get(&mut tls_stream, &parsed, &current_url, max_bytes)?
            } else {
                let mut plain_stream = tcp;
                execute_http_get(&mut plain_stream, &parsed, &current_url, max_bytes)?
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
fn execute_http_get<S: io::Read + io::Write>(
    stream: &mut S,
    parsed: &ParsedHttpUrl,
    url: &str,
    max_bytes: u64,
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
    let header_end = loop {
        if let Some(pos) = find_header_end(&header_buf) {
            break pos;
        }
        if header_buf.len() >= MAX_HEADER_BYTES {
            return Err(FetchError::Io {
                url: url.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP response headers exceeded 64 KiB limit",
                ),
            });
        }
        let n = stream.read(&mut tmp).map_err(|source| FetchError::Io {
            url: url.to_owned(),
            source,
        })?;
        if n == 0 {
            return Err(FetchError::Io {
                url: url.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before HTTP headers completed",
                ),
            });
        }
        header_buf.extend_from_slice(&tmp[..n]);
    };

    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut headers);
    let parsed_len = match resp.parse(&header_buf[..header_end]) {
        Ok(httparse::Status::Complete(len)) => len,
        Ok(httparse::Status::Partial) => {
            return Err(FetchError::Io {
                url: url.to_owned(),
                source: io::Error::new(io::ErrorKind::InvalidData, "incomplete HTTP response"),
            });
        }
        Err(err) => {
            return Err(FetchError::Io {
                url: url.to_owned(),
                source: io::Error::new(io::ErrorKind::InvalidData, err.to_string()),
            });
        }
    };

    let status = resp.code.unwrap_or(0);
    let mut content_length: Option<u64> = None;
    let mut chunked = false;
    let mut location: Option<String> = None;
    for h in resp.headers.iter() {
        if h.name.eq_ignore_ascii_case("content-length") {
            if let Ok(s) = std::str::from_utf8(h.value)
                && let Ok(n) = s.trim().parse::<u64>()
            {
                content_length = Some(n);
            }
        } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
            if let Ok(s) = std::str::from_utf8(h.value)
                && s.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        } else if h.name.eq_ignore_ascii_case("location")
            && let Ok(s) = std::str::from_utf8(h.value)
        {
            location = Some(s.trim().to_owned());
        }
    }

    if matches!(status, 301 | 302 | 303 | 307 | 308) {
        let loc = location.ok_or_else(|| FetchError::HttpStatus {
            url: url.to_owned(),
            status,
        })?;
        return Ok(HttpOutcome::Redirect(loc));
    }

    if status != 200 {
        return Err(FetchError::HttpStatus {
            url: url.to_owned(),
            status,
        });
    }

    if let Some(len) = content_length
        && len > max_bytes
    {
        return Err(FetchError::TooLarge {
            url: url.to_owned(),
            max_bytes,
        });
    }

    let leftover = &header_buf[parsed_len..];
    let mut combined = io::Read::chain(io::Cursor::new(leftover), stream);
    let body = if chunked {
        read_chunked_bounded(&mut combined, max_bytes, url)?
    } else {
        read_stream_bounded(&mut combined, content_length, max_bytes, url)?
    };
    Ok(HttpOutcome::Body(body))
}

#[cfg(feature = "http-fetch")]
fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|idx| idx + 4)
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
    if let Some(expected) = content_length {
        if expected > max_bytes {
            return Err(FetchError::TooLarge {
                url: url.to_owned(),
                max_bytes,
            });
        }
        let cap = usize::try_from(expected)
            .unwrap_or(0)
            .min(MAX_INITIAL_CAPACITY);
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
    let limit = max_bytes.saturating_add(1);
    io::Read::take(reader, limit)
        .read_to_end(&mut out)
        .map_err(|source| FetchError::Io {
            url: url.to_owned(),
            source,
        })?;
    if out.len() as u64 > max_bytes {
        return Err(FetchError::TooLarge {
            url: url.to_owned(),
            max_bytes,
        });
    }
    Ok(out)
}

#[cfg(feature = "http-fetch")]
fn read_chunked_bounded<R: io::Read>(
    reader: &mut R,
    max_bytes: u64,
    url: &str,
) -> Result<Vec<u8>, FetchError> {
    use io::{BufRead as _, Read as _};
    const MAX_CHUNK_LINE_BYTES: usize = 4096;
    let mut buf_reader = io::BufReader::new(reader);
    let mut out = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = buf_reader
            .by_ref()
            .take(MAX_CHUNK_LINE_BYTES as u64)
            .read_line(&mut line)
            .map_err(|source| FetchError::Io {
                url: url.to_owned(),
                source,
            })?;
        if n == 0 {
            return Err(FetchError::Io {
                url: url.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF in chunked response",
                ),
            });
        }
        if !line.ends_with('\n') {
            return Err(FetchError::Io {
                url: url.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "chunk header line exceeded maximum length or lacked newline terminator",
                ),
            });
        }
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16).map_err(|_| FetchError::Io {
            url: url.to_owned(),
            source: io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"),
        })?;
        if chunk_len == 0 {
            break;
        }
        if (out.len() as u64).saturating_add(chunk_len as u64) > max_bytes {
            return Err(FetchError::TooLarge {
                url: url.to_owned(),
                max_bytes,
            });
        }
        let start = out.len();
        buf_reader
            .by_ref()
            .take(chunk_len as u64)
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
        // Consume and verify trailing CRLF after chunk payload.
        let mut crlf = [0u8; 2];
        buf_reader
            .read_exact(&mut crlf)
            .map_err(|source| FetchError::Io {
                url: url.to_owned(),
                source,
            })?;
        if crlf != *b"\r\n" {
            return Err(FetchError::Io {
                url: url.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid chunk payload terminator; expected CRLF",
                ),
            });
        }
    }
    Ok(out)
}
