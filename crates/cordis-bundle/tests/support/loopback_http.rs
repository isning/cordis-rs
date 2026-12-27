//! Deterministic loopback `TcpListener` rig and `UrlAccessPolicy` hook recorder for `fetcher_protocol`.

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cordis_bundle::{FetchError, UrlAccessPolicy};
use parking_lot::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyCall {
    pub stage: &'static str,
    pub host: String,
    pub port: u16,
    pub is_https: bool,
}

pub struct OrderRecordingPolicy {
    calls: Mutex<Vec<PolicyCall>>,
    allow_port: Option<u16>,
    deny_hosts: Vec<String>,
}

impl OrderRecordingPolicy {
    pub fn allow_loopback_port(port: u16) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            allow_port: Some(port),
            deny_hosts: Vec::new(),
        })
    }

    pub fn deny_host_list(hosts: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            allow_port: None,
            deny_hosts: hosts.iter().map(|s| (*s).to_owned()).collect(),
        })
    }

    pub fn recorded_calls(&self) -> Vec<PolicyCall> {
        self.calls.lock().clone()
    }
}

impl UrlAccessPolicy for OrderRecordingPolicy {
    fn check_host(&self, host: &str, port: u16, is_https: bool) -> Result<(), FetchError> {
        self.calls.lock().push(PolicyCall {
            stage: "check_host",
            host: host.to_owned(),
            port,
            is_https,
        });
        if self
            .deny_hosts
            .iter()
            .any(|blocked| host.eq_ignore_ascii_case(blocked))
        {
            return Err(FetchError::Denied {
                url: format!("{host}:{port}"),
                reason: "pre-DNS check_host denied target".to_owned(),
            });
        }
        if let Some(allowed) = self.allow_port
            && port != allowed
        {
            return Err(FetchError::Denied {
                url: format!("{host}:{port}"),
                reason: format!("port {port} is outside allowed port {allowed}"),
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
        self.calls.lock().push(PolicyCall {
            stage: "check_connect",
            host: host.to_owned(),
            port,
            is_https,
        });
        if addrs.is_empty() || !addrs.iter().all(|a| a.ip().is_loopback()) {
            return Err(FetchError::Denied {
                url: format!("{host}:{port}"),
                reason: "loopback test rig allows 127.0.0.1/::1 only".to_owned(),
            });
        }
        if let Some(allowed) = self.allow_port
            && port != allowed
        {
            return Err(FetchError::Denied {
                url: format!("{host}:{port}"),
                reason: format!("connect port {port} != allowed {allowed}"),
            });
        }
        Ok(())
    }
}

pub fn serve_single_raw_response(raw: Vec<u8>) -> (SocketAddr, JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut req_buf = [0u8; 1024];
        let _ = stream.read(&mut req_buf);
        let _ = stream.write_all(&raw);
        let _ = stream.flush();
        1usize
    });
    (addr, handle)
}

pub fn serve_byte_by_byte_response(raw: Vec<u8>) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_nodelay(true);
        let mut req_buf = [0u8; 1024];
        let _ = stream.read(&mut req_buf);
        for chunk in raw.chunks(1) {
            if stream.write_all(chunk).is_err() {
                break;
            }
            let _ = stream.flush();
            thread::sleep(Duration::from_micros(30));
        }
    });
    (addr, handle)
}

pub fn assert_header_64k_and_policy_boundaries(mirror_fetcher: &cordis_bundle::LocalMirrorFetcher) {
    use cordis_bundle::{HttpRuntimeFetcher, PublicIpOnlyPolicy, RuntimeFetcher as _};

    assert!(matches!(
        mirror_fetcher.fetch("://missing-scheme", 64),
        Err(FetchError::UnsupportedScheme { scheme, .. }) if scheme == "<missing>"
    ));
    assert!(matches!(
        mirror_fetcher.fetch("no-scheme-at-all", 64),
        Err(FetchError::UnsupportedScheme { scheme, .. }) if scheme == "<missing>"
    ));
    assert!(matches!(
        mirror_fetcher.fetch("FTP://example.com/a", 64),
        Err(FetchError::UnsupportedScheme { scheme, .. }) if scheme == "ftp"
    ));
    for denied_host in ["", "localhost", "sub.LOCALHOST.", ".localhost"] {
        assert!(
            PublicIpOnlyPolicy
                .check_host(denied_host, 443, true)
                .is_err()
        );
    }
    for ok_host in ["notlocalhost", "example.com", "8.8.8.8"] {
        assert!(PublicIpOnlyPolicy.check_host(ok_host, 443, true).is_ok());
    }

    // 1. Exact 64 KiB (65_536-byte) header block ending with `\r\n\r\n` succeeds.
    let prefix = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Pad: ";
    let mut exact_64k = prefix.to_vec();
    exact_64k.resize(65_536 - 4, b'a');
    exact_64k.extend_from_slice(b"\r\n\r\nok64k");
    let (a1, s1) = serve_single_raw_response(exact_64k);
    let f1 = HttpRuntimeFetcher::new(
        OrderRecordingPolicy::allow_loopback_port(a1.port()) as Arc<dyn UrlAccessPolicy>
    )
    .allow_insecure_http(true);
    assert_eq!(f1.fetch(&format!("http://{a1}/h64k"), 5).unwrap(), b"ok64k");
    s1.join().unwrap();

    // 2. Exact 65_536 bytes without `\r\n\r\n` + EOF fails with 64 KiB limit (not EOF).
    let mut over_exact = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
    over_exact.resize(65_536, b'b');
    let (a2, s2) = serve_single_raw_response(over_exact);
    let f2 = HttpRuntimeFetcher::new(
        OrderRecordingPolicy::allow_loopback_port(a2.port()) as Arc<dyn UrlAccessPolicy>
    )
    .allow_insecure_http(true);
    let e2 = f2.fetch(&format!("http://{a2}/over1"), 5).unwrap_err();
    s2.join().unwrap();
    assert!(e2.to_string().contains("64 KiB"), "got {e2}");

    // 3. Staggered 100 + 65_600 bytes (skipping len == 65_536) without `\r\n\r\n` fails with 64 KiB limit.
    let l3 = TcpListener::bind("127.0.0.1:0").unwrap();
    let a3 = l3.local_addr().unwrap();
    let s3 = thread::spawn(move || {
        let (mut st, _) = l3.accept().unwrap();
        let mut req = [0u8; 512];
        let _ = st.read(&mut req);
        let _ = st.write_all(&[b'x'; 100]);
        let _ = st.flush();
        thread::sleep(Duration::from_millis(10));
        let _ = st.write_all(&vec![b'y'; 65_600]);
        let _ = st.flush();
    });
    let f3 = HttpRuntimeFetcher::new(
        OrderRecordingPolicy::allow_loopback_port(a3.port()) as Arc<dyn UrlAccessPolicy>
    )
    .allow_insecure_http(true);
    let e3 = f3.fetch(&format!("http://{a3}/over2"), 5).unwrap_err();
    s3.join().unwrap();
    assert!(e3.to_string().contains("64 KiB"), "got {e3}");
}
