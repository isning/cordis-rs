//! Synchronous Node metadata on Unix, using the same checked path and native
//! metadata operation as Deno RealFs.

use std::{borrow::Cow, os::unix::fs::MetadataExt, path::Path, time::UNIX_EPOCH};

use deno_core::{OpState, op2};
use deno_fs::{FsOpsError, FsOpsErrorKind};
use deno_permissions::{OpenAccessKind, PermissionsContainer};
use serde::Serialize;

#[derive(Serialize)]
pub(crate) struct NodeStat {
    // serde_v8 preserves integers outside the safe Number range as BigInt.
    fields: [u64; 10],
    times: [(i64, i64); 4],
}

#[op2(stack_trace)]
#[serde]
pub(crate) fn op_cordis_node_stat_sync(
    state: &mut OpState,
    #[string] path: &str,
) -> Result<NodeStat, FsOpsError> {
    let path = state
        .borrow::<PermissionsContainer>()
        .check_open(
            Cow::Borrowed(Path::new(path)),
            OpenAccessKind::Read,
            Some("Deno.statSync()"),
        )
        .map_err(|error| FsOpsError(Box::new(FsOpsErrorKind::Permission(error))))?;
    let metadata = std::fs::metadata(&*path)
        .map_err(|error| FsOpsError(Box::new(FsOpsErrorKind::Io(error))))?;
    let birth = metadata.created().map_or(0, |time| {
        time.duration_since(UNIX_EPOCH).map_or_else(
            |error| -(error.duration().as_nanos() as i128),
            |d| d.as_nanos() as i128,
        )
    });
    let fields = [
        metadata.dev(),
        u64::from(metadata.mode()),
        metadata.nlink(),
        u64::from(metadata.uid()),
        u64::from(metadata.gid()),
        metadata.rdev(),
        metadata.blksize(),
        metadata.ino(),
        metadata.size(),
        metadata.blocks(),
    ];
    Ok(NodeStat {
        fields,
        times: [
            (metadata.atime(), metadata.atime_nsec()),
            (metadata.mtime(), metadata.mtime_nsec()),
            (metadata.ctime(), metadata.ctime_nsec()),
            (
                birth.div_euclid(1_000_000_000) as i64,
                birth.rem_euclid(1_000_000_000) as i64,
            ),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(miri))]
    use crate::test_harness as harness;
    use deno_core::ModuleSpecifier;
    use std::{fs::FileTimes, time::Duration};

    crate::test_harness::cordis_local_v8_test! {
        async fn node_stat_sync_preserves_precision_and_path_semantics() {
            let (mut worker, _) = crate::compatibility_node_worker(Default::default()).unwrap();
            let runtime = &mut worker.js_runtime;
            crate::install_node_environment(runtime).await.unwrap();
            let root = std::env::temp_dir().join(format!(
                "cordis-node-stat-{:016x}",
                getrandom::u64().unwrap()
            ));
            std::fs::create_dir(&root).unwrap();
            let path = root.join("file");
            std::fs::write(&path, "sample").unwrap();
            std::fs::File::open(&path)
                .unwrap()
                .set_times(
                    FileTimes::new()
                        .set_modified(UNIX_EPOCH + Duration::new(1_234_567_890, 250_125_000)),
                )
                .unwrap();
            let source = r#"
                import assert from 'node:assert/strict'
                import fs, { statSync } from 'node:fs'
                import { createRequire } from 'node:module'
                import { pathToFileURL } from 'node:url'

                assert.equal(statSync, fs.statSync)
                assert.equal(statSync, createRequire(import.meta.url)('fs').statSync)
                const root = ROOT
                try {
                  const path = root + '/file'
                  const link = root + '/link'
                  const missing = root + '/missing'
                  Deno.symlinkSync(path, link)
                  const exact = statSync(path, { bigint: true })
                  const numeric = statSync(link)
                  assert.equal(exact.mtimeNs, 1234567890250125000n)
                  assert.equal(numeric.mtimeMs, 1234567890250.125)
                  assert.equal(numeric.ctimeMs,
                    Number(exact.ctimeNs / 1000000000n) * 1000 +
                    Number(exact.ctimeNs % 1000000000n) / 1000000)
                  assert.equal(numeric.size, 6)
                  assert(numeric.isFile())
                  assert(!numeric.isSymbolicLink())
                  assert.equal(statSync(pathToFileURL(path)).ino, numeric.ino)
                  assert.equal(statSync(Buffer.from(path)).ino, numeric.ino)
                  assert.throws(() => statSync(missing, null), TypeError)
                  assert.equal(statSync(missing, { throwIfNoEntry: false }), undefined)
                  assert.throws(() => statSync(missing), { code: 'ENOENT', syscall: 'stat', path: missing })
                  Deno.removeSync(path)
                  assert.equal(statSync(link, { throwIfNoEntry: false }), undefined)
                } finally {
                  Deno.removeSync(root, { recursive: true })
                }
            "#
            .replace("ROOT", &serde_json::to_string(&root).unwrap());
            let specifier = ModuleSpecifier::parse("file:///cordis-node-stat-test.mjs").unwrap();
            let module = runtime
                .load_side_es_module_from_code(&specifier, source)
                .await
                .unwrap();
            let evaluated = runtime.mod_evaluate(module);
            runtime.run_event_loop(Default::default()).await.unwrap();
            evaluated.await.unwrap();
        }
    }
}
