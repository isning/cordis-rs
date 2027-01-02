//! Unit and integration tests for Level-0 `Sha256Digest`, `HexStr64`,
//! `serde_bare_hex`, zero-allocation formatting, and `FileStamp`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_permissions_contract::{HexStr64, Sha256Digest, Sha256DigestParseError};

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn sample_digest() -> Sha256Digest {
    let mut raw = [0u8; 32];
    for (i, b) in raw.iter_mut().enumerate() {
        *b = i as u8;
    }
    Sha256Digest::from_raw(raw)
}

#[test]
fn digest_roundtrips_and_rejects_non_canonical_inputs() {
    let d = sample_digest();
    let hex = d.to_hex();
    let prefixed = d.to_prefixed_string();
    assert_eq!(hex.len(), 64);
    assert_eq!(prefixed, format!("sha256:{hex}"));
    assert_eq!(d.to_string(), prefixed);
    assert_eq!(format!("{d:?}"), prefixed);
    assert_eq!(d.as_raw(), d.as_bytes());

    let hex_stack: HexStr64 = d.as_hex();
    assert_eq!(hex_stack.as_str(), hex.as_str());
    assert_eq!(&*hex_stack, hex.as_str());
    assert_eq!(hex_stack, hex.as_str());
    assert_eq!(hex_stack, hex);
    assert_eq!(hex_stack.to_string(), hex);
    let as_path: &std::path::Path = hex_stack.as_ref();
    assert_eq!(as_path, std::path::Path::new(&hex));
    let as_os: &std::ffi::OsStr = hex_stack.as_ref();
    assert_eq!(as_os, std::ffi::OsStr::new(&hex));

    assert_eq!(Sha256Digest::parse_hex(&hex), Ok(d));
    assert_eq!(Sha256Digest::parse_prefixed(&prefixed), Ok(d));
    assert_eq!(Sha256Digest::from_str(&prefixed), Ok(d));

    // Strict rejection cases.
    let upper = hex.to_ascii_uppercase();
    assert_eq!(Sha256Digest::parse_hex(&upper), Err(Sha256DigestParseError));
    assert_eq!(
        Sha256Digest::parse_prefixed(&format!("sha256:{upper}")),
        Err(Sha256DigestParseError)
    );
    assert_eq!(
        Sha256Digest::parse_hex(&prefixed),
        Err(Sha256DigestParseError)
    );
    assert_eq!(
        Sha256Digest::parse_prefixed(&hex),
        Err(Sha256DigestParseError)
    );
    assert_eq!(
        Sha256Digest::parse_hex(&format!(" {hex}")),
        Err(Sha256DigestParseError)
    );
    assert_eq!(
        Sha256Digest::parse_hex(&hex[..63]),
        Err(Sha256DigestParseError)
    );
    assert_eq!(
        Sha256Digest::parse_prefixed("md5:0000"),
        Err(Sha256DigestParseError)
    );
}

#[test]
fn stack_hex_and_display_perform_zero_heap_allocations() {
    use std::fmt::Write as _;

    struct Sink {
        buf: [u8; 128],
        len: usize,
    }

    impl std::fmt::Write for Sink {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let end = self.len + s.len();
            self.buf[self.len..end].copy_from_slice(s.as_bytes());
            self.len = end;
            Ok(())
        }
    }

    let d = sample_digest();
    let mut hex_buf = [0u8; 64];
    let mut sink = Sink {
        buf: [0u8; 128],
        len: 0,
    };

    ALLOC_COUNT.store(0, Ordering::Relaxed);
    let hex_slice = d.encode_hex_stack(&mut hex_buf);
    let _hex_val = d.as_hex();
    write!(sink, "{d}").expect("display to stack sink");
    let allocs = ALLOC_COUNT.load(Ordering::Relaxed);

    assert_eq!(allocs, 0, "expected zero heap allocations, got {allocs}");
    assert_eq!(hex_slice.len(), 64);
    assert_eq!(
        std::str::from_utf8(&sink.buf[..sink.len]).expect("utf8"),
        format!("sha256:{hex_slice}")
    );
}

#[cfg(feature = "serde")]
#[test]
fn serde_prefixed_and_bare_hex_roundtrip() {
    #[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq, Debug)]
    struct Holder {
        prefixed: Sha256Digest,
        #[serde(with = "cordis_permissions_contract::serde_bare_hex")]
        bare: Sha256Digest,
        #[serde(default, with = "cordis_permissions_contract::serde_bare_hex::option")]
        opt_some: Option<Sha256Digest>,
        #[serde(default, with = "cordis_permissions_contract::serde_bare_hex::option")]
        opt_none: Option<Sha256Digest>,
    }

    let d = sample_digest();
    let h = Holder {
        prefixed: d,
        bare: d,
        opt_some: Some(d),
        opt_none: None,
    };
    let json = serde_json::to_string(&h).expect("serialize");
    let hex = d.to_hex();
    assert!(json.contains(&format!(r#""prefixed":"sha256:{hex}""#)));
    assert!(json.contains(&format!(r#""bare":"{hex}""#)));
    assert!(json.contains(&format!(r#""opt_some":"{hex}""#)));
    assert!(json.contains(r#""opt_none":null"#));
    let decoded: Holder = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(decoded, h);
    assert_eq!(serde_json::to_value(d.as_hex()).expect("hex json"), hex);
}

#[cfg(all(feature = "fs", not(target_arch = "wasm32")))]
#[test]
fn read_regular_file_bounded_with_stamp_captures_fstat_metadata() {
    use cordis_permissions_contract::{SymlinkPolicy, read_regular_file_bounded_with_stamp};

    let dir = std::env::temp_dir().join(format!("cordis_stamp_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("payload.bin");
    std::fs::write(&path, b"hello-stamp").expect("write");

    let (bytes, stamp1) =
        read_regular_file_bounded_with_stamp(&path, 1024, SymlinkPolicy::NoFollow)
            .expect("read with stamp");
    assert_eq!(bytes, b"hello-stamp");
    #[cfg(unix)]
    {
        let s1 = stamp1.expect("unix stamp");
        assert_eq!(s1.len, 11);
        std::fs::write(&path, b"hello-stamp-updated").expect("overwrite");
        let (bytes2, stamp2) =
            read_regular_file_bounded_with_stamp(&path, 1024, SymlinkPolicy::NoFollow)
                .expect("read updated");
        assert_eq!(bytes2, b"hello-stamp-updated");
        let s2 = stamp2.expect("unix stamp 2");
        assert_eq!(s2.len, 19);
        assert_ne!(s1, s2);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
