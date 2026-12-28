# Kairo dependencies and build

Run from the Kairo workspace at `kairo/`. The root workspace builds Yazi and resolves a separate lockfile.

```sh
cargo fetch --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked
cargo test --workspace --locked
cargo build --workspace --locked
cargo run --locked
```

Rust 1.88 is the baseline for Kairo without HatchZip because it uses let chains. Default and workspace builds require Rust 1.93 or newer. Local validation uses Rust 1.98.1. Install a C toolchain, pkg-config, and the GTK4, libadwaita and GLib/GIO development packages for your distribution. A Wayland or X11 session is needed to open a window. Desktop icon themes and a working default-association service provide icons and launching. GVfs may be required by the desktop for browsing special locations such as `trash:///`.

| Dependency | Locked Rust binding | System library observed |
| --- | --- | --- |
| GTK4 | gtk4 0.10.3 | gtk4 4.24.2 |
| libadwaita | libadwaita 0.8.1 | libadwaita 1.10.0 |
| GIO and GLib | gio and glib 0.21.5 | gio-2.0 2.90.2 |

Cargo selects the GTK and libadwaita bindings from the same GTK Rust generation. Upgrade them together. Use `cargo tree --workspace --locked` to verify the dependency boundary. The upstream terminal application and its toolchain are outside these Kairo checks. [gtk-rs libadwaita guide](https://gtk-rs.org/gtk4-rs/stable/latest/book/libadwaita.html)

## Future dependencies

GIO volume monitoring is the first device integration candidate. Evaluate direct UDisks2 only for information or flows absent from GIO. A VTE GTK4 installation (observed `vte-2.91-gtk4` 0.84.2) lets an optional terminal module use desktop PTY and accessibility support. SQLite 3.54.1 and libarchive 3.8.11 were also discoverable via pkg-config. None of these optional libraries are required by the current build.

### HatchZip

The actual project is `xevrion/hatchzip`. It publishes a Rust `hatchzip-core` crate, a Cargo-installable `hatchzip` CLI and a separate desktop application. It reads ZIP, TAR and compressed TAR variants, 7z and split archives. Its optional RAR feature builds UnRAR with a C++ toolchain and carries separate license terms. The core is dual MIT/Apache-2.0. The release page listed v0.1.14 as the latest at audit time. This is an actively releasing, early-version project focused on extraction. Its distinctive in-place mode modifies the input archive and has journaling and format constraints. [Project and runtime requirements](https://github.com/xevrion/hatchzip) · [Releases](https://github.com/xevrion/hatchzip/releases)

Kairo's initial archive backend needs both writing and input-preserving extraction. Prototype a streaming libarchive provider and compare supported format, password, metadata, limit and cancellation behavior before committing to an API. HatchZip could only cover a subset and would add a second integration surface. No HatchZip API is called by Kairo. [libarchive](https://www.libarchive.org/)

## Validation on the development host

The Kairo workspace has its own stable-compatible formatter configuration. The application enables libadwaita 1.5 APIs and GIO 2.62 APIs. Install a libadwaita development package that meets that floor and use its pkg-config dependency on the matching GTK4 libraries. The root Yazi manifest declares Rust 1.100.1 and the local toolchain is 1.98.1. Kairo builds and tests independently with the locked dependency graph.

Run the Wayland integration test from the repository root with `bash kairo/tests/wayland.sh`. It requires Weston and D-Bus and creates runtime files, bookmarks, and Trash under disposable directories. Run the test from a checkout on the home filesystem so the local GIO backend can use the fixture Trash. The script requires the Cargo cache to be populated. Hardware devices, real desktop application associations, screen readers, and GVfs Trash browsing need separate integration coverage.
