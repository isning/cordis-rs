//! Confined regular-file opening, symlink/reparse rejection, FIFO non-blocking guard,
//! and bounded streaming reader tests for `cordis-permissions-contract` (`feature = "fs"`).

use std::error::Error as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use cordis_permissions_contract::{
    BoundedReadError, SymlinkPolicy, is_symlink_or_reparse, open_regular_file,
    read_open_file_bounded, read_regular_file_bounded,
};

// === 1. Runner & Rig ===

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct ScopedTempDir {
    path: PathBuf,
}

impl ScopedTempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cordis-perm-contract-fs-{}-{}-{label}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn assert_no_table_failures(suite_name: &str, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{suite_name} failed ({} row(s)):\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExpectedReadOutcome {
    OkLen(usize),
    SymlinkOrReparse,
    NotRegularFile,
    TooLarge,
    Io,
}

#[derive(Clone, Copy, Debug)]
struct FsOpenBoundedCase {
    label: &'static str,
    rel_name: &'static str,
    max_bytes: u64,
    policy: SymlinkPolicy,
    expected: ExpectedReadOutcome,
}

fn classify_outcome(res: &Result<Vec<u8>, BoundedReadError>) -> ExpectedReadOutcome {
    match res {
        Ok(bytes) => ExpectedReadOutcome::OkLen(bytes.len()),
        Err(BoundedReadError::SymlinkOrReparse { .. }) => ExpectedReadOutcome::SymlinkOrReparse,
        Err(BoundedReadError::NotRegularFile { .. }) => ExpectedReadOutcome::NotRegularFile,
        Err(BoundedReadError::TooLarge { .. }) => ExpectedReadOutcome::TooLarge,
        Err(BoundedReadError::Io { .. }) => ExpectedReadOutcome::Io,
    }
}

// === 2. Positive & Single-Field Perturbation Table ===

const POSITIVE_AND_PERTURBATION_CASES: &[FsOpenBoundedCase] = &[
    FsOpenBoundedCase {
        label: "empty_regular_file_zero_ceiling",
        rel_name: "empty.bin",
        max_bytes: 0,
        policy: SymlinkPolicy::NoFollow,
        expected: ExpectedReadOutcome::OkLen(0),
    },
    FsOpenBoundedCase {
        label: "exact_boundary_16_bytes_nofollow",
        rel_name: "sixteen.bin",
        max_bytes: 16,
        policy: SymlinkPolicy::NoFollow,
        expected: ExpectedReadOutcome::OkLen(16),
    },
    FsOpenBoundedCase {
        label: "u64_max_ceiling_safe_on_all_pointer_widths",
        rel_name: "sixteen.bin",
        max_bytes: u64::MAX,
        policy: SymlinkPolicy::NoFollow,
        expected: ExpectedReadOutcome::OkLen(16),
    },
    FsOpenBoundedCase {
        label: "symlink_allowed_under_follow_policy",
        rel_name: "link_to_sixteen.bin",
        max_bytes: 16,
        policy: SymlinkPolicy::Follow,
        expected: ExpectedReadOutcome::OkLen(16),
    },
];

#[test]
fn positive_and_perturbation_bounded_read_table_holds() {
    let dir = ScopedTempDir::new("positive");
    fs::write(dir.path().join("empty.bin"), b"").expect("write empty");
    fs::write(dir.path().join("sixteen.bin"), b"0123456789abcdef").expect("write sixteen");

    #[cfg(unix)]
    std::os::unix::fs::symlink(
        dir.path().join("sixteen.bin"),
        dir.path().join("link_to_sixteen.bin"),
    )
    .expect("create unix symlink");

    #[cfg(not(unix))]
    fs::write(dir.path().join("link_to_sixteen.bin"), b"0123456789abcdef").expect("write fallback");

    let mut failures = Vec::new();
    for row in POSITIVE_AND_PERTURBATION_CASES {
        let target = dir.path().join(row.rel_name);
        let res = read_regular_file_bounded(&target, row.max_bytes, row.policy);
        let got = classify_outcome(&res);
        if got != row.expected {
            failures.push(format!(
                "[{}] got={got:?} (raw={res:?}), expected={:?}",
                row.label, row.expected
            ));
        }
    }

    // Verify `open_regular_file` clears `O_NONBLOCK` on the returned regular-file descriptor.
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        let opened = open_regular_file(&dir.path().join("sixteen.bin"), SymlinkPolicy::NoFollow)
            .expect("open regular file");
        // SAFETY: `opened` is a live file descriptor owned by this scope.
        let fl = unsafe { libc::fcntl(opened.as_raw_fd(), libc::F_GETFL) };
        if fl < 0 || (fl & libc::O_NONBLOCK) != 0 {
            failures.push(format!(
                "open_regular_file left O_NONBLOCK set on regular file fd (flags={fl:#x})"
            ));
        }
    }

    assert_no_table_failures("positive_and_perturbation_bounded_read", &failures);
}

// === 3. Boundary & Fail-Closed Table ===

const FAIL_CLOSED_CASES: &[FsOpenBoundedCase] = &[
    FsOpenBoundedCase {
        label: "off_by_one_15_byte_ceiling_on_16_byte_file",
        rel_name: "sixteen.bin",
        max_bytes: 15,
        policy: SymlinkPolicy::NoFollow,
        expected: ExpectedReadOutcome::TooLarge,
    },
    FsOpenBoundedCase {
        label: "directory_rejected_as_not_regular_file",
        rel_name: "subdir",
        max_bytes: 1024,
        policy: SymlinkPolicy::NoFollow,
        expected: ExpectedReadOutcome::NotRegularFile,
    },
    FsOpenBoundedCase {
        label: "missing_file_returns_io_error",
        rel_name: "does_not_exist.bin",
        max_bytes: 1024,
        policy: SymlinkPolicy::NoFollow,
        expected: ExpectedReadOutcome::Io,
    },
    #[cfg(unix)]
    FsOpenBoundedCase {
        label: "symlink_rejected_under_nofollow_policy",
        rel_name: "link_to_sixteen.bin",
        max_bytes: 1024,
        policy: SymlinkPolicy::NoFollow,
        expected: ExpectedReadOutcome::SymlinkOrReparse,
    },
];

#[test]
fn boundary_and_fail_closed_bounded_read_table_holds() {
    let dir = ScopedTempDir::new("fail-closed");
    fs::write(dir.path().join("sixteen.bin"), b"0123456789abcdef").expect("write sixteen");
    fs::create_dir(dir.path().join("subdir")).expect("create subdir");

    #[cfg(unix)]
    {
        let link_path = dir.path().join("link_to_sixteen.bin");
        std::os::unix::fs::symlink(dir.path().join("sixteen.bin"), &link_path)
            .expect("create symlink");
        let sym_meta = fs::symlink_metadata(&link_path).expect("symlink metadata");
        assert!(is_symlink_or_reparse(&sym_meta));
    }

    let reg_meta = fs::symlink_metadata(dir.path().join("sixteen.bin")).expect("regular metadata");
    assert!(!is_symlink_or_reparse(&reg_meta));

    let mut failures = Vec::new();
    for row in FAIL_CLOSED_CASES {
        let target = dir.path().join(row.rel_name);
        let res = read_regular_file_bounded(&target, row.max_bytes, row.policy);
        let got = classify_outcome(&res);
        if got != row.expected {
            failures.push(format!(
                "[{}] got={got:?} (raw={res:?}), expected={:?}",
                row.label, row.expected
            ));
            continue;
        }
        if let Err(err) = &res {
            let rendered = err.to_string();
            if rendered.is_empty() {
                failures.push(format!("[{}] empty Display output", row.label));
            }
            let has_source = err.source().is_some();
            let expect_source = matches!(row.expected, ExpectedReadOutcome::Io);
            if has_source != expect_source {
                failures.push(format!(
                    "[{}] Error::source()={}, expected={expect_source}",
                    row.label, has_source
                ));
            }
        }
    }

    // Unix FIFO non-blocking fail-closed guard: opening a writerless FIFO must return
    // `NotRegularFile` immediately without hanging in `open(2)`.
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        let fifo_path = dir.path().join("trap.fifo");
        let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).expect("cstr fifo");
        // SAFETY: `c_fifo` is a valid NUL-terminated path inside our private temp directory.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let started = Instant::now();
        let res = open_regular_file(&fifo_path, SymlinkPolicy::NoFollow);
        let elapsed = started.elapsed();
        if !matches!(res, Err(BoundedReadError::NotRegularFile { .. })) {
            failures.push(format!("FIFO open expected NotRegularFile, got {res:?}"));
        }
        if elapsed > Duration::from_secs(2) {
            failures.push(format!("FIFO open blocked for {elapsed:?}"));
        }
    }

    // Mid-read growth guard: open regular file at 8 bytes, append 16 more bytes before
    // `read_open_file_bounded(..., max_bytes = 8)` reads from offset 0 — or verify streaming
    // `take(max_bytes + 1)` catches growth when initial file exceeds `max_bytes`.
    let grow_path = dir.path().join("growing.bin");
    fs::write(&grow_path, b"12345678").expect("write 8");
    let mut handle = open_regular_file(&grow_path, SymlinkPolicy::NoFollow).expect("open 8");
    fs::write(&grow_path, b"1234567890123456").expect("grow to 16");
    let grown_res = read_open_file_bounded(&mut handle, &grow_path, 8);
    if !matches!(
        grown_res,
        Err(BoundedReadError::TooLarge { max_bytes: 8, .. })
    ) {
        failures.push(format!(
            "mid-open grown file expected TooLarge(8), got {grown_res:?}"
        ));
    }

    if let Ok(mut dir_handle) = fs::File::open(dir.path().join("subdir")) {
        let dir_read = read_open_file_bounded(&mut dir_handle, &dir.path().join("subdir"), 64);
        if !matches!(dir_read, Err(BoundedReadError::NotRegularFile { .. })) {
            failures.push(format!(
                "read_open_file_bounded on directory fd expected NotRegularFile, got {dir_read:?}"
            ));
        }
    }

    #[cfg(target_os = "linux")]
    if let Ok(mut proc_f) = open_regular_file(
        std::path::Path::new("/proc/self/cmdline"),
        SymlinkPolicy::NoFollow,
    ) {
        let proc_res =
            read_open_file_bounded(&mut proc_f, std::path::Path::new("/proc/self/cmdline"), 1);
        if !matches!(
            proc_res,
            Err(BoundedReadError::TooLarge { max_bytes: 1, .. })
        ) {
            failures.push(format!(
                "/proc/self/cmdline streaming cap expected TooLarge, got {proc_res:?}"
            ));
        }
    }

    assert_no_table_failures("boundary_and_fail_closed_bounded_read", &failures);
}

// === 4. Concurrency / SplitMix64 / CountingAlloc Probes ===

#[cfg(unix)]
#[test]
fn concurrent_symlink_swap_never_reads_outside_secret_under_nofollow() {
    let dir = ScopedTempDir::new("race");
    let safe_file = dir.path().join("safe_source.txt");
    let outside_secret = dir.path().join("outside_secret.txt");
    let slot_path = dir.path().join("active_slot.txt");
    let staging_link = dir.path().join("staging_link.tmp");
    let staging_safe = dir.path().join("staging_safe.tmp");

    fs::write(&safe_file, b"PUBLIC_PAYLOAD").expect("write safe");
    fs::write(&outside_secret, b"TOP_SECRET_NEVER_READ").expect("write secret");
    fs::copy(&safe_file, &slot_path).expect("seed slot");

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(3));

    let swapper_stop = Arc::clone(&stop);
    let swapper_barrier = Arc::clone(&barrier);
    let swapper_secret = outside_secret.clone();
    let swapper_safe = safe_file.clone();
    let swapper_slot = slot_path.clone();
    let swapper_link = staging_link.clone();
    let swapper_copy = staging_safe.clone();

    let swapper = std::thread::spawn(move || {
        swapper_barrier.wait();
        while !swapper_stop.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&swapper_link);
            if std::os::unix::fs::symlink(&swapper_secret, &swapper_link).is_ok() {
                let _ = fs::rename(&swapper_link, &swapper_slot);
            }
            if fs::copy(&swapper_safe, &swapper_copy).is_ok() {
                let _ = fs::rename(&swapper_copy, &swapper_slot);
            }
        }
    });

    let mut readers = Vec::new();
    for _ in 0..2 {
        let reader_barrier = Arc::clone(&barrier);
        let reader_slot = slot_path.clone();
        readers.push(std::thread::spawn(move || {
            reader_barrier.wait();
            for _ in 0..400 {
                match read_regular_file_bounded(&reader_slot, 64, SymlinkPolicy::NoFollow) {
                    Ok(bytes) => {
                        assert_eq!(
                            bytes, b"PUBLIC_PAYLOAD",
                            "SymlinkPolicy::NoFollow leaked non-safe payload!"
                        );
                    }
                    Err(
                        BoundedReadError::SymlinkOrReparse { .. } | BoundedReadError::Io { .. },
                    ) => {}
                    Err(other) => panic!("unexpected error during symlink race: {other}"),
                }
            }
        }));
    }

    for r in readers {
        r.join().expect("reader thread panicked");
    }
    stop.store(true, Ordering::Relaxed);
    swapper.join().expect("swapper thread panicked");

    let regular = dir.path().join("nonblock_check.txt");
    fs::write(&regular, b"ok").expect("write nonblock_check");
    let opened = open_regular_file(&regular, SymlinkPolicy::NoFollow).expect("open_regular_file");
    use std::os::fd::AsRawFd as _;
    assert_eq!(
        unsafe { libc::fcntl(opened.as_raw_fd(), libc::F_GETFL) } & libc::O_NONBLOCK,
        0
    );
}

#[test]
fn read_open_file_bounded_handles_exact_ceiling_and_u64_max_limit() {
    let dir = ScopedTempDir::new("bounded-u64-max");
    let path = dir.path().join("bounded.bin");
    fs::write(&path, b"cordis-bounded-read").expect("write bounded.bin");

    let mut f_max = open_regular_file(&path, SymlinkPolicy::NoFollow).expect("open max");
    assert_eq!(
        cordis_permissions_contract::read_open_file_bounded(&mut f_max, &path, u64::MAX)
            .expect("read u64::MAX"),
        b"cordis-bounded-read"
    );

    let mut f_exact = open_regular_file(&path, SymlinkPolicy::NoFollow).expect("open exact");
    assert_eq!(
        cordis_permissions_contract::read_open_file_bounded(&mut f_exact, &path, 19)
            .expect("read exact 19 bytes"),
        b"cordis-bounded-read"
    );

    let mut f_short = open_regular_file(&path, SymlinkPolicy::NoFollow).expect("open short");
    assert!(matches!(
        cordis_permissions_contract::read_open_file_bounded(&mut f_short, &path, 18),
        Err(BoundedReadError::TooLarge { max_bytes: 18, .. })
    ));
}
