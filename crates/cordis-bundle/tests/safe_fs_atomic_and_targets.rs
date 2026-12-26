//! Four-section table-driven invariant suite for confined target helpers, private temp dirs,
//! and parent-pinned `write_file_atomic`.

#[path = "../../../tests/support/harness.rs"]
mod harness;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use cordis_bundle::{
    ConfinedDir, SafeFsError, SafeRelPath, SymlinkPolicy, create_private_dir,
    create_private_temp_dir, create_private_temp_dir_in, ensure_parent_dirs_nofollow,
    ensure_private_dir, read_confined_target_bounded, read_confined_target_utf8_bounded,
    read_regular_file_bounded, write_confined_target, write_file_atomic,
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

fn run_guarded(label: &'static str, body: impl FnOnce()) {
    with_serialized_fd_guard(label, || drop(tempfile::tempdir()), body);
}

#[cfg(unix)]
fn unix_mode_bits(path: &Path) -> u32 {
    use std::os::unix::fs::MetadataExt as _;
    fs::symlink_metadata(path).expect("metadata").mode() & 0o777
}

fn has_atomic_staging_leftovers(dir: &Path) -> bool {
    fs::read_dir(dir)
        .expect("read_dir")
        .filter_map(Result::ok)
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".cordis-atomic-")
        })
}

// === 2. Positive & Single-Field Perturbation Table ===

#[derive(Clone, Copy)]
enum TargetGrantKind {
    DirectoryRoot { rel_child: &'static str },
    SingleFileRoot,
}

struct ConfinedTargetPositiveCase {
    name: &'static str,
    grant: TargetGrantKind,
    first_text: &'static str,
    second_text: &'static str,
    unix_mode: u32,
}

const CONFINED_TARGET_POSITIVE_CASES: &[ConfinedTargetPositiveCase] = &[
    ConfinedTargetPositiveCase {
        name: "directory_root_creates_intermediate_dirs_and_truncates_on_rewrite",
        grant: TargetGrantKind::DirectoryRoot {
            rel_child: "state/cache/entry.txt",
        },
        first_text: "initial-directory-confined-payload-0123456789",
        second_text: "short-update",
        unix_mode: 0o600,
    },
    ConfinedTargetPositiveCase {
        name: "single_file_root_creates_and_rewrites_exact_authorized_leaf",
        grant: TargetGrantKind::SingleFileRoot,
        first_text: "single-file-grant-initial-content-abcdef",
        second_text: "single-leaf",
        unix_mode: 0o600,
    },
    ConfinedTargetPositiveCase {
        name: "directory_root_top_level_leaf_mode_0640",
        grant: TargetGrantKind::DirectoryRoot {
            rel_child: "config.json",
        },
        first_text: "{\"a\":1}",
        second_text: "{\"a\":2,\"extended\":true}",
        unix_mode: 0o640,
    },
];

struct AtomicWritePositiveCase {
    name: &'static str,
    rel_target: &'static str,
    initial_bytes: &'static [u8],
    replacement_bytes: &'static [u8],
    initial_mode: u32,
    replacement_mode: u32,
}

const ATOMIC_WRITE_POSITIVE_CASES: &[AtomicWritePositiveCase] = &[
    AtomicWritePositiveCase {
        name: "lockfile_private_0600_to_0600_truncating_replace",
        rel_target: "locks/cordis.permissions.lock.json",
        initial_bytes: b"{\"schema_version\":1,\"plugins\":{\"demo\":true}}",
        replacement_bytes: b"{\"schema_version\":1}",
        initial_mode: 0o600,
        replacement_mode: 0o600,
    },
    AtomicWritePositiveCase {
        name: "bundle_manifest_0664_umask_bypass_and_native_artifact_0755",
        rel_target: "dist/artifacts/native/libplugin.so",
        initial_bytes: b"\x7fELF-v1",
        replacement_bytes: b"\x7fELF-v2-expanded",
        initial_mode: 0o664,
        replacement_mode: 0o755,
    },
];

#[test]
fn confined_target_and_atomic_write_positive_tables_hold() {
    run_guarded("safe_fs_targets_and_atomic_positive", || {
        let mut failures = Vec::new();

        for c in CONFINED_TARGET_POSITIVE_CASES {
            let tmp = tempfile::tempdir().expect("tempdir");
            let canon_tmp = fs::canonicalize(tmp.path()).expect("canon");
            let (mr, target) = match c.grant {
                TargetGrantKind::DirectoryRoot { rel_child } => {
                    (canon_tmp.clone(), canon_tmp.join(rel_child))
                }
                TargetGrantKind::SingleFileRoot => {
                    let leaf = canon_tmp.join("authorized_single.json");
                    (leaf.clone(), leaf)
                }
            };

            if let Err(e) =
                write_confined_target(&mr, &target, c.first_text.as_bytes(), c.unix_mode)
            {
                failures.push(format!("[{}] first write failed: {e:?}", c.name));
                continue;
            }
            #[cfg(unix)]
            if unix_mode_bits(&target) != (c.unix_mode & 0o777) {
                failures.push(format!(
                    "[{}] mode: {:03o}",
                    c.name,
                    unix_mode_bits(&target)
                ));
            }
            match read_confined_target_utf8_bounded(&mr, &target, c.first_text.len() as u64) {
                Ok(ref s) if s == c.first_text => {}
                other => failures.push(format!("[{}] first read mismatch: {other:?}", c.name)),
            }

            if let Err(e) =
                write_confined_target(&mr, &target, c.second_text.as_bytes(), c.unix_mode)
            {
                failures.push(format!("[{}] second write failed: {e:?}", c.name));
            }
            match read_confined_target_bounded(&mr, &target, c.second_text.len() as u64) {
                Ok(ref b) if b == c.second_text.as_bytes() => {}
                other => failures.push(format!("[{}] second read mismatch: {other:?}", c.name)),
            }
        }

        for case in ATOMIC_WRITE_POSITIVE_CASES {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dest = tmp.path().join(case.rel_target);
            ensure_parent_dirs_nofollow(&dest).expect("ensure_parent_dirs_nofollow");

            if let Err(e) = write_file_atomic(&dest, case.initial_bytes, case.initial_mode) {
                failures.push(format!(
                    "[{}] initial write_file_atomic failed: {e:?}",
                    case.name
                ));
                continue;
            }
            #[cfg(unix)]
            if unix_mode_bits(&dest) != (case.initial_mode & 0o777) {
                failures.push(format!(
                    "[{}] initial mode mismatch: {:03o}",
                    case.name,
                    unix_mode_bits(&dest)
                ));
            }

            if let Err(e) = write_file_atomic(&dest, case.replacement_bytes, case.replacement_mode)
            {
                failures.push(format!(
                    "[{}] replacement write_file_atomic failed: {e:?}",
                    case.name
                ));
                continue;
            }
            #[cfg(unix)]
            if unix_mode_bits(&dest) != (case.replacement_mode & 0o777) {
                failures.push(format!(
                    "[{}] replacement mode mismatch: {:03o}",
                    case.name,
                    unix_mode_bits(&dest)
                ));
            }
            let got = read_regular_file_bounded(
                &dest,
                case.replacement_bytes.len() as u64,
                SymlinkPolicy::NoFollow,
            )
            .expect("read replaced");
            if got != case.replacement_bytes {
                failures.push(format!("[{}] replaced bytes mismatch", case.name));
            }
            if has_atomic_staging_leftovers(dest.parent().unwrap()) {
                failures.push(format!("[{}] atomic staging temp file leaked", case.name));
            }
        }

        // Private dir, CurDir-normalized parent/target chains, & temp dir mode contracts.
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let canon_tmp = fs::canonicalize(tmp.path()).expect("canon");
            let curdir_dest = canon_tmp.join("./curdir_parent/./nested/./probe.json");
            ensure_parent_dirs_nofollow(&curdir_dest).expect("curdir ensure_parent_dirs");
            write_confined_target(&canon_tmp, &curdir_dest, b"{\"cur\":1}", 0o600)
                .expect("curdir write_confined_target");
            assert_eq!(
                read_confined_target_utf8_bounded(&canon_tmp, &curdir_dest, 64)
                    .expect("curdir read_confined_target"),
                "{\"cur\":1}"
            );
            let priv_dir = tmp.path().join("private_dir");
            create_private_dir(&priv_dir).expect("create_private_dir");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                assert_eq!(unix_mode_bits(&priv_dir), 0o700);
                fs::set_permissions(&priv_dir, fs::Permissions::from_mode(0o755))
                    .expect("chmod 0755");
                ensure_private_dir(&priv_dir).expect("ensure_private_dir");
                if unix_mode_bits(&priv_dir) != 0o700 {
                    failures.push(format!(
                        "ensure_private_dir did not tighten 0755 -> 0700 (got {:03o})",
                        unix_mode_bits(&priv_dir)
                    ));
                }
            }
            let g_tmp = create_private_temp_dir("cordis-safe-fs-test-").expect("global temp");
            let s_tmp =
                create_private_temp_dir_in(tmp.path(), ".cordis-in-test-").expect("scoped temp");
            #[cfg(unix)]
            {
                assert_eq!(unix_mode_bits(g_tmp.path()), 0o700);
                assert_eq!(unix_mode_bits(s_tmp.path()), 0o700);
            }
        }

        assert_table_clean("confined_target_and_atomic_write_positive_tables", failures);
    });
}

// === 3. Boundary & Fail-Closed Table ===

#[derive(Clone, Copy)]
enum TargetAndAtomicFailureKind {
    DirectoryRootRejectedAsSingleFileTarget,
    SiblingPrefixEscapeOutsideMatchedRoot,
    CapExceededAndInvalidUtf8OnConfinedTarget,
    ParentChainRejectsParentDirTraversal,
    PostWriteCommitFaultUnlinksStagingAndPreservesExisting,
    #[cfg(unix)]
    SymlinkParentRejectedByAtomicTempAndEnsure,
    #[cfg(unix)]
    LiveSymlinkTargetRejectedAcrossTargetAndAtomic,
    #[cfg(unix)]
    DanglingSymlinkTargetRejectedAcrossTargetAndAtomic,
}

struct TargetAndAtomicFailureCase {
    name: &'static str,
    kind: TargetAndAtomicFailureKind,
}

const TARGET_AND_ATOMIC_FAILURE_CASES: &[TargetAndAtomicFailureCase] = &[
    TargetAndAtomicFailureCase {
        name: "directory_root_rejected_as_single_file_target_and_atomic_dest",
        kind: TargetAndAtomicFailureKind::DirectoryRootRejectedAsSingleFileTarget,
    },
    TargetAndAtomicFailureCase {
        name: "sibling_prefix_escape_outside_matched_root_rejected",
        kind: TargetAndAtomicFailureKind::SiblingPrefixEscapeOutsideMatchedRoot,
    },
    TargetAndAtomicFailureCase {
        name: "cap_exceeded_and_invalid_utf8_fail_closed_on_confined_target",
        kind: TargetAndAtomicFailureKind::CapExceededAndInvalidUtf8OnConfinedTarget,
    },
    TargetAndAtomicFailureCase {
        name: "parent_chain_rejects_dotdot_traversal_segments",
        kind: TargetAndAtomicFailureKind::ParentChainRejectsParentDirTraversal,
    },
    TargetAndAtomicFailureCase {
        name: "post_write_commit_fault_unlinks_staging_and_preserves_existing_files",
        kind: TargetAndAtomicFailureKind::PostWriteCommitFaultUnlinksStagingAndPreservesExisting,
    },
    #[cfg(unix)]
    TargetAndAtomicFailureCase {
        name: "symlink_parent_rejected_by_ensure_temp_in_and_write_file_atomic",
        kind: TargetAndAtomicFailureKind::SymlinkParentRejectedByAtomicTempAndEnsure,
    },
    #[cfg(unix)]
    TargetAndAtomicFailureCase {
        name: "live_symlink_target_rejected_with_zero_temp_leftovers",
        kind: TargetAndAtomicFailureKind::LiveSymlinkTargetRejectedAcrossTargetAndAtomic,
    },
    #[cfg(unix)]
    TargetAndAtomicFailureCase {
        name: "dangling_symlink_target_never_creates_outside_file",
        kind: TargetAndAtomicFailureKind::DanglingSymlinkTargetRejectedAcrossTargetAndAtomic,
    },
];

fn run_target_and_atomic_failure_case(case: &TargetAndAtomicFailureCase) -> Result<(), String> {
    let sandbox = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = sandbox.path().join("confined_root");
    let outside = sandbox.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let canon_root = fs::canonicalize(&root).unwrap();

    match case.kind {
        TargetAndAtomicFailureKind::DirectoryRootRejectedAsSingleFileTarget => {
            let sub_dir = canon_root.join("nested_dir");
            fs::create_dir(&sub_dir).unwrap();
            let root_no_leaf = Path::new("/");
            assert!(matches!(
                read_confined_target_bounded(root_no_leaf, root_no_leaf, 16),
                Err(SafeFsError::NotRegularFile { .. })
            ));
            assert!(matches!(
                write_confined_target(root_no_leaf, root_no_leaf, b"x", 0o600),
                Err(SafeFsError::NotRegularFile { .. })
            ));
            assert!(matches!(
                write_file_atomic(root_no_leaf, b"x", 0o600),
                Err(SafeFsError::NotRegularFile { .. })
            ));
            if !matches!(
                read_confined_target_bounded(&canon_root, &canon_root, 64),
                Err(SafeFsError::NotRegularFile { .. })
            ) {
                return Err("read_confined_target_bounded accepted directory root".to_owned());
            }
            if !matches!(
                write_confined_target(&canon_root, &canon_root, b"x", 0o600),
                Err(SafeFsError::NotRegularFile { .. })
            ) {
                return Err("write_confined_target accepted directory root".to_owned());
            }
            if !matches!(
                write_file_atomic(&sub_dir, b"x", 0o600),
                Err(SafeFsError::NotRegularFile { .. })
            ) {
                return Err("write_file_atomic accepted directory destination".to_owned());
            }
            if has_atomic_staging_leftovers(&canon_root) {
                return Err(
                    "write_file_atomic leaked staging temp file on directory target".to_owned(),
                );
            }
        }
        TargetAndAtomicFailureKind::SiblingPrefixEscapeOutsideMatchedRoot => {
            let sibling = sandbox.path().join("confined_root_evil");
            fs::create_dir_all(&sibling).unwrap();
            let canon_sibling = fs::canonicalize(&sibling).unwrap();
            let evil_file = canon_sibling.join("secret.txt");
            fs::write(&evil_file, b"secret").unwrap();

            if !matches!(
                read_confined_target_bounded(&canon_root, &evil_file, 64),
                Err(SafeFsError::SymlinkOrEscape { .. })
            ) {
                return Err("read_confined_target_bounded allowed sibling prefix escape".to_owned());
            }
            if !matches!(
                write_confined_target(&canon_root, &evil_file, b"tampered", 0o600),
                Err(SafeFsError::SymlinkOrEscape { .. })
            ) {
                return Err("write_confined_target allowed sibling prefix escape".to_owned());
            }
            assert_eq!(fs::read(&evil_file).unwrap(), b"secret");
        }
        TargetAndAtomicFailureKind::CapExceededAndInvalidUtf8OnConfinedTarget => {
            let leaf = canon_root.join("raw.bin");
            write_confined_target(&canon_root, &leaf, &[0xff, 0xfe, 0xfd, 0xfc], 0o600).unwrap();
            use cordis_bundle::{
                BundleManifest, FetchError as FE, LocalMirrorFetcher, RuntimeFetcher as _,
            };
            let (m, ur) = (
                LocalMirrorFetcher::new(&canon_root),
                format!("file://{}", canon_root.display()),
            );
            assert!(matches!(m.fetch(&ur, 64), Err(FE::Denied { .. })));
            assert!(matches!(
                m.fetch(&format!("{ur}/raw.bin"), 2),
                Err(FE::TooLarge { max_bytes: 2, .. })
            ));
            assert!(matches!(
                m.fetch(&format!("{ur}/missing.bin"), 64),
                Err(FE::SafeFs { .. })
            ));
            assert!(BundleManifest::from_file(&leaf).is_err());
            #[cfg(unix)]
            {
                let m_link = canon_root.join("m_link.bin");
                std::os::unix::fs::symlink(&leaf, &m_link).unwrap();
                assert!(matches!(
                    m.fetch(&format!("{ur}/m_link.bin"), 64),
                    Err(FE::Denied { .. })
                ));
                assert!(BundleManifest::from_file(&m_link).is_err());
            }
            if !matches!(
                read_confined_target_bounded(&canon_root, &leaf, 3),
                Err(SafeFsError::TooLarge { max_bytes: 3, .. })
            ) {
                return Err("read_confined_target_bounded missed max_bytes - 1 cap".to_owned());
            }
            if !matches!(
                read_confined_target_utf8_bounded(&canon_root, &leaf, 16),
                Err(SafeFsError::Io { ref source, .. }) if source.kind() == io::ErrorKind::InvalidData
            ) {
                return Err("read_confined_target_utf8_bounded accepted invalid UTF-8".to_owned());
            }
        }
        TargetAndAtomicFailureKind::ParentChainRejectsParentDirTraversal => {
            ensure_parent_dirs_nofollow(Path::new("/")).unwrap();
            ensure_parent_dirs_nofollow(Path::new("bare_leaf.json")).unwrap();
            ensure_parent_dirs_nofollow(Path::new("./bare_leaf.json")).unwrap();
            for bad in [
                canon_root.join("a/../outside/file.json"),
                std::path::PathBuf::from("./../outside/file.json"),
            ] {
                if !matches!(
                    ensure_parent_dirs_nofollow(&bad),
                    Err(SafeFsError::SymlinkOrEscape { .. })
                ) {
                    return Err(format!("ensure_parent_dirs_nofollow accepted {:?}", bad));
                }
            }
            for bad_sub in [
                canon_root.join("sub/../outside.txt"),
                canon_root.join("sub/bad:colon.txt"),
            ] {
                if !matches!(
                    read_confined_target_bounded(&canon_root, &bad_sub, 16),
                    Err(SafeFsError::SymlinkOrEscape { .. })
                ) {
                    return Err(format!(
                        "read_confined_target_bounded accepted invalid target {:?}",
                        bad_sub
                    ));
                }
            }
            #[cfg(unix)]
            {
                use std::ffi::OsStr;
                use std::os::unix::ffi::OsStrExt as _;
                let non_utf8 = canon_root.join(OsStr::from_bytes(b"bad\xffname.txt"));
                assert!(matches!(
                    read_confined_target_bounded(&canon_root, &non_utf8, 16),
                    Err(SafeFsError::SymlinkOrEscape { .. })
                ));
                let nul_path = std::path::PathBuf::from("/tmp/cordis\0nul/leaf.txt");
                assert!(matches!(
                    write_file_atomic(&nul_path, b"x", 0o600),
                    Err(SafeFsError::Io { .. } | SafeFsError::SymlinkOrEscape { .. })
                ));
            }
        }
        TargetAndAtomicFailureKind::PostWriteCommitFaultUnlinksStagingAndPreservesExisting => {
            let preserved = canon_root.join("golden.json");
            write_file_atomic(&preserved, b"golden-v1", 0o600).unwrap();
            assert!(ensure_private_dir(&preserved.join("under_regular_file")).is_err());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let ro_dir = canon_root.join("readonly_dir");
                fs::create_dir(&ro_dir).unwrap();
                fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500)).unwrap();
                let ro_res = write_file_atomic(&ro_dir.join("denied.json"), b"x", 0o600);
                fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700)).unwrap();
                if ro_res.is_ok() && unsafe { libc::geteuid() } != 0 {
                    return Err("write_file_atomic succeeded inside 0500 read-only dir".to_owned());
                }
            }
            let overlong_leaf = canon_root.join("x".repeat(320));
            if write_file_atomic(&overlong_leaf, b"staged-payload-before-commit-fault", 0o600)
                .is_ok()
            {
                return Err("write_file_atomic accepted >NAME_MAX destination leaf".to_owned());
            }
            if fs::read(&preserved).unwrap() != b"golden-v1" {
                return Err("failed atomic commit corrupted sibling file".to_owned());
            }
            if has_atomic_staging_leftovers(&canon_root) {
                return Err(
                    "write_file_atomic leaked staged temp file after post-write renameat fault"
                        .to_owned(),
                );
            }
        }
        #[cfg(unix)]
        TargetAndAtomicFailureKind::SymlinkParentRejectedByAtomicTempAndEnsure => {
            use std::os::unix::fs::symlink;
            let link_parent = sandbox.path().join("link_parent");
            symlink(&outside, &link_parent).unwrap();
            if ensure_private_dir(&link_parent).is_ok() {
                return Err("ensure_private_dir accepted symlink target".to_owned());
            }
            if !matches!(
                ensure_parent_dirs_nofollow(&link_parent.join("sub/file.txt")),
                Err(SafeFsError::SymlinkOrEscape { .. })
            ) {
                return Err("ensure_parent_dirs_nofollow traversed symlink ancestor".to_owned());
            }
            if create_private_temp_dir_in(&link_parent, ".tmp-").is_ok() {
                return Err("create_private_temp_dir_in accepted symlink parent".to_owned());
            }
            if !matches!(
                write_file_atomic(&link_parent.join("escaped.json"), b"{}", 0o600),
                Err(SafeFsError::SymlinkOrEscape { .. })
            ) {
                return Err("write_file_atomic accepted symlink parent".to_owned());
            }
            assert!(!outside.join("escaped.json").exists());
        }
        #[cfg(unix)]
        TargetAndAtomicFailureKind::LiveSymlinkTargetRejectedAcrossTargetAndAtomic => {
            use std::os::unix::fs::symlink;
            let outside_secret = outside.join("vault.txt");
            fs::write(&outside_secret, b"vault-intact").unwrap();
            let leaf_link = canon_root.join("vault_link.txt");
            symlink(&outside_secret, &leaf_link).unwrap();

            for (label, res) in [
                (
                    "read_dir_root",
                    read_confined_target_bounded(&canon_root, &leaf_link, 64).map(|_| ()),
                ),
                (
                    "read_single_root",
                    read_confined_target_bounded(&leaf_link, &leaf_link, 64).map(|_| ()),
                ),
                (
                    "write_dir_root",
                    write_confined_target(&canon_root, &leaf_link, b"tamper", 0o600).map(|_| ()),
                ),
                (
                    "write_single_root",
                    write_confined_target(&leaf_link, &leaf_link, b"tamper", 0o600).map(|_| ()),
                ),
                (
                    "write_file_atomic",
                    write_file_atomic(&leaf_link, b"tamper", 0o600),
                ),
            ] {
                if !matches!(res, Err(SafeFsError::SymlinkOrEscape { .. })) {
                    return Err(format!("{label} did not reject live symlink: {res:?}"));
                }
            }
            assert_eq!(fs::read(&outside_secret).unwrap(), b"vault-intact");
            assert!(!has_atomic_staging_leftovers(&canon_root));
        }
        #[cfg(unix)]
        TargetAndAtomicFailureKind::DanglingSymlinkTargetRejectedAcrossTargetAndAtomic => {
            use std::os::unix::fs::symlink;
            let outside_missing = outside.join("never_created.txt");
            let dangling = canon_root.join("dangling.txt");
            symlink(&outside_missing, &dangling).unwrap();

            for (label, res) in [
                (
                    "write_dir_root",
                    write_confined_target(&canon_root, &dangling, b"exploit", 0o600).map(|_| ()),
                ),
                (
                    "write_single_root",
                    write_confined_target(&dangling, &dangling, b"exploit", 0o600).map(|_| ()),
                ),
                (
                    "write_file_atomic",
                    write_file_atomic(&dangling, b"exploit", 0o600),
                ),
            ] {
                if !matches!(res, Err(SafeFsError::SymlinkOrEscape { .. })) {
                    return Err(format!("{label} did not reject dangling symlink: {res:?}"));
                }
            }
            assert!(!outside_missing.exists());
            assert!(!has_atomic_staging_leftovers(&canon_root));
        }
    }
    Ok(())
}

#[test]
fn target_and_atomic_boundary_fail_closed_table_holds() {
    run_guarded("safe_fs_targets_and_atomic_boundary", || {
        let mut failures = Vec::new();
        for case in TARGET_AND_ATOMIC_FAILURE_CASES {
            if let Err(detail) = run_target_and_atomic_failure_case(case) {
                failures.push(format!("[{}] {detail}", case.name));
            }
        }
        assert_table_clean("target_and_atomic_boundary_fail_closed_table", failures);
    });
}

// === 4. Concurrency & Torn-Read Prevention Probe ===

#[test]
fn concurrent_atomic_write_and_bounded_read_never_expose_torn_bytes_or_leak_fds() {
    run_guarded("safe_fs_concurrent_atomic_write_read", || {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target: Arc<PathBuf> = Arc::new(tmp.path().join("lockfile.json"));

        let payload_a: Arc<Vec<u8>> =
            Arc::new(b"{\"generation\":\"alpha\",\"items\":[1,2,3]}".to_vec());
        let payload_b: Arc<Vec<u8>> = Arc::new(
            b"{\"generation\":\"bravo-extended-payload\",\"items\":[10,20,30,40,50,60,70,80]}"
                .to_vec(),
        );
        write_file_atomic(&target, &payload_a, 0o600).expect("seed atomic file");

        let start_barrier = RaceBarrier::new("atomic_write_read_start");
        let stop = Arc::new(AtomicBool::new(false));

        let writer_a = {
            let barrier = start_barrier.clone();
            let target = Arc::clone(&target);
            let pa = Arc::clone(&payload_a);
            let pb = Arc::clone(&payload_b);
            thread::spawn(move || {
                barrier.arrive_and_wait_blocking();
                for i in 0..80 {
                    let data = if i % 2 == 0 { &pa[..] } else { &pb[..] };
                    write_file_atomic(&target, data, 0o600).expect("writer_a atomic write");
                }
            })
        };

        let writer_b = {
            let barrier = start_barrier.clone();
            let target = Arc::clone(&target);
            let pa = Arc::clone(&payload_a);
            let pb = Arc::clone(&payload_b);
            thread::spawn(move || {
                barrier.arrive_and_wait_blocking();
                for i in 0..80 {
                    let data = if i % 2 == 1 { &pa[..] } else { &pb[..] };
                    write_file_atomic(&target, data, 0o600).expect("writer_b atomic write");
                }
            })
        };

        let reader = {
            let barrier = start_barrier.clone();
            let stop = Arc::clone(&stop);
            let target = Arc::clone(&target);
            let pa = Arc::clone(&payload_a);
            let pb = Arc::clone(&payload_b);
            thread::spawn(move || {
                barrier.arrive_and_wait_blocking();
                let mut reads = 0usize;
                while !stop.load(Ordering::Acquire) || reads < 32 {
                    let got = read_regular_file_bounded(&target, 256, SymlinkPolicy::NoFollow)
                        .expect("atomic reader");
                    assert!(
                        got == *pa || got == *pb,
                        "observed torn atomic payload ({} bytes): {:?}",
                        got.len(),
                        String::from_utf8_lossy(&got)
                    );
                    reads += 1;
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                }
            })
        };

        start_barrier.release();
        writer_a.join().expect("writer_a join");
        writer_b.join().expect("writer_b join");
        stop.store(true, Ordering::Release);
        reader.join().expect("reader join");

        assert!(!has_atomic_staging_leftovers(tmp.path()));
    });
}

#[cfg(unix)]
#[test]
fn concurrent_symlink_swap_under_confined_dir_never_escapes_root() {
    use std::os::unix::fs::symlink;

    run_guarded("safe_fs_concurrent_symlink_swap", || {
        let sandbox = tempfile::tempdir().expect("tempdir");
        let root = sandbox.path().join("pkg_root");
        let outside = sandbox.path().join("outside");
        fs::create_dir_all(root.join("slot")).expect("create slot");
        fs::create_dir_all(&outside).expect("create outside");

        let outside_secret = outside.join("data.txt");
        fs::write(&outside_secret, b"OUTSIDE_SECRET_SENTINEL").expect("write outside");
        fs::write(root.join("slot/data.txt"), b"INSIDE_SAFE_PAYLOAD").expect("write inside");

        let confined = Arc::new(ConfinedDir::open_root(&root).expect("open_root"));
        let start_barrier = RaceBarrier::new("symlink_swap_start");
        let stop = Arc::new(AtomicBool::new(false));

        let swapper = {
            let barrier = start_barrier.clone();
            let stop = Arc::clone(&stop);
            let root_clone = root.clone();
            let outside_clone = outside.clone();
            thread::spawn(move || {
                let mut rng = SplitMix64::new(0xC02D_1505_5AFE_F501);
                barrier.arrive_and_wait_blocking();
                while !stop.load(Ordering::Relaxed) {
                    let slot = root_clone.join("slot");
                    let _ = fs::remove_dir_all(&slot);
                    let _ = fs::remove_file(&slot);
                    if (rng.next_u64() & 1) == 0 {
                        let _ = symlink(&outside_clone, &slot);
                    } else if fs::create_dir_all(&slot).is_ok() {
                        let _ = fs::write(slot.join("data.txt"), b"INSIDE_SAFE_PAYLOAD");
                    }
                }
            })
        };

        let prober = {
            let barrier = start_barrier.clone();
            let confined = Arc::clone(&confined);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let rel = SafeRelPath::parse("slot/data.txt").unwrap();
                barrier.arrive_and_wait_blocking();
                for step in 0..250 {
                    if let Ok(bytes) = confined.read_file_bounded(&rel, 128) {
                        assert_ne!(
                            bytes, b"OUTSIDE_SECRET_SENTINEL",
                            "ConfinedDir read leaked outside secret on step {step}"
                        );
                    }
                    let _ = confined.write_file(&rel, b"INSIDE_SAFE_PAYLOAD", 0o600);
                }
                stop.store(true, Ordering::Relaxed);
            })
        };

        start_barrier.release();
        prober.join().expect("prober join");
        swapper.join().expect("swapper join");

        assert_eq!(
            fs::read(&outside_secret).expect("outside intact"),
            b"OUTSIDE_SECRET_SENTINEL"
        );
        drop(confined);
    });
}
