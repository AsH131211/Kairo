# Kairo

A fast, native Linux file manager built in Rust with **GTK4** and **libadwaita**. Designed around [Yazi](https://github.com/sxyazi/yazi)'s architectural principles with a modular GLib/GIO filesystem core and optional [HatchZip](https://github.com/xevrion/hatchzip)-powered large-archive extraction.

## Features

- **Native GTK4 & libadwaita Interface**: Virtualized **Grid** and **Details** (`ColumnView`) views sharing a unified sort, filter, and multi-selection model, responsive sidebar (`adw::NavigationSplitView`), XDG-persisted bookmarks, and forward/back navigation history.
- **Desktop Workflow & Context Actions**: Context menus for files, folders, and directory backgrounds with Open / Open in New Window, **Open With…** application chooser, Cut / Copy / Paste / Paste Into / Duplicate / Copy Path, Rename, Trash / Permanent Delete, **Open Terminal Here**, **Share**, and **Properties** with recursive folder statistics and Unix permissions.
- **Modular GIO Filesystem Core**: Asynchronous, cancellable copy, move, duplicate, create, rename, archive, and trash operations with symlink-traversal safeguards and staged writes in a UI-free crate (`kairo-fs`).
- **Administrator Elevation**: Interactive sudo password prompt (`PasswordEntry`) paired with an isolated elevated `kairo --kairo-fs-helper` IPC worker for protected directories, file inspection/editing, and privileged operations.
- **Large-Archive Extraction (`hatchzip` feature)**: Integrates upstream [`hatchzip-core`](crates/hatchzip-core/Cargo.toml) (`v0.1.14`) to offer **Extract with HatchZip (Large Files)…**, a live **Disk Space Plan**, optional password unlock, **In-Place** archive space reclamation, pause/resume journaling, **Restore Archive**, and a toggle to route large archives (`Use HatchZip for Large Archives`) to HatchZip.

## Architecture

Kairo separates presentation from filesystem primitives across its workspace crates:

| Crate | Path | Responsibility |
| --- | --- | --- |
| **`kairo`** | [`crates/kairo-app`](crates/kairo-app/Cargo.toml) | GTK4 / libadwaita window, views, selection, history, context menus, dialogs, and desktop actions (`io.github.kairo.FileManager`). |
| **`kairo-fs`** | [`crates/kairo-fs`](crates/kairo-fs/Cargo.toml) | GLib/GIO filesystem boundary without GTK linkage: enumeration, staged operations, archives, folder stats, privileged helper IPC, and HatchZip integration. |
| **`hatchzip-core`** | [`crates/hatchzip-core`](crates/hatchzip-core/Cargo.toml) | Vendored HatchZip extraction core, enabled behind the default `hatchzip` Cargo feature. |

Design notes, Yazi provenance, dependency policy, and roadmap:

- [Architecture overview](docs/ARCHITECTURE.md)
- [Yazi engineering audit](docs/YAZI_AUDIT.md)
- [Dependencies and build guide](docs/DEPENDENCIES.md)
- [Implementation plan](docs/IMPLEMENTATION_PLAN.md)

## Requirements

- **Rust toolchain**: Rust `1.93+` with the default `hatchzip` feature enabled (or `1.85+` when building with `--no-default-features`).
- **System libraries**: C toolchain, `pkg-config`, GTK4, libadwaita (`>= 1.5`), and GLib/GIO (`>= 2.62`).
- **Runtime / test extras**: Desktop icon themes and default-application associations (`GVfs` for special URIs such as `trash:///`); `weston` and `dbus-run-session` for running the headless Wayland UI integration test.

## Building & Running

Run Cargo commands from the repository root:

```sh
# Fetch locked dependencies
cargo fetch --locked

# Build workspace (with HatchZip enabled by default)
cargo build --workspace --locked

# Launch Kairo
cargo run --locked
```

### Optional `hatchzip` Feature

To build or test without vendored HatchZip support:

```sh
cargo build --workspace --no-default-features --locked
```

## Verification & Testing

```sh
# Format and lint
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --no-default-features --locked -- -D warnings

# Unit and filesystem integration tests
cargo test --workspace --locked
cargo test -p kairo-fs --no-default-features --locked

# Headless Wayland + D-Bus UI integration suite
bash tests/wayland.sh
```

## Attribution & Licenses

- **Kairo** is licensed under the [MIT License](LICENSE).
- **Yazi reference**: Architectural decisions and patterns reference [sxyazi/yazi](https://github.com/sxyazi/yazi) at commit `67ab249341d511583c8eab8727825f3fb6688c1b` ([docs/YAZI_AUDIT.md](docs/YAZI_AUDIT.md)); no Yazi source code or crates are linked into Kairo.
- **HatchZip core**: [`crates/hatchzip-core`](crates/hatchzip-core/Cargo.toml) is vendored from [xevrion/hatchzip](https://github.com/xevrion/hatchzip) (`v0.1.14`, commit `3bddb7ff6d4603ebffcfd737047b10c991c7f767`) under `MIT OR Apache-2.0` ([LICENSE-MIT](crates/hatchzip-core/LICENSE-MIT), [LICENSE-APACHE](crates/hatchzip-core/LICENSE-APACHE)).
