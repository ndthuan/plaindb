# Changelog

All notable changes to plaindb are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Changed

- `find`, `count`, `distinct`, `collection schema get` and `index list` load only the collection they name, so their time no longer grows with the rest of the store, and a broken file elsewhere in the store no longer fails them.
- The index cache is kept per collection under `.plaindb/index-cache/`. The first open after an upgrade reads every file again and removes the earlier cache files.
- A backlog of more than 200 commits is pushed in steps, each a fast-forward that stays on the remote when a later one fails. A step that takes too long is tried again smaller, and each step that lands ends the wait after earlier failures.
- A background push is no longer cut off after 10 seconds. A write with `push` set to `on-commit` still waits at most 10 seconds, sends one step of a backlog, and reports `deferred` while its own commit is not on the remote yet.

### Fixed

- A store whose waiting commits took longer to push than the time limit never caught up and fell further behind.
- A push that was cut off on this side but landed on the remote, or a missing or stale remote-tracking ref, corrects itself on the next push, so `unpushed` is right again.

## [0.1.0] - 2026-12-05

First release.

### Added

- A document store made of plain files: JSON, YAML and Markdown collections, one file per document, with system fields, versions that are git blob hashes, JSON Schema validation and import and export. A file, collection or database that cannot be read is listed as invalid while the rest of the store keeps answering.
- Attached files, such as images, PDFs or audio, stored as themselves beside their document, described in its `_files` field and written in the same transaction and git commit, through `plaindb file put`, `file get`, `file list` and `file rm`.
- Atomic multi-document transactions with `--if-version` conflict checks and transaction ids that make a retry safe, a write lock shared by several processes, and recovery of a transaction cut short by a crash or a power loss.
- Durability levels `full`, `normal` and `off`, with one full flush per write at `full` and a journal that is checkpointed in batches and at 32 MiB, checked by a power-loss test on LazyFS.
- Hand edits made outside plaindb are noticed, never overwritten, and kept when the store is reopened after a restart.
- Queries with filters (`$nin` and `$not` among the operators), sorting, paging, `find --all`, field selection, `distinct` and `count --group-by`; field indexes, unique indexes and a text index that can fold diacritics, every covering index used by a query; an index cache that makes a warm open fast, and a cold open that reads on several threads.
- `patch` with a JSON merge patch or a list of JSON Patch operations (RFC 6902).
- `plaindb collection rename` and `collection convert`, which move a collection to a new name or rewrite it in another format in one write and one git commit.
- Git history: one commit per transaction or one commit for many, time travel with `get --at`, `history` per document, and a warning when commits are made outside plaindb.
- Backup by push after each commit or in the background, without force and without failing a write, automatic housekeeping of the repository, and restore by cloning the remote.
- `plaindb status`, `plaindb doctor`, `plaindb validate` and the settings commands `config get` and `config set`.
- `plaindb mcp`, a Model Context Protocol server that keeps the store open, with annotated tools, structured results and read-only and drop switches.
- `plaindb-core`, the library behind the command line, with its API at the crate root.
- Release archives for macOS on Apple silicon and for Linux on x86_64 and aarch64, with a checksum file per archive and a `SHA256SUMS` file.
