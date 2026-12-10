# Kairo implementation plan

| Phase | Work | Exit checks |
| --- | --- | --- |
| 0 · Audit and foundation | Map Yazi manifests and implementation paths, record provenance, select system and Rust dependencies, establish the independent workspace and launch an Adwaita window. | Locked build, isolated Wayland startup and a dependency tree free of Yazi, Ratatui and Lua. |
| 1 · Desktop browsing | Local directory navigation and history, breadcrumbs, Places and persistent bookmarks, virtualized grid and details, sorting, selection and a live folder filter. Add file opening, folder creation, rename, basic local transfer and trash. | Exercise navigation failures, grid/list selection, broken links, non-UTF-8 filenames, conflicts, cancellation and bookmark reload using temporary fixtures. |
| 2 · Linux services | GIO volume lifecycle, user-initiated mount/unmount/eject, directory monitors, trash browser/restore, preferences, optional systemd user cleanup unit with a visible 30-day default. | Verify disconnection, malformed and missing metadata, age boundaries, overlap prevention and dry-run parity. Prove restore never overwrites. |
| 3 · Performance and search | Visible-row thumbnail scheduling and cache, recursive incremental search and filters. Benchmark candidate global lookup methods before selecting one. Add opt-in roots, exclusions, persistent index and watcher reconciliation. | Compare short, prefix, substring and typo queries and track ingestion, watcher catch-up, disk use and latency. Verify cancellation and stale-results suppression. |
| 4 · File tools | Durable operation queue, partial outcome reporting, conflict choices, safe cross-device moves and supported undo. Add archive backend, secure extraction and duplicate finder. | Test interruptions before and after commit. Archive fixtures cover paths, links, limits and conflicting destinations. Verify duplicate groups and manual trash selection. |
| 5 · Productivity | VTE panel, storage analyzer, searchable action registry, shortcuts and session restoration. | Verify shell selection, terminal resizing and focus, logical versus allocated sizes and hard-link accounting. |
| 6 · Hardening | Accessibility, profiling, integration coverage, desktop packaging, documentation and security review. | Verify keyboard-only operation, screen reader labels, packaging and upgrade paths. Publish reproducible measurements and known limits. |

## Measurement plan

Create deterministic temporary fixtures with 1,000, 10,000 and 100,000 entries. Report filesystem, storage medium, OS, CPU, build profile, sample count, median and tail latency. For startup, measure process launch to first rendered frame and to initial listing completion separately. Use an isolated compositor with identical settings for repeated runs. Distinguish a naturally cold filesystem cache from a warm repeat and record the cache conditions.

Measure first result and completed listing or query, peak and idle RSS, a large-file transfer and a many-small-files transfer. For thumbnail generation, measure miss and hit latency, peak memory and concurrent decoder count. Keep setup outside timed excerpts. Capture test and benchmark invocations and regenerate fixtures for destructive measurements. This plan establishes what to measure. Performance figures will follow executed benchmarks.

## Search evaluation

Compare SQLite normalized filename prefix indexes, full scans for short substring needles and FTS5 trigram queries for longer substrings. Benchmark candidate retrieval followed by a separate fuzzy ranking stage. Compare installed desktop LocalSearch for opt-in roots where available and record service cost and scope differences. Run all comparable queries over the same generated filenames, including Unicode, duplicate stems and nested paths. Include incremental updates, recovery after lost events and inaccessible roots. [SQLite FTS5](https://www.sqlite.org/fts5.html) and [LocalSearch](https://gnome.pages.gitlab.gnome.org/localsearch/overview.html) describe the respective indexing models.

## Phase 1 baseline

Run the directory enumeration probe from `kairo/` with:

```sh
cargo test --locked -p kairo-fs measure_directory_listing -- --ignored --nocapture
```

One run used the debug profile, AMD Ryzen 7 7435HS and a tmpfs fixture. Each size used five repeated scans after file generation, with no cache eviction. These timings include GIO file metadata enumeration and exclude GTK sorting, painting and startup.

| Entries | Median | Max |
| ---: | ---: | ---: |
| 1,000 | 7.3 ms | 9.6 ms |
| 10,000 | 73.8 ms | 80.2 ms |
| 100,000 | 699.7 ms | 791.4 ms |

The current browsing snapshot loads before replacing the previous directory. Measure time to first interactive result and peak memory on persistent storage in Phase 3 before choosing a different publication strategy.
