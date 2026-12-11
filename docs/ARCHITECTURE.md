# Kairo architecture

Kairo runs as a standalone libadwaita application. Its nested Cargo workspace has its own dependency resolution and lockfile. The upstream checkout remains available as a pinned engineering reference described in [the Yazi audit](YAZI_AUDIT.md).

| Boundary | Responsibility |
| --- | --- |
| `kairo` | Application activation, window, shared selection, history, reusable row factories, desktop actions and user-visible errors. |
| `kairo-fs` | GIO filesystem boundary, directory metadata, and Linux operation primitives. Depends on GIO and GLib without linking GTK. |
| Desktop service modules, as needed | Devices through GIO volume monitoring, file associations through GIO, and periodic cleanup as a separate user service. |
| Independent workers, as needed | Index, thumbnails, archive, duplicates and storage scans. Split further when a module has a distinct dependency or test boundary. |

## Browsing and state

Carry GIO file identity and native names through the filesystem boundary. Display names are for presentation and may be lossy. Enumerate in bounded asynchronous batches. The window owns the current load and aborts it when superseded. The back and forward cursor advances only when the target loads successfully. Activate file types through the desktop association service and explicitly resolve symlinks on activation.

Expose one filter and sort model to the virtualized grid and detail view. Keep one shared multi-selection and instantiate widgets only for realized rows. Keep thumbnail and large-directory tuning behind measured performance goals. Initially, the search field filters the displayed folder. Recursive and indexed search have separate lifecycles.

## Mutations

Capture the operation's operands at submission and serialize jobs. Use an exclusive Linux rename for same-filesystem moves, renames, and copy publication. Stage copies in the destination filesystem under a private directory and check cancellation before commit. Surface existing-name errors directly. Phase 1 supports copying files and symlinks, local same-filesystem moves, and GIO trash. Directory transfers across filesystems and policy choices for conflicts require the later operation manager. Cancellation stops future work and preserves completed changes. Cross-device moves will commit verified copies before removing the source and must report any partial outcome. The window records completed local operations for in-session undo. Undo checks the item before acting and preserves existing restore targets.

Use GIO's trash implementation for interactive moves. Cleanup should use only verified per-user trash roots and payload basenames, never the original path as a deletion target. Require a valid recorded deletion date, skip ambiguous entries, use descriptor-relative no-follow filesystem operations and protect against overlapping executions. See [the FreeDesktop Trash specification](https://specifications.freedesktop.org/trash/1.0/).

## Persistence and extensions

Keep bookmarks in XDG configuration, initially as an atomically replaced URI list. Add GSettings for preferences and geometry with the installable schema. Put rebuildable thumbnails in the XDG cache directory and the persistent search index under XDG data. Begin with no default indexed roots. LocalSearch integration must respect the roots a Kairo user has explicitly enabled before showing results.

Desktop widgets share actions between menus, accelerators and the eventual command palette. Use system icons and libadwaita's light and dark styling. The optional terminal will have an independent VTE module. Folder locking and encryption are outside scope.
