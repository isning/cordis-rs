//! Four-section table-driven invariant and confinement suite for `ConfinedDir` and `OwnershipPolicy`.

#[path = "../../../tests/support/harness.rs"]
mod harness;

use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use cordis_bundle::{
    ConfinedDir, OwnershipPolicy, SafeFsError, SafeRelPath, SymlinkPolicy, mkdir_confined,
    open_confined_dir, open_confined_file, open_dir_nofollow, open_regular_file,
    read_confined_file_bounded, read_regular_file_utf8_bounded, verify_open_dir_security,
    verify_open_file_security,
};

use harness::{RaceBarrier, SplitMix64, with_serialized_fd_guard};

// === 1. Runner & Rig ===

fn assert_table_clean(suite: &str, failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{suite} failed ({} failure(s)):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[cfg(unix)]
fn unix_mode_bits(path: &Path) -> u32 {
    use std::os::unix::fs::MetadataExt as _;
    fs::symlink_metadata(path).expect("metadata").mode() & 0o777
}

// === 2. Positive & Single-Field Perturbation Table ===

#[cfg(unix)]
struct OwnershipPerturbationCase {
    name: &'static str,
    policy: OwnershipPolicy,
    file_mode: u32,
    dir_mode: u32,
    expect_ok: bool,
}

#[cfg(unix)]
impl OwnershipPerturbationCase {
    const fn row(
        name: &'static str,
        flags: (bool, bool, bool),
        file_mode: u32,
        dir_mode: u32,
        expect_ok: bool,
    ) -> Self {
        Self {
            name,
            policy: OwnershipPolicy {
                require_current_uid: flags.0,
                forbid_group_or_world_write: flags.1,
                forbid_group_or_world_access: flags.2,
            },
            file_mode,
            dir_mode,
            expect_ok,
        }
    }
}

#[cfg(unix)]
const OWNERSHIP_PERTURBATION_CASES: &[OwnershipPerturbationCase] = &[
    OwnershipPerturbationCase::row(
        "b000_all_disabled_0666",
        (false, false, false),
        0o666,
        0o777,
        true,
    ),
    OwnershipPerturbationCase::row(
        "b001_forbid_access_0640",
        (false, false, true),
        0o640,
        0o750,
        false,
    ),
    OwnershipPerturbationCase::row(
        "b001_forbid_access_0601",
        (false, false, true),
        0o601,
        0o701,
        false,
    ),
    OwnershipPerturbationCase::row(
        "b010_forbid_write_0644",
        (false, true, false),
        0o644,
        0o755,
        true,
    ),
    OwnershipPerturbationCase::row(
        "b010_forbid_write_0620",
        (false, true, false),
        0o620,
        0o720,
        false,
    ),
    OwnershipPerturbationCase::row(
        "b010_forbid_write_0602",
        (false, true, false),
        0o602,
        0o702,
        false,
    ),
    OwnershipPerturbationCase::row(
        "b011_forbid_both_0600",
        (false, true, true),
        0o600,
        0o700,
        true,
    ),
    OwnershipPerturbationCase::row(
        "b100_uid_only_0664",
        (true, false, false),
        0o664,
        0o775,
        true,
    ),
    OwnershipPerturbationCase::row(
        "b101_uid_access_0604",
        (true, false, true),
        0o604,
        0o704,
        false,
    ),
    OwnershipPerturbationCase {
        name: "b110_owner_writable_preset_0644",
        policy: OwnershipPolicy::owner_writable_only(),
        file_mode: 0o644,
        dir_mode: 0o755,
        expect_ok: true,
    },
    OwnershipPerturbationCase {
        name: "b110_owner_writable_preset_0664",
        policy: OwnershipPolicy::owner_writable_only(),
        file_mode: 0o664,
        dir_mode: 0o775,
        expect_ok: false,
    },
    OwnershipPerturbationCase {
        name: "b111_private_owner_preset_0600",
        policy: OwnershipPolicy::private_owner_only(),
        file_mode: 0o600,
        dir_mode: 0o700,
        expect_ok: true,
    },
    OwnershipPerturbationCase {
        name: "b111_private_owner_preset_0640",
        policy: OwnershipPolicy::private_owner_only(),
        file_mode: 0o640,
        dir_mode: 0o750,
        expect_ok: false,
    },
];

struct ConfinedDirPositiveCase {
    name: &'static str,
    rel_path: &'static str,
    initial_payload: &'static [u8],
    overwrite_payload: &'static [u8],
    unix_mode: u32,
}

const CONFINED_DIR_POSITIVE_CASES: &[ConfinedDirPositiveCase] = &[
    ConfinedDirPositiveCase {
        name: "root_leaf_write_truncate_and_exact_bound",
        rel_path: "manifest.json",
        initial_payload: b"{\"plugin_id\":\"alpha.demo\",\"version\":\"1.0.0\"}",
        overwrite_payload: b"{\"ok\":true}",
        unix_mode: 0o600,
    },
    ConfinedDirPositiveCase {
        name: "nested_three_level_subdir_auto_mkdir_and_umask_bypass_0660",
        rel_path: "locales/zh-hans/messages.json",
        initial_payload: b"{\"greeting\":\"hello-long-initial-payload\"}",
        overwrite_payload: b"{\"greeting\":\"hi\"}",
        unix_mode: 0o660,
    },
    ConfinedDirPositiveCase {
        name: "artifact_executable_bit_preserved_0755",
        rel_path: "artifacts/native/x86_64/libplugin.so",
        initial_payload: b"\x7fELF-initial",
        overwrite_payload: b"\x7fELF-updated-longer-payload",
        unix_mode: 0o755,
    },
];

#[test]
fn confined_dir_and_ownership_perturbation_tables_hold() {
    with_serialized_fd_guard(
        "safe_fs_confined_dir_positive_tables",
        || {
            let _ = tempfile::tempdir();
        },
        || {
            let mut failures = Vec::new();

            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

                let tmp = tempfile::tempdir().expect("tempdir");
                for case in OWNERSHIP_PERTURBATION_CASES {
                    let sub_dir = tmp.path().join(format!("dir_{}", case.name));
                    let file_path = tmp.path().join(format!("file_{}", case.name));
                    fs::create_dir(&sub_dir).expect("create_dir");
                    fs::write(&file_path, b"probe").expect("write");
                    fs::set_permissions(&sub_dir, fs::Permissions::from_mode(case.dir_mode))
                        .expect("chmod dir");
                    fs::set_permissions(&file_path, fs::Permissions::from_mode(case.file_mode))
                        .expect("chmod file");

                    let confined = ConfinedDir::open_root(&sub_dir).expect("open_root");
                    let root_meta = fs::symlink_metadata(confined.root()).expect("root_meta");
                    let handle_meta = confined.as_file().metadata().expect("handle_meta");
                    if root_meta.dev() != handle_meta.dev() || root_meta.ino() != handle_meta.ino()
                    {
                        failures.push(format!(
                            "[{}] ConfinedDir::as_file dev/ino mismatch against root()",
                            case.name
                        ));
                    }

                    let dir_res = confined.verify_security(case.policy);
                    let dir_fn_res =
                        verify_open_dir_security(confined.as_file(), &sub_dir, case.policy);
                    let f =
                        open_regular_file(&file_path, SymlinkPolicy::NoFollow).expect("open file");
                    let file_res = verify_open_file_security(&f, &file_path, case.policy);

                    if case.expect_ok {
                        if let Err(e) = dir_res.and(dir_fn_res).and(file_res) {
                            failures.push(format!("[{}] expected Ok, got {e:?}", case.name));
                        }
                    } else {
                        if !matches!(
                            dir_res,
                            Err(SafeFsError::InsecurePermissions { mode, .. }) if mode == (case.dir_mode & 0o777)
                        ) {
                            failures.push(format!(
                                "[{}] expected InsecurePermissions({:03o}) on dir, got {dir_res:?}",
                                case.name, case.dir_mode
                            ));
                        }
                        if !matches!(
                            file_res,
                            Err(SafeFsError::InsecurePermissions { mode, .. }) if mode == (case.file_mode & 0o777)
                        ) {
                            failures.push(format!(
                        "[{}] expected InsecurePermissions({:03o}) on file, got {file_res:?}",
                        case.name, case.file_mode
                    ));
                        }
                    }
                }
            }

            for case in CONFINED_DIR_POSITIVE_CASES {
                let tmp = tempfile::tempdir().expect("tempdir");
                let dir = ConfinedDir::open_root(tmp.path()).expect("open_root");
                let rel = SafeRelPath::parse(case.rel_path).expect("SafeRelPath");

                let written = match dir.write_file(&rel, case.initial_payload, case.unix_mode) {
                    Ok(p) => p,
                    Err(e) => {
                        failures.push(format!("[{}] initial write_file failed: {e:?}", case.name));
                        continue;
                    }
                };
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd as _;
                    let actual_mode = unix_mode_bits(&written);
                    if actual_mode != (case.unix_mode & 0o777) {
                        failures.push(format!(
                            "[{}] mode mismatch: expected {:03o}, got {:03o}",
                            case.name, case.unix_mode, actual_mode
                        ));
                    }
                    let (_p, opened) = dir.open_file(&rel).expect("open_file");
                    // SAFETY: `opened` is a live owned descriptor; `F_GETFL` reads status flags.
                    let fl = unsafe { libc::fcntl(opened.as_raw_fd(), libc::F_GETFL) };
                    if fl < 0 || (fl & libc::O_NONBLOCK) != 0 {
                        failures.push(format!(
                            "[{}] ConfinedDir::open_file left O_NONBLOCK set (flags={fl:#x})",
                            case.name
                        ));
                    }
                }

                match dir.read_file_bounded(&rel, case.initial_payload.len() as u64) {
                    Ok(ref bytes) if bytes == case.initial_payload => {}
                    other => failures.push(format!(
                        "[{}] exact max_bytes read mismatch: {other:?}",
                        case.name
                    )),
                }

                let alt_mode = if case.unix_mode == 0o600 {
                    0o644
                } else {
                    0o600
                };
                if let Err(e) = dir.write_file(&rel, case.overwrite_payload, alt_mode) {
                    failures.push(format!("[{}] rewrite failed: {e:?}", case.name));
                }
                #[cfg(unix)]
                if unix_mode_bits(&written) != (case.unix_mode & 0o777) {
                    failures.push(format!(
                        "[{}] overwrite altered existing file mode: expected {:03o}, got {:03o}",
                        case.name,
                        case.unix_mode,
                        unix_mode_bits(&written)
                    ));
                }
                match read_confined_file_bounded(
                    tmp.path(),
                    &rel,
                    case.overwrite_payload.len() as u64,
                ) {
                    Ok(ref bytes) if bytes == case.overwrite_payload => {}
                    other => failures.push(format!(
                        "[{}] post-rewrite payload mismatch: {other:?}",
                        case.name
                    )),
                }
                if let Ok(expected_utf8) = std::str::from_utf8(case.overwrite_payload) {
                    match dir.read_file_utf8_bounded(&rel, case.overwrite_payload.len() as u64) {
                        Ok(ref s) if s == expected_utf8 => {}
                        other => failures.push(format!(
                            "[{}] read_file_utf8_bounded mismatch: {other:?}",
                            case.name
                        )),
                    }
                    match read_regular_file_utf8_bounded(
                        &written,
                        case.overwrite_payload.len() as u64,
                        SymlinkPolicy::NoFollow,
                    ) {
                        Ok(ref s) if s == expected_utf8 => {}
                        other => failures.push(format!(
                            "[{}] read_regular_file_utf8_bounded mismatch: {other:?}",
                            case.name
                        )),
                    }
                }
            }

            // ConfinedDir::mkdir_all idempotency and repeated read_entry_names() consistency.
            {
                let tmp = tempfile::tempdir().expect("tempdir");
                let root = ConfinedDir::open_root(tmp.path()).expect("open_root");
                let sub_rel = SafeRelPath::parse("catalog/locales").expect("rel");
                let sub1 = root.mkdir_all(&sub_rel).expect("mkdir_all first");
                let sub2 = root.mkdir_all(&sub_rel).expect("mkdir_all second");
                assert_eq!(sub1.root(), sub2.root());
                #[cfg(unix)]
                if unix_mode_bits(sub1.root()) != 0o700 {
                    failures.push(format!(
                        "mkdir_all mode expected 0700, got {:03o}",
                        unix_mode_bits(sub1.root())
                    ));
                }

                for name in ["zh-Hans.json", "en.json", "ar.json"] {
                    let f_rel = SafeRelPath::parse_single_filename(name).expect("single");
                    sub1.write_file(&f_rel, b"{}", 0o600).expect("write");
                }
                let first_listing = sub1.read_entry_names().expect("listing 1");
                let second_listing = sub1.read_entry_names().expect("listing 2");
                let expected = vec![
                    "ar.json".to_owned(),
                    "en.json".to_owned(),
                    "zh-Hans.json".to_owned(),
                ];
                if first_listing != expected || second_listing != expected {
                    failures.push(format!(
                "read_entry_names repeated call mismatch: first={first_listing:?}, second={second_listing:?}"
            ));
                }

                let (sub_path, _sub_fd) =
                    open_confined_dir(tmp.path(), &sub_rel).expect("open_confined_dir");
                assert_eq!(sub_path, sub1.root());
                let mk_path =
                    mkdir_confined(tmp.path(), &SafeRelPath::parse("catalog/extra").unwrap())
                        .expect("mkdir_confined");
                assert!(mk_path.is_dir());
                let (_fp, _ff) = open_confined_file(
                    tmp.path(),
                    &SafeRelPath::parse("catalog/locales/en.json").unwrap(),
                )
                .expect("open_confined_file");
            }

            assert_table_clean("confined_dir_and_ownership_perturbation_tables", failures);
        },
    );
}

// === 3. Boundary & Fail-Closed Table ===

#[derive(Clone, Copy)]
enum EscapeVector {
    MissingRoot,
    RegularFileAsRoot,
    DirectoryLeafAsRegularFile,
    BoundedCapExceededByOneByte,
    InvalidUtf8Payload,
    #[cfg(unix)]
    SymlinkRoot,
    #[cfg(unix)]
    SymlinkIntermediateDir,
    #[cfg(unix)]
    RegularFileIntermediateSegment,
    #[cfg(unix)]
    LiveSymlinkLeafToOutsideSecret,
    #[cfg(unix)]
    DanglingSymlinkLeafToOutsideTarget,
    #[cfg(unix)]
    WriterlessFifoNonBlocking,
}

struct FsEscapeAttemptCase {
    name: &'static str,
    vector: EscapeVector,
}

impl FsEscapeAttemptCase {
    const fn row(name: &'static str, vector: EscapeVector) -> Self {
        Self { name, vector }
    }
}

const FS_ESCAPE_ATTEMPT_CASES: &[FsEscapeAttemptCase] = &[
    FsEscapeAttemptCase::row("missing_root_fails_closed", EscapeVector::MissingRoot),
    FsEscapeAttemptCase::row(
        "regular_file_as_root_rejected",
        EscapeVector::RegularFileAsRoot,
    ),
    FsEscapeAttemptCase::row(
        "directory_leaf_rejected",
        EscapeVector::DirectoryLeafAsRegularFile,
    ),
    FsEscapeAttemptCase::row(
        "max_bytes_minus_one_rejected",
        EscapeVector::BoundedCapExceededByOneByte,
    ),
    FsEscapeAttemptCase::row("invalid_utf8_rejected", EscapeVector::InvalidUtf8Payload),
    #[cfg(unix)]
    FsEscapeAttemptCase::row("symlink_root_rejected", EscapeVector::SymlinkRoot),
    #[cfg(unix)]
    FsEscapeAttemptCase::row(
        "symlink_intermediate_rejected",
        EscapeVector::SymlinkIntermediateDir,
    ),
    #[cfg(unix)]
    FsEscapeAttemptCase::row(
        "file_intermediate_rejected",
        EscapeVector::RegularFileIntermediateSegment,
    ),
    #[cfg(unix)]
    FsEscapeAttemptCase::row(
        "live_symlink_leaf_rejected",
        EscapeVector::LiveSymlinkLeafToOutsideSecret,
    ),
    #[cfg(unix)]
    FsEscapeAttemptCase::row(
        "dangling_symlink_leaf_rejected",
        EscapeVector::DanglingSymlinkLeafToOutsideTarget,
    ),
    #[cfg(unix)]
    FsEscapeAttemptCase::row(
        "writerless_fifo_nonblocking",
        EscapeVector::WriterlessFifoNonBlocking,
    ),
];

fn run_escape_case(case: &FsEscapeAttemptCase) -> Result<(), String> {
    let sandbox = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = sandbox.path().join("confined_root");
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let outside = sandbox.path().join("outside_zone");
    fs::create_dir_all(&outside).map_err(|e| e.to_string())?;

    match case.vector {
        EscapeVector::MissingRoot => {
            let missing = sandbox.path().join("does_not_exist");
            if !matches!(
                ConfinedDir::open_root(&missing),
                Err(SafeFsError::Io { ref source, .. }) if source.kind() == io::ErrorKind::NotFound
            ) {
                return Err("expected NotFound on missing root".to_owned());
            }
        }
        EscapeVector::RegularFileAsRoot => {
            let file_root = sandbox.path().join("plain_file.bin");
            fs::write(&file_root, b"not-a-dir").unwrap();
            if !matches!(
                ConfinedDir::open_root(&file_root),
                Err(SafeFsError::NotDirectory { .. })
            ) {
                return Err("ConfinedDir::open_root accepted regular file".to_owned());
            }
            if !matches!(
                open_dir_nofollow(&file_root),
                Err(SafeFsError::NotDirectory { .. })
            ) {
                return Err("open_dir_nofollow accepted regular file".to_owned());
            }
            let f = open_regular_file(&file_root, SymlinkPolicy::NoFollow).unwrap();
            if !matches!(
                verify_open_dir_security(&f, &file_root, OwnershipPolicy::private_owner_only()),
                Err(SafeFsError::NotDirectory { .. })
            ) {
                return Err("verify_open_dir_security accepted regular file handle".to_owned());
            }
            let dir_fd = open_dir_nofollow(&root).unwrap();
            if !matches!(
                verify_open_file_security(&dir_fd, &root, OwnershipPolicy::private_owner_only()),
                Err(SafeFsError::NotRegularFile { .. })
            ) {
                return Err("verify_open_file_security accepted directory handle".to_owned());
            }
        }
        EscapeVector::DirectoryLeafAsRegularFile => {
            fs::create_dir(root.join("child_dir")).unwrap();
            let dir = ConfinedDir::open_root(&root).unwrap();
            let rel = SafeRelPath::parse("child_dir").unwrap();
            if !matches!(dir.open_file(&rel), Err(SafeFsError::NotRegularFile { .. })) {
                return Err("open_file accepted directory leaf".to_owned());
            }
            if !matches!(
                dir.write_file(&rel, b"x", 0o600),
                Err(SafeFsError::NotRegularFile { .. })
            ) {
                return Err("write_file accepted directory leaf".to_owned());
            }
        }
        EscapeVector::BoundedCapExceededByOneByte => {
            let dir = ConfinedDir::open_root(&root).unwrap();
            let rel = SafeRelPath::parse("bounded.bin").unwrap();
            let payload = b"0123456789abcdef";
            dir.write_file(&rel, payload, 0o600).unwrap();
            if !matches!(
                dir.read_file_bounded(&rel, (payload.len() - 1) as u64),
                Err(SafeFsError::TooLarge { max_bytes: 15, .. })
            ) {
                return Err("ConfinedDir::read_file_bounded missed max_bytes - 1 cap".to_owned());
            }
        }
        EscapeVector::InvalidUtf8Payload => {
            let dir = ConfinedDir::open_root(&root).unwrap();
            let rel = SafeRelPath::parse("non_utf8.bin").unwrap();
            let full_path = dir.write_file(&rel, &[0xff, 0xfe, 0xfd], 0o600).unwrap();
            for res in [
                dir.read_file_utf8_bounded(&rel, 16),
                read_regular_file_utf8_bounded(&full_path, 16, SymlinkPolicy::NoFollow),
            ] {
                if !matches!(
                    res,
                    Err(SafeFsError::Io { ref source, .. }) if source.kind() == io::ErrorKind::InvalidData
                ) {
                    return Err(format!(
                        "expected InvalidData on non-UTF-8 bytes, got {res:?}"
                    ));
                }
            }
        }
        #[cfg(unix)]
        EscapeVector::SymlinkRoot => {
            use std::os::unix::fs::symlink;
            let link_root = sandbox.path().join("symlink_root");
            symlink(&outside, &link_root).unwrap();
            if !matches!(
                ConfinedDir::open_root(&link_root),
                Err(SafeFsError::SymlinkOrEscape { .. })
            ) {
                return Err("ConfinedDir::open_root accepted symlink root".to_owned());
            }
            if !matches!(
                open_dir_nofollow(&link_root),
                Err(SafeFsError::SymlinkOrEscape { .. })
            ) {
                return Err("open_dir_nofollow accepted symlink root".to_owned());
            }
        }
        #[cfg(unix)]
        EscapeVector::SymlinkIntermediateDir => {
            use std::os::unix::fs::symlink;
            let outside_secret = outside.join("secret.txt");
            fs::write(&outside_secret, b"untouched").unwrap();
            symlink(&outside, root.join("linked_sub")).unwrap();

            let dir = ConfinedDir::open_root(&root).unwrap();
            let sub_rel = SafeRelPath::parse("linked_sub").unwrap();
            let deep_sub_rel = SafeRelPath::parse("linked_sub/new_child").unwrap();
            let file_rel = SafeRelPath::parse("linked_sub/secret.txt").unwrap();
            let create_rel = SafeRelPath::parse("linked_sub/pwned.txt").unwrap();

            for res in [
                dir.open_subdir(&sub_rel).map(|_| ()),
                dir.mkdir_all(&deep_sub_rel).map(|_| ()),
                dir.open_file(&file_rel).map(|_| ()),
                dir.write_file(&create_rel, b"pwned", 0o600).map(|_| ()),
            ] {
                if !matches!(res, Err(SafeFsError::SymlinkOrEscape { .. })) {
                    return Err(format!("intermediate symlink not rejected: {res:?}"));
                }
            }
            assert_eq!(fs::read(&outside_secret).unwrap(), b"untouched");
            assert!(!outside.join("pwned.txt").exists());
            assert!(!outside.join("new_child").exists());
        }
        #[cfg(unix)]
        EscapeVector::RegularFileIntermediateSegment => {
            fs::write(root.join("blocker"), b"file").unwrap();
            let dir = ConfinedDir::open_root(&root).unwrap();
            let sub_rel = SafeRelPath::parse("blocker/child").unwrap();
            let file_rel = SafeRelPath::parse("blocker/leaf.txt").unwrap();
            for res in [
                dir.open_subdir(&sub_rel).map(|_| ()),
                dir.mkdir_all(&sub_rel).map(|_| ()),
                dir.open_file(&file_rel).map(|_| ()),
                dir.write_file(&file_rel, b"x", 0o600).map(|_| ()),
            ] {
                if !matches!(res, Err(SafeFsError::NotDirectory { .. })) {
                    return Err(format!("file segment did not report NotDirectory: {res:?}"));
                }
            }
        }
        #[cfg(unix)]
        EscapeVector::LiveSymlinkLeafToOutsideSecret => {
            use std::os::unix::fs::symlink;
            let outside_secret = outside.join("vault.txt");
            fs::write(&outside_secret, b"top-secret-original").unwrap();
            symlink(&outside_secret, root.join("vault_link.txt")).unwrap();

            let dir = ConfinedDir::open_root(&root).unwrap();
            let rel = SafeRelPath::parse("vault_link.txt").unwrap();
            for (label, res) in [
                ("open_file", dir.open_file(&rel).map(|_| ())),
                (
                    "read_file_bounded",
                    dir.read_file_bounded(&rel, 64).map(|_| ()),
                ),
                (
                    "write_file",
                    dir.write_file(&rel, b"overwrite", 0o600).map(|_| ()),
                ),
            ] {
                if !matches!(res, Err(SafeFsError::SymlinkOrEscape { .. })) {
                    return Err(format!("{label} did not reject live symlink leaf: {res:?}"));
                }
            }
            assert_eq!(fs::read(&outside_secret).unwrap(), b"top-secret-original");
        }
        #[cfg(unix)]
        EscapeVector::DanglingSymlinkLeafToOutsideTarget => {
            use std::os::unix::fs::symlink;
            let outside_nonexistent = outside.join("must_never_be_created.txt");
            symlink(&outside_nonexistent, root.join("dangling.txt")).unwrap();
            let dir = ConfinedDir::open_root(&root).unwrap();
            let rel = SafeRelPath::parse("dangling.txt").unwrap();
            let res = dir.write_file(&rel, b"exploit", 0o600);
            if !matches!(res, Err(SafeFsError::SymlinkOrEscape { .. })) {
                return Err(format!(
                    "write_file did not reject dangling symlink: {res:?}"
                ));
            }
            assert!(!outside_nonexistent.exists());
        }
        #[cfg(unix)]
        EscapeVector::WriterlessFifoNonBlocking => {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt as _;

            let fifo_path = root.join("trap.fifo");
            let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
            // SAFETY: `c_fifo` is a valid NUL-terminated path inside `root`.
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

            let dir = ConfinedDir::open_root(&root).unwrap();
            let rel = SafeRelPath::parse("trap.fifo").unwrap();
            let started = Instant::now();
            let r1 = dir.open_file(&rel);
            let r2 = open_regular_file(&fifo_path, SymlinkPolicy::NoFollow);
            let r3 = open_regular_file(&fifo_path, SymlinkPolicy::Follow);
            let r4 = dir.write_file(&rel, b"probe", 0o600);
            // SAFETY: Nonblocking reader fd lets `O_WRONLY | O_NONBLOCK` succeed so post-open `fstat` rejects the FIFO.
            let rfd = unsafe {
                libc::open(
                    c_fifo.as_ptr(),
                    libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            let r5 = dir.write_file(&rel, b"probe", 0o600);
            if rfd >= 0 {
                unsafe {
                    let _ = libc::close(rfd);
                }
            }
            fs::create_dir_all(root.join("sub_dir")).unwrap();
            let sub_rel = SafeRelPath::parse("sub_dir").unwrap();
            let r6 = dir.write_file(&sub_rel, b"probe", 0o600);
            let elapsed = started.elapsed();

            if elapsed > Duration::from_millis(500) {
                return Err(format!("FIFO checks blocked for {elapsed:?}"));
            }
            if !matches!(r1, Err(SafeFsError::NotRegularFile { .. }))
                || !matches!(r2, Err(SafeFsError::NotRegularFile { .. }))
                || !matches!(r3, Err(SafeFsError::NotRegularFile { .. }))
                || r4.is_ok()
                || !matches!(r5, Err(SafeFsError::NotRegularFile { .. }))
                || !matches!(r6, Err(SafeFsError::NotRegularFile { .. }))
            {
                return Err(format!(
                    "FIFO/dir checks did not fail closed: r1={r1:?}, r2={r2:?}, r3={r3:?}, r4={r4:?}, r5={r5:?}, r6={r6:?}"
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn boundary_and_fail_closed_escape_table_holds() {
    with_serialized_fd_guard(
        "safe_fs_boundary_and_escape_table",
        || {
            let _ = tempfile::tempdir();
        },
        || {
            let mut failures = Vec::new();
            for case in FS_ESCAPE_ATTEMPT_CASES {
                if let Err(detail) = run_escape_case(case) {
                    failures.push(format!("[{}] {detail}", case.name));
                }
            }
            assert_table_clean("boundary_and_fail_closed_escape_table", failures);
        },
    );
}

// === 4. Concurrency, SplitMix64 & FD-Delta Probes ===

#[test]
fn concurrent_confined_dir_readers_and_entry_listers_preserve_zero_fd_delta() {
    with_serialized_fd_guard(
        "safe_fs_concurrent_confined_readers",
        || {
            let _ = tempfile::tempdir();
        },
        || {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dir = Arc::new(ConfinedDir::open_root(tmp.path()).expect("open_root"));
            for idx in 0..4usize {
                let rel = SafeRelPath::parse(&format!("item_{idx}.json")).unwrap();
                dir.write_file(&rel, format!("payload-{idx}").as_bytes(), 0o600)
                    .unwrap();
            }
            let barrier = RaceBarrier::new("confined_readers_start");
            let mut workers = Vec::new();
            for seed in 0..4u64 {
                let b = barrier.clone();
                let d = Arc::clone(&dir);
                workers.push(thread::spawn(move || {
                    let mut rng = SplitMix64::new(0x5AFE_F500 + seed);
                    b.arrive_and_wait_blocking();
                    for _ in 0..48 {
                        let idx = (rng.next_u64() as usize) % 4;
                        let rel = SafeRelPath::parse(&format!("item_{idx}.json")).unwrap();
                        let expected = format!("payload-{idx}");
                        assert_eq!(d.read_file_utf8_bounded(&rel, 64).unwrap(), expected);
                        assert_eq!(d.read_entry_names().unwrap().len(), 4);
                    }
                }));
            }
            barrier.release();
            for w in workers {
                w.join().expect("worker join");
            }
        },
    );
}
