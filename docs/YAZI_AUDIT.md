# Yazi repository audit

The project root is the existing [Yazi checkout](https://github.com/sxyazi/yazi/tree/67ab249341d511583c8eab8727825f3fb6688c1b), audited at commit `67ab249341d511583c8eab8727825f3fb6688c1b` on `main`. All 32 `yazi-*` manifests belong to the resolver-3 workspace. Default members are `yazi-fm` and `yazi-cli`. Kairo records this commit as its source reference and uses a separate Cargo workspace under `kairo/`. The checkout itself supplies the source and original notices without a second vendor copy.

## Workspace inventory

Classes are **1** directly reusable, **2** reusable with adaptation, **3** too tightly coupled to the TUI, and **4** unnecessary for Kairo. The internal dependency column includes target-specific and build dependencies. `yazi-prebuilt` is a registry crate rather than a member.

| Crate | Internal dependencies (omit the `yazi-` prefix) | Class | Reason |
| --- | --- | --- | --- |
| [yazi-actor](../yazi-actor/Cargo.toml) | binding, boot, config, core, dds, emulator, fs, macro, parser, plugin, proxy, runner, scheduler, shared, shim, term, tty, tui, vfs, watcher, widgets | 3 | Command dispatch, navigation actions and Lua-facing manager state |
| [yazi-adapter](../yazi-adapter/Cargo.toml) | config, emulator, ffi, fs, macro, shared, shim, tty, widgets | 3 | Terminal image display and preview geometry |
| [yazi-binding](../yazi-binding/Cargo.toml) | codegen, ffi, macro, shared, shim | 4 | Lua value and widget bindings |
| [yazi-boot](../yazi-boot/Cargo.toml) | fs, macro, shared, shim | 4 | Yazi arguments and boot paths |
| [yazi-build](../yazi-build/Cargo.toml) | macro, tty | 4 | Upstream development tooling |
| [yazi-cli](../yazi-cli/Cargo.toml) | adapter, boot, config, dds, emulator, fs, headless, macro, shared, shim, term, tty, version | 4 | The ya command and Yazi IPC |
| [yazi-codegen](../yazi-codegen/Cargo.toml) | — | 4 | Upstream proc macros |
| [yazi-config](../yazi-config/Cargo.toml) | binding, codegen, fs, macro, shared, shim, term, tty, widgets | 3 | Keymaps, opener rules, plugin dispatch, themes and terminal widgets |
| [yazi-core](../yazi-core/Cargo.toml) | adapter, binding, config, dds, fs, macro, prebuilt, runner, scheduler, shared, shim, term, tty, tui, watcher, widgets | 3 | Manager, tab, folder, selection, reconciler and preview state |
| [yazi-dds](../yazi-dds/Cargo.toml) | boot, fs, macro, shared, shim, version | 4 | Yazi pub/sub and cross-instance protocol |
| [yazi-emulator](../yazi-emulator/Cargo.toml) | macro, shared, shim, term, tty | 3 | Terminal capability probing and modes |
| [yazi-ffi](../yazi-ffi/Cargo.toml) | macro, shim | 4 | Upstream platform integration adapters |
| [yazi-fm](../yazi-fm/Cargo.toml) | actor, adapter, binding, boot, config, core, dds, emulator, ffi, fs, headless, macro, plugin, proxy, scheduler, shared, shim, term, tty, tui, version, vfs, watcher, widgets | 3 | Yazi executable, terminal lifecycle, input and rendering |
| [yazi-fs](../yazi-fs/Cargo.toml) | binding, codegen, ffi, macro, shared, shim | 2 | Local filesystem, metadata, Linux copy primitives, mount parsing, scanning and trash |
| [yazi-headless](../yazi-headless/Cargo.toml) | boot, config, dds, fs, macro, plugin, runner, shared, shim, vfs | 3 | Headless bootstrap still initializes the shared event bus, runner, config and plugin stack |
| [yazi-macro](../yazi-macro/Cargo.toml) | — | 4 | Upstream internal idioms with no dependency benefit for Kairo |
| [yazi-packing](../yazi-packing/Cargo.toml) | — | 4 | Yazi packaging metadata |
| [yazi-parser](../yazi-parser/Cargo.toml) | binding, boot, config, core, dds, fs, macro, scheduler, shared, shim, term, vfs, widgets | 3 | Yazi command and option grammar |
| [yazi-plugin](../yazi-plugin/Cargo.toml) | adapter, binding, boot, codegen, config, core, dds, emulator, fs, macro, proxy, runner, scheduler, shared, shim, term, tty, vfs, widgets | 3 | Lua UI, preview rendering and plugin runtime |
| [yazi-proxy](../yazi-proxy/Cargo.toml) | config, core, dds, macro, scheduler, shared, shim, widgets | 3 | Yazi command-event forwarding |
| [yazi-runner](../yazi-runner/Cargo.toml) | binding, config, fs, macro, shared, shim, version | 3 | Lua runtime and plugin jobs tied to Yazi configuration |
| [yazi-scheduler](../yazi-scheduler/Cargo.toml) | binding, config, dds, fs, macro, runner, shared, shim, term, vfs | 2 | Traversal, bounded work and progress ideas. The crate includes Yazi runtime and terminal process hooks |
| [yazi-sftp](../yazi-sftp/Cargo.toml) | — | 4 | Standalone SSH protocol implementation. Remote SFTP support lies outside the local milestone |
| [yazi-shared](../yazi-shared/Cargo.toml) | codegen, macro, shim, term | 2 | Path and URL semantics and utility algorithms. The manifest links terminal and shim crates |
| [yazi-shim](../yazi-shim/Cargo.toml) | codegen, macro | 2 | Selected platform primitives are candidates. The crate includes Ratatui and Lua adapters |
| [yazi-term](../yazi-term/Cargo.toml) | macro, shim, tty | 3 | Terminal input/parser, session state and event source |
| [yazi-tty](../yazi-tty/Cargo.toml) | ffi, macro, shim | 3 | Terminal I/O, escape sequences and mode management |
| [yazi-tui](../yazi-tui/Cargo.toml) | config, emulator, macro, shared, shim, term, tty | 3 | Ratatui frontend |
| [yazi-version](../yazi-version/Cargo.toml) | — | 4 | Upstream build and version metadata |
| [yazi-vfs](../yazi-vfs/Cargo.toml) | binding, codegen, config, fs, macro, runner, sftp, shared, shim, widgets | 2 | Directory enumeration and transfer orchestration. Dispatch includes Local, SFTP and Lua engines |
| [yazi-watcher](../yazi-watcher/Cargo.toml) | binding, dds, fs, macro, shared, shim, vfs | 2 | notify plus polling and debounced patches. The output uses Yazi file and event types |
| [yazi-widgets](../yazi-widgets/Cargo.toml) | binding, macro, shared, shim, term, tty | 3 | Terminal layout, style and widget types |

## Backend paths and reuse decisions

| Surface | Verified implementation | Kairo decision |
| --- | --- | --- |
| Filesystem and directory loading | [Engine trait](../yazi-fs/src/engine/traits.rs), [local provider](../yazi-fs/src/engine/local/local.rs) and [VFS entries](../yazi-vfs/src/entries.rs). Streaming uses an unbounded Tokio channel that stops when the receiver closes. Bulk reads enumerate then perform three concurrent metadata passes. Both paths can end enumeration on an iterator error and substitute dummy metadata after a stat failure. | Use bounded asynchronous GIO enumeration with explicit directory errors. Keep the file's native name separate from its display name. |
| File metadata and identity | [Stat](../yazi-fs/src/stat/stat.rs), [File](../yazi-fs/src/file/file.rs), [identity](../yazi-fs/src/identity/unix.rs), [sorter](../yazi-fs/src/sorter.rs). File entries distinguish target metadata and link metadata. | Use GIO metadata and explicit link policy. Revisit isolated identity and sort algorithms only if Kairo's tests or profiles warrant them. |
| Scheduler | [Scheduler](../yazi-scheduler/src/scheduler.rs) and [workers](../yazi-scheduler/src/worker.rs) coordinate prioritized task families, progress and cleanup, with routing through YAZI config, DDS, VFS, and runner. [Process tasks](../yazi-scheduler/src/process/process.rs) include terminal-blocking execution. | Adopt bounded work and typed progress in Kairo's operation layer. The current dependency closure pulls in terminal and Lua facilities. |
| Mutations | [Scheduler file operations](../yazi-scheduler/src/file/file.rs) coordinate [traversal](../yazi-scheduler/src/file/traverse.rs), [VFS copy](../yazi-vfs/src/engine/copier/copier.rs), [Linux copy](../yazi-fs/src/copier/linux.rs), [move](../yazi-fs/src/mover/mover.rs) and [removal](../yazi-fs/src/remover/unix.rs). Linux copy uses kernel-assisted paths and fallbacks. | Use one bounded worker, private copy staging and atomic no-replace commit for the initial local scope. Profile before extracting a copy primitive. |
| Trash | [Linux trash](../yazi-fs/src/trash/freedesktop/trash.rs) and [metadata](../yazi-fs/src/trash/freedesktop/trash_info.rs) cover home and mount locations and read original path and date. | GIO owns the initial trash action. Treat the metadata implementation as reference material for a separately tested cleanup tool. |
| Watcher | [Local watcher](../yazi-watcher/src/local/local.rs) uses notify with a polling fallback, coalesces batches, checks filename case and emits patches. [Refresher](../yazi-watcher/src/refresher.rs) and [reporter](../yazi-watcher/src/reporter.rs) speak Yazi file and event types. | Start with GIO directory monitors and add a coalesced reconciliation path in Phase 2. Consider notify for recursive indexing where measured. |
| Navigation and state | [Tab](../yazi-core/src/tab/tab.rs), [backstack](../yazi-core/src/tab/backstack.rs), [folder](../yazi-core/src/tab/folder.rs) and [cd actor](../yazi-actor/src/mgr/cd.rs) tie navigation to preview, tabs, watched paths, selection and Yazi command events. | Build a GUI-specific history that commits after a successful load. Borrow the backstack invariant of dropping forward history after a new visit. |
| Previews and thumbnails | [Image plugin](../yazi-plugin/preset/plugins/image.lua) uses image info, a precache hook and terminal display. [Video](../yazi-plugin/preset/plugins/video.lua) uses FFmpeg and ffprobe. [PDF](../yazi-plugin/preset/plugins/pdf.lua) and [SVG](../yazi-plugin/preset/plugins/svg.lua) rasterize via external tools. [Adapter](../yazi-adapter/src) draws into terminal coordinates. | Reuse the idea of lazy, size-limited raster caches. Use GTK images and desktop MIME icons in place of terminal preview jobs. |
| Archives | [Archive plugin](../yazi-plugin/preset/plugins/archive.lua) streams 7-Zip listings and [extract plugin](../yazi-plugin/preset/plugins/extract.lua) handles temporary output, password prompting and subprocess extraction. | Build a separate archive backend that validates entries, bounds output and publishes without overwriting. The existing plugin requires Lua, Yazi jobs and external 7-Zip. |
| Config and terminal | [GUI-independent bootstrap name](../yazi-headless/src/headless.rs) still initializes global services. [Yazi main](../yazi-fm/src/main.rs) adds TTY/emulator initialization, term setup, Lua plugins and the actor-based app. [Root manifest](../Cargo.toml) pins a terminal-buffer Ratatui fork by branch, with the resolved revision in the root lockfile. | Keep Kairo outside the root dependency graph and use GActions, GTK models and desktop defaults. |

There are no class-1 workspace dependencies that earn their place in the initial local Linux scope. The history and operation designs use the upstream source as an engineering reference. No Yazi source, assets, or crates are linked or copied into Kairo.

## Provenance and licensing

Yazi's root [MIT license](../LICENSE) requires the copyright and permission notices in copies or substantial portions. The [icon license](../LICENSE-ICONS), [terminal license](../yazi-term/LICENSE) and [SFTP license](../yazi-sftp/LICENSE) also remain in the checkout. If an upstream implementation is adapted later, record its exact path and commit in the adapted module, retain applicable notices and check third-party terms before distribution. The Kairo graph is locked separately and uses system theme icons.
