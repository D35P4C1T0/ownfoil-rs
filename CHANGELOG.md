# Changelog

## Unreleased

- Port Ownfoil 2.5.1 library availability tracking, watcher recovery, replacement detection and case-only organizer fixes. Changing templates or Windows filename compatibility schedules existing files for reorganization when enabled.
- Preserve local login destinations, keep navigation visible while scrolling, and support `OWNFOIL_PORT` for native and host-network deployments.
- Use borntohonk's compressed regional TitleDB files for direct downloads and cache only JPEG artwork.
- Limit 32-bit ARM container builds to releases.

## v0.4.2 - 2026-12-26

- Major runtime CPU and latency optimization pass across GraphQL, SQLite, TitleDB, media ingestion, shop payload caching, and idle task polling (GraphQL title search ~850x faster, GraphQL apps page ~220-380x faster, full-server CPU 15.2x lower).
- Eliminate `sync_provider` thrashing by splitting base TitleDB generation from override mutations, persisting provider fingerprints, and pruning unused SQL CTE joins/subqueries.
- Add zero-clone borrowed GraphQL field resolution, look-ahead hydration, side-table ownership/media lookups, and a contiguous lowercased title buffer swept via SIMD `memchr::memmem`.
- Keep a persistent SQLite connection with statement caching, single-hop direct SQL stats aggregation, generation-scoped TitleDB caches, and a read-only idle worker pre-check.
- Cache pre-serialized JSON and Zstd payloads for `/api/titles` and `/api/shop/sections`, lower Tinfoil Zstd level to 3 with a cached RSA key, and switch artwork renditions to progressive Triangle downscaling with JPEG passthrough.
- Trim 45 dependency crates (`zstd-sys`, `tower_governor`/`tonic`, `graphiql`/`handlebars`, unused `axum`/`axum-test`/`nx-archive` features), tune Cargo dev/release profiles, and add BuildKit and `Swatinem/rust-cache` caching in Docker and CI.
- Validate 178 automated tests (170 unit/integration + 8 compat route tests; 4 optional tests ignored). Strict CI Clippy, formatting, and multi-arch container builds pass.

## v0.4.1 - 2026-12-01

- Add firmware 23.0.0 keygen support and Sphaira 1.1.1+ DLC `appVersion` parity.
- Address reliability, security, data-loss, access-control, and scaling audit findings across outbound URL validation, organizer recovery, task completion retries, and lightweight GraphQL admin/stats queries.
- Align UI layouts and dropdown controls.
- Automatically refresh enabled legacy TitleDB caches that contain only names
  and artwork, so game descriptions and other full metadata are backfilled.
- Scope direct GraphQL title details to the selected games and related content,
  avoiding full TitleDB projection and artwork lookups when opening a game.
- Extract localized name, publisher, icon, and display version from Control
  NCA/NACP metadata, including bounded compressed-member decoding. Persist
  extraction provenance and select the newest available owned source while
  retaining custom and TitleDB metadata precedence.
- Persist artwork slots and dimensions, preserve image formats, and add
  background artwork downloads, offline serving, usage reporting, and safe
  collection of unreferenced media.
- Add configurable preference for bundled download copies and execute native
  app catalog filters, grouping, sorting, and pagination in SQLite with scoped
  relationship hydration.
- Add responses captured from the pinned Ownfoil 2.5.0 schema and controlled
  benchmark tooling. New end-to-end Switch installation validation remains open.
- Start extraction after valid key upload and at startup. Fix IVFC layer counts,
  root RomFS metadata selection/padding, and newer NCA key generations found in
  real-library testing. All 98 files processed without failure, yielding 76
  extracted metadata records; Switch discovery, private login, and browsing
  confirmed. Installation and resume remain pending.
- Publish dated weekly pre-releases and stable container images via GitHub Actions.
- Validate 178 automated tests (170 unit/integration + 8 compat route tests; 4 optional tests ignored). Strict CI Clippy, formatting, and release-plan checks pass.

## v0.4.0 - 2026-10-09

### Sphaira support

- Add Sphaira 1.0.8 native Ownfoil API support: connection handshake, durable
  identity, configurable UDP LAN discovery, catalog and title queries, owned
  version selection, and token downloads across multiple libraries.
- Serve cached artwork with console-sized renditions and enable anonymous
  GraphQL shop browsing for public shops while preserving admin permissions.
- Read consolidated TitleDB metadata from upstream's Zstandard-compressed
  release assets, including regional titles absent from the US eShop catalog.
- Load app-list metadata through indexed title lookups instead of rebuilding
  the entire global TitleDB for each Sphaira shop page. On the tested library
  with 44 games and 63,323 metadata entries, the shop query dropped from about
  19.5 seconds to 0.10 seconds.
- Add native client contract tests, updated setup instructions, and a Linux
  Compose host-network override for discovery.

### Validation

- Verified LAN discovery, connection, names, icons, and shop browsing with
  Sphaira on a physical Switch. Console installation remains unverified.
- 138 automated tests pass, with three existing optional tests ignored; strict
  CI Clippy, formatting, and Compose discovery configuration checks pass.

## v0.3.0 - 2026-07-14

This integration-preview release ports the pinned Ownfoil feature set to Rust.

### Added

- Durable SQLite libraries, catalog state, users, roles, identification results,
  download accounting, and migration support.
- Ownfoil-compatible settings, TitleDB metadata, console-key content
  identification, completeness tracking, multi-library scanning, watching,
  scheduling, and safe organization workflows.
- Tinfoil encryption and host authorization, CyberFoil responses, Sphaira virtual
  directories, browser administration, uploads, and resumable downloads.
- Production Docker/Compose deployment, Helm chart, health checks, non-root
  runtime, graceful shutdown, and multi-architecture publication workflow.

### Fixed

- Store the container database under `/app/data` rather than `/app/config`.
- Preserve stable IDs and reconcile watcher/database state after file changes.
- Avoid full in-memory TitleDB ZIP downloads by reading remote ZIP members through
  HTTP ranges.
- Forward optional Compose bootstrap variables only when supplied, and support a
  configurable read-only or read-write games mount.

### Validation

See [VALIDATION.md](VALIDATION.md). Switch-client testing, the complete upstream
golden matrix, and a complete live TitleDB artifact refresh remain external
validation gates.
