//! Four-section table-driven & incremental-scan protocol suite for `cordis_bundle::fetcher`.
#![cfg(feature = "http-fetch")]

#[path = "support/loopback_http.rs"]
mod support;

use std::fs;
use std::io::Read as _;
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use cordis_bundle::{
    DenyAllUrlPolicy, FetchError, HttpRuntimeFetcher, LocalMirrorFetcher, MAX_HTTP_HEADERS,
    PublicIpOnlyPolicy, RuntimeFetcher, UrlAccessPolicy,
};
use support::{
    OrderRecordingPolicy, PolicyCall, serve_byte_by_byte_response, serve_single_raw_response,
};

// ============================================================================
// 1. Runner & Rig (Table Schemas & Batch Failure Collectors)
// ============================================================================

struct UrlParseAndPolicyCase {
    name: &'static str,
    url: &'static str,
    allow_insecure_http: bool,
    expect_denied: bool,
}

struct Rfc9112MalformedCorpusCase {
    name: &'static str,
    build_wire: fn() -> Vec<u8>,
    max_bytes: u64,
    expect_too_large: bool,
}

fn build_many_headers_response(header_count: usize, body: &[u8]) -> Vec<u8> {
    let mut head = String::from("HTTP/1.1 200 OK\r\n");
    for idx in 0..header_count.saturating_sub(2) {
        head.push_str(&format!("X-Cordis-Pad-{idx:03}: val-{idx:03}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let mut raw = head.into_bytes();
    raw.extend_from_slice(body);
    raw
}

// ============================================================================
// 2. Positive, Pre-DNS `check_host` Order & Per-Hop Redirect SSRF Table
// ============================================================================

const URL_PARSE_AND_POLICY_CASES: &[UrlParseAndPolicyCase] = &[
    UrlParseAndPolicyCase {
        name: "reject_zero_port_ipv4",
        url: "http://127.0.0.1:0/rt.bin",
        allow_insecure_http: true,
        expect_denied: false,
    },
    UrlParseAndPolicyCase {
        name: "reject_zero_port_ipv6",
        url: "http://[::1]:0/rt.bin",
        allow_insecure_http: true,
        expect_denied: false,
    },
    UrlParseAndPolicyCase {
        name: "reject_plus_prefixed_port",
        url: "http://127.0.0.1:+80/rt.bin",
        allow_insecure_http: true,
        expect_denied: false,
    },
    UrlParseAndPolicyCase {
        name: "reject_out_of_range_port_65536",
        url: "http://127.0.0.1:65536/rt.bin",
        allow_insecure_http: true,
        expect_denied: false,
    },
    UrlParseAndPolicyCase {
        name: "reject_non_canonical_numeric_ipv4",
        url: "http://127.1:8080/rt.bin",
        allow_insecure_http: true,
        expect_denied: false,
    },
    UrlParseAndPolicyCase {
        name: "reject_hex_numeric_ipv4",
        url: "http://0x7f.0.0.1:8080/rt.bin",
        allow_insecure_http: true,
        expect_denied: false,
    },
    UrlParseAndPolicyCase {
        name: "reject_userinfo_authority",
        url: "http://user@example.com:443/rt.bin",
        allow_insecure_http: true,
        expect_denied: false,
    },
    UrlParseAndPolicyCase {
        name: "reject_url_fragment",
        url: "https://example.com/rt.bin#frag",
        allow_insecure_http: true,
        expect_denied: false,
    },
    UrlParseAndPolicyCase {
        name: "reject_unclosed_ipv6_bracket",
        url: "http://[::1/rt.bin",
        allow_insecure_http: true,
        expect_denied: false,
    },
    UrlParseAndPolicyCase {
        name: "reject_query_only_plaintext_http_by_default",
        url: "http://example.com?archive=1",
        allow_insecure_http: false,
        expect_denied: true,
    },
    UrlParseAndPolicyCase {
        name: "reject_plaintext_http_by_default",
        url: "http://example.com/rt.bin",
        allow_insecure_http: false,
        expect_denied: true,
    },
    UrlParseAndPolicyCase {
        name: "pre_dns_block_localhost",
        url: "http://localhost:8080/rt.bin",
        allow_insecure_http: true,
        expect_denied: true,
    },
    UrlParseAndPolicyCase {
        name: "pre_dns_block_dot_localhost",
        url: "http://sub.LOCALHOST:8080/rt.bin",
        allow_insecure_http: true,
        expect_denied: true,
    },
    UrlParseAndPolicyCase {
        name: "pre_dns_block_metadata_ip",
        url: "http://169.254.169.254/latest",
        allow_insecure_http: true,
        expect_denied: true,
    },
];

#[test]
fn pre_dns_check_host_order_redirect_ssrf_and_mirror_confinement_hold() {
    let mut failures = Vec::new();
    for c in URL_PARSE_AND_POLICY_CASES {
        let fetcher = HttpRuntimeFetcher::new(Arc::new(PublicIpOnlyPolicy))
            .allow_insecure_http(c.allow_insecure_http);
        let err = fetcher.fetch(c.url, 1024).unwrap_err();
        let is_denied = matches!(err, FetchError::Denied { .. });
        let is_invalid = matches!(err, FetchError::InvalidUrl { .. });
        if c.expect_denied && !is_denied {
            failures.push(format!(
                "url_case [{}]: expected Denied, got {err:?}",
                c.name
            ));
        } else if !c.expect_denied && !is_invalid {
            failures.push(format!(
                "url_case [{}]: expected InvalidUrl, got {err:?}",
                c.name
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "url policy table failures:\n{}",
        failures.join("\n")
    );

    // 1. Pre-DNS `check_host` fires BEFORE DNS resolution on unresolvable hostnames.
    let deny_policy = OrderRecordingPolicy::deny_host_list(&["blocked.nonexistent.invalid"]);
    let pre_dns_fetcher =
        HttpRuntimeFetcher::new(Arc::clone(&deny_policy) as Arc<dyn UrlAccessPolicy>)
            .allow_insecure_http(true);
    let err = pre_dns_fetcher
        .fetch("http://blocked.nonexistent.invalid:8080/archive.bin", 1024)
        .unwrap_err();
    assert!(matches!(err, FetchError::Denied { .. }));
    assert_eq!(
        deny_policy.recorded_calls(),
        vec![PolicyCall {
            stage: "check_host",
            host: "blocked.nonexistent.invalid".to_owned(),
            port: 8080,
            is_https: false,
        }]
    );
    assert!(
        DenyAllUrlPolicy
            .check_host("example.com", 443, true)
            .is_err()
    );

    // 2. Valid 256-header (`MAX_HTTP_HEADERS`) response + `check_host -> check_connect` ordering.
    let raw_256 = build_many_headers_response(MAX_HTTP_HEADERS, b"max-headers-ok");
    let (addr_ok, srv_ok) = serve_single_raw_response(raw_256);
    let ok_policy = OrderRecordingPolicy::allow_loopback_port(addr_ok.port());
    let ok_fetcher = HttpRuntimeFetcher::new(Arc::clone(&ok_policy) as Arc<dyn UrlAccessPolicy>)
        .allow_insecure_http(true);
    let body = ok_fetcher
        .fetch(&format!("http://{addr_ok}/rt.bin"), 14)
        .unwrap();
    assert_eq!(body, b"max-headers-ok");
    srv_ok.join().unwrap();
    let calls = ok_policy.recorded_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        (calls[0].stage, calls[1].stage),
        ("check_host", "check_connect")
    );

    // 3. Redirect-to-disallowed-port/loopback SSRF block before dialing hop 2.
    let secret_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let secret_addr = secret_listener.local_addr().unwrap();
    secret_listener.set_nonblocking(true).unwrap();

    let redir_wire = format!(
        "HTTP/1.1 302 Found\r\nLocation: http://{secret_addr}/steal\r\nContent-Length: 0\r\n\r\n"
    )
    .into_bytes();
    let (hop1_addr, hop1_srv) = serve_single_raw_response(redir_wire);
    let hop1_only_policy = OrderRecordingPolicy::allow_loopback_port(hop1_addr.port());
    let redir_fetcher = HttpRuntimeFetcher::new(hop1_only_policy as Arc<dyn UrlAccessPolicy>)
        .allow_insecure_http(true)
        .with_max_redirects(3);
    let redir_err = redir_fetcher
        .fetch(&format!("http://{hop1_addr}/start"), 1024)
        .unwrap_err();
    assert!(matches!(redir_err, FetchError::Denied { .. }));
    assert!(
        secret_listener.accept().is_err(),
        "SSRF target listener on hop 2 must never receive a TCP connection"
    );
    hop1_srv.join().unwrap();

    // 4. Case-insensitive `FILE://` and RFC 8089 `FILE://LOCALHOST/` confined mirror reads.
    let mirror = tempfile::tempdir().unwrap();
    fs::create_dir_all(mirror.path().join("v1")).unwrap();
    fs::write(mirror.path().join("v1/rt.cordisrt"), b"mirror-payload").unwrap();
    let mirror_fetcher = LocalMirrorFetcher::new(mirror.path());
    let abs_localhost_url = format!("FILE://LOCALHOST{}/v1/rt.cordisrt", mirror.path().display());
    assert_eq!(
        mirror_fetcher.fetch(&abs_localhost_url, 64).unwrap(),
        b"mirror-payload"
    );
    assert_eq!(
        mirror_fetcher.fetch("FILE://v1/rt.cordisrt", 64).unwrap(),
        b"mirror-payload"
    );
    support::assert_header_64k_and_policy_boundaries(&mirror_fetcher);

    let no_mirror_http =
        HttpRuntimeFetcher::new(Arc::new(PublicIpOnlyPolicy)).allow_insecure_http(true);
    assert!(matches!(
        no_mirror_http.fetch("file://v1/rt.cordisrt", 64),
        Err(FetchError::UnsupportedScheme { .. })
    ));
    assert!(matches!(
        no_mirror_http.fetch("https://[::1]/rt.cordisrt", 64),
        Err(FetchError::Denied { .. })
    ));
    let with_mirror_http = HttpRuntimeFetcher::new(Arc::new(PublicIpOnlyPolicy))
        .with_local_mirror(mirror_fetcher.clone());
    assert_eq!(
        with_mirror_http.fetch("FILE://v1/rt.cordisrt", 64).unwrap(),
        b"mirror-payload"
    );

    // 5. HTTPS TLS handshake path, OWS/extension/trailer chunked body, unframed body, and status codes.
    let (tls_addr, tls_srv) = serve_single_raw_response(b"NOT_TLS_RECORD\r\n".to_vec());
    let tls_policy = OrderRecordingPolicy::allow_loopback_port(tls_addr.port());
    let tls_fetcher = HttpRuntimeFetcher::new(tls_policy as Arc<dyn UrlAccessPolicy>);
    assert!(
        tls_fetcher
            .fetch(&format!("https://{tls_addr}/tls"), 1024)
            .is_err()
    );
    tls_srv.join().unwrap();

    let (ok_chunk_addr, ok_chunk_srv) = serve_single_raw_response(
        b"HTTP/1.1 200 OK\r\nContent-Encoding: identity\r\nTransfer-Encoding: chunked\r\n\r\n \t5 \t;ext=ok\r\nhello\r\n0\r\nX-Trail: ok\r\n\r\n".to_vec(),
    );
    let ok_chunk_fetcher = HttpRuntimeFetcher::new(OrderRecordingPolicy::allow_loopback_port(
        ok_chunk_addr.port(),
    ) as Arc<dyn UrlAccessPolicy>)
    .allow_insecure_http(true);
    assert_eq!(
        ok_chunk_fetcher
            .fetch(&format!("http://{ok_chunk_addr}/ok"), 5)
            .unwrap(),
        b"hello"
    );
    ok_chunk_srv.join().unwrap();

    let (unframed_addr, unframed_srv) =
        serve_single_raw_response(b"HTTP/1.1 200 OK\r\n\r\nstreamed".to_vec());
    let unframed_fetcher = HttpRuntimeFetcher::new(OrderRecordingPolicy::allow_loopback_port(
        unframed_addr.port(),
    ) as Arc<dyn UrlAccessPolicy>)
    .allow_insecure_http(true);
    assert_eq!(
        unframed_fetcher
            .fetch(&format!("http://{unframed_addr}/u"), 8)
            .unwrap(),
        b"streamed"
    );
    unframed_srv.join().unwrap();

    for (raw_resp, max_redir, check_status) in [
        (
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".as_slice(),
            5usize,
            Some(404u16),
        ),
        (b"HTTP/1.1 302 Found\r\n\r\n".as_slice(), 5, Some(302)),
        (
            b"HTTP/1.1 302 Found\r\nLocation: /next\r\n\r\n".as_slice(),
            0,
            None,
        ),
    ] {
        let (st_addr, st_srv) = serve_single_raw_response(raw_resp.to_vec());
        let st_fetcher =
            HttpRuntimeFetcher::new(OrderRecordingPolicy::allow_loopback_port(st_addr.port())
                as Arc<dyn UrlAccessPolicy>)
            .allow_insecure_http(true)
            .with_max_redirects(max_redir);
        let st_err = st_fetcher
            .fetch(&format!("http://{st_addr}/st"), 64)
            .unwrap_err();
        st_srv.join().unwrap();
        match check_status {
            Some(code) => {
                assert!(matches!(st_err, FetchError::HttpStatus { status, .. } if status == code))
            }
            None => assert!(matches!(st_err, FetchError::TooManyRedirects { .. })),
        }
    }
}

// ============================================================================
// 3. Boundary & Fail-Closed Table (`Rfc9112MalformedCorpusCase`)
// ============================================================================

const RFC9112_MALFORMED_CORPUS_CASES: &[Rfc9112MalformedCorpusCase] = &[
    Rfc9112MalformedCorpusCase {
        name: "cl_plus_te_smuggling",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n".to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "duplicate_mismatching_content_length",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello!".to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "plus_prefixed_content_length",
        build_wire: || b"HTTP/1.1 200 OK\r\nContent-Length: +5\r\n\r\nhello".to_vec(),
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "too_many_headers_257",
        build_wire: || build_many_headers_response(MAX_HTTP_HEADERS + 1, b"x"),
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "bare_lf_in_response_headers",
        build_wire: || b"HTTP/1.1 200 OK\nContent-Length: 2\n\nOK".to_vec(),
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "non_exact_transfer_encoding_list",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n".to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "non_identity_content_encoding_gzip",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\n\x1f\x8b"
                .to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "plus_prefixed_chunk_size",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n+5\r\nhello\r\n0\r\n\r\n"
                .to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "non_hex_chunk_size",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5g\r\nhello\r\n0\r\n\r\n"
                .to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "bare_lf_in_chunk_size_line",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\nhello\r\n0\r\n\r\n".to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "u64_max_content_length_overflow",
        build_wire: || b"HTTP/1.1 200 OK\r\nContent-Length: 18446744073709551615\r\n\r\n".to_vec(),
        max_bytes: 1024,
        expect_too_large: true,
    },
    Rfc9112MalformedCorpusCase {
        name: "u64_max_chunk_size_overflow",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n".to_vec()
        },
        max_bytes: 1024,
        expect_too_large: true,
    },
    Rfc9112MalformedCorpusCase {
        name: "truncated_content_length_eof",
        build_wire: || b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabcd".to_vec(),
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "truncated_chunk_body_eof",
        build_wire: || b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel".to_vec(),
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "truncated_chunk_trailer_eof",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX-Trail: 1\r\n".to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "malformed_trailer_without_colon",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nBadTrailer\r\n\r\n".to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "leading_bare_lf_at_byte_0",
        build_wire: || b"\nHTTP/1.1 200 OK\r\n\r\n".to_vec(),
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "bare_cr_in_response_headers",
        build_wire: || b"HTTP/1.1 200 OK\rX-Bad: 1\r\n\r\n".to_vec(),
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "empty_content_length_value",
        build_wire: || b"HTTP/1.1 200 OK\r\nContent-Length:   \r\n\r\n".to_vec(),
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "duplicate_transfer_encoding",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "duplicate_location_header",
        build_wire: || b"HTTP/1.1 302 Found\r\nLocation: /a\r\nLocation: /b\r\n\r\n".to_vec(),
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "empty_location_header",
        build_wire: || b"HTTP/1.1 302 Found\r\nLocation:   \r\n\r\n".to_vec(),
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "headers_exceeding_64kib_with_terminator",
        build_wire: || {
            let mut v = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
            v.extend(std::iter::repeat_n(b'a', 66 * 1024));
            v.extend_from_slice(b"\r\n\r\n");
            v
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "headers_exceeding_64kib_without_terminator",
        build_wire: || {
            let mut v = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
            v.extend(std::iter::repeat_n(b'a', 66 * 1024));
            v
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "unframed_stream_exceeds_max_bytes",
        build_wire: || b"HTTP/1.1 200 OK\r\n\r\n0123456789".to_vec(),
        max_bytes: 4,
        expect_too_large: true,
    },
    Rfc9112MalformedCorpusCase {
        name: "interior_bare_cr_in_chunk_line",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;a\rb\r\nhello\r\n0\r\n\r\n"
                .to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "control_char_in_chunk_extension",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;ext=\x07\r\nhello\r\n0\r\n\r\n"
                .to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "empty_ows_only_chunk_size",
        build_wire: || b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n \t \r\n".to_vec(),
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "cumulative_chunked_exceeds_max_bytes",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n4\r\nefgh\r\n0\r\n\r\n".to_vec()
        },
        max_bytes: 6,
        expect_too_large: true,
    },
    Rfc9112MalformedCorpusCase {
        name: "empty_trailer_field_name",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n: val\r\n\r\n".to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "invalid_tchar_trailer_field_name",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nBad Name: val\r\n\r\n"
                .to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
    Rfc9112MalformedCorpusCase {
        name: "control_byte_in_trailer_field_value",
        build_wire: || {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX-Trail: \x07\r\n\r\n"
                .to_vec()
        },
        max_bytes: 1024,
        expect_too_large: false,
    },
];

#[test]
fn rfc9112_malformed_framing_corpus_fails_closed() {
    let mut failures = Vec::new();
    for c in RFC9112_MALFORMED_CORPUS_CASES {
        let (addr, srv) = serve_single_raw_response((c.build_wire)());
        let policy = OrderRecordingPolicy::allow_loopback_port(addr.port());
        let fetcher =
            HttpRuntimeFetcher::new(policy as Arc<dyn UrlAccessPolicy>).allow_insecure_http(true);
        let res = fetcher.fetch(&format!("http://{addr}/case"), c.max_bytes);
        srv.join().unwrap();
        match res {
            Ok(bytes) => failures.push(format!(
                "rfc9112 [{}]: unexpectedly succeeded ({}B)",
                c.name,
                bytes.len()
            )),
            Err(FetchError::TooLarge { .. }) if c.expect_too_large => {}
            Err(FetchError::Io { .. }) if !c.expect_too_large => {}
            Err(other) => {
                failures.push(format!("rfc9112 [{}]: unexpected error {other:?}", c.name))
            }
        }
    }
    assert!(
        failures.is_empty(),
        "RFC 9112 corpus failures:\n{}",
        failures.join("\n")
    );
}

// ============================================================================
// 4. Byte-by-Byte 256-Header `O(N)` Incremental Scan & Read-Timeout Probes
// ============================================================================

#[test]
fn byte_by_byte_256_headers_scan_stays_linear_and_read_timeout_fires() {
    let wire_64 = build_many_headers_response(64, b"ok64");
    let (addr_64, srv_64) = serve_byte_by_byte_response(wire_64);
    let fetcher_64 = HttpRuntimeFetcher::new(OrderRecordingPolicy::allow_loopback_port(
        addr_64.port(),
    ) as Arc<dyn UrlAccessPolicy>)
    .allow_insecure_http(true);
    assert_eq!(
        fetcher_64
            .fetch(&format!("http://{addr_64}/h64"), 1024)
            .unwrap(),
        b"ok64"
    );
    srv_64.join().unwrap();
    let steps_64 = fetcher_64.last_header_scan_steps();

    let wire_256 = build_many_headers_response(MAX_HTTP_HEADERS, b"ok256");
    let raw_256_len = wire_256.len();
    let (addr_256, srv_256) = serve_byte_by_byte_response(wire_256);
    let fetcher_256 = HttpRuntimeFetcher::new(OrderRecordingPolicy::allow_loopback_port(
        addr_256.port(),
    ) as Arc<dyn UrlAccessPolicy>)
    .allow_insecure_http(true);
    assert_eq!(
        fetcher_256
            .fetch(&format!("http://{addr_256}/h256"), 1024)
            .unwrap(),
        b"ok256"
    );
    srv_256.join().unwrap();
    let steps_256 = fetcher_256.last_header_scan_steps();

    let ratio = (steps_256 as f64) / (steps_64.max(1) as f64);
    assert!(
        steps_64 >= 200 && steps_256 > steps_64 * 2 && steps_256 <= raw_256_len * 2 && ratio < 6.0,
        "expected O(N) incremental header scan (steps_64={steps_64}, steps_256={steps_256}, raw_256_len={raw_256_len}, ratio={ratio:.2})"
    );

    // Deterministic read-timeout probe on stalled server socket.
    let stall_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stall_addr = stall_listener.local_addr().unwrap();
    let stall_srv = thread::spawn(move || {
        let (mut s, _) = stall_listener.accept().unwrap();
        let mut req = [0u8; 256];
        let _ = s.read(&mut req);
        thread::sleep(Duration::from_millis(350));
    });
    let timeout_fetcher =
        HttpRuntimeFetcher::new(OrderRecordingPolicy::allow_loopback_port(stall_addr.port())
            as Arc<dyn UrlAccessPolicy>)
        .allow_insecure_http(true)
        .with_connect_timeout(Duration::from_secs(2))
        .with_read_timeout(Duration::from_millis(75));
    assert!(matches!(
        timeout_fetcher.fetch(&format!("http://{stall_addr}/stall"), 1024),
        Err(FetchError::Io { .. })
    ));
    stall_srv.join().unwrap();
}
