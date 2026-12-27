# Changelog

## [Unreleased]

### Added

- Read and normalize existing JavaScript package metadata with bounded no-follow
  manifest reads (`MAX_PACKAGE_MANIFEST_BYTES = 1 MiB`) without requiring a
  Cordis-specific manifest or source transformation.
- Prepare a deterministic, source-preserving ESM module graph (`MAX_MODULE_SOURCE_BYTES = 16 MiB`)
  reusing a single Oxc `Allocator` with exact source identities, cycle reuse,
  static/dynamic edges, and fail-closed path/symlink containment.
- Define pure Level-0 prepared-target identity (`PreparedTargetSpec` /
  `PreparedTargetIdentity`), failure phase vocabulary, and collision-free
  `CatalogFingerprint` receipts consumed by `cordis-loader::package_catalog`.
