# Changelog

## [Unreleased]

### Added

- Read and normalize existing JavaScript package metadata without requiring a
  Cordis-specific manifest or source transformation.
- Prepare a deterministic, source-preserving ESM module graph with exact source
  identities, cycle reuse, static/dynamic edges and fail-closed containment.
- Publish exact prepared targets through one immutable, fingerprinted catalog
  implementing Loader's existing synchronous resolver and outcome line.
