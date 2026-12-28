<p align="center"><img src="packaging/linux/kairo-128.png" width="96" alt="Kairo"></p>

# Kairo

Kairo is a Linux file manager built with Rust, GTK4 and libadwaita. Browse two folders side by side, queue copies, and extract large archives even when space is tight.

## Download Kairo 0.1.0

Linux · x86-64

| System | Download |
| --- | --- |
| Arch Linux | [kairo-0.1.0-1-x86_64.pkg.tar.zst](https://raw.githubusercontent.com/AsH131211/Kairo/downloads/v0.1.0/kairo-0.1.0-1-x86_64.pkg.tar.zst) |
| Ubuntu 24.04+ / Debian 13+ | [Kairo_0.1.0_amd64.deb](https://raw.githubusercontent.com/AsH131211/Kairo/downloads/v0.1.0/Kairo_0.1.0_amd64.deb) |
| Fedora | [Kairo-0.1.0-1.x86_64.rpm](https://raw.githubusercontent.com/AsH131211/Kairo/downloads/v0.1.0/Kairo-0.1.0-1.x86_64.rpm) |
| Portable Linux | [Kairo_0.1.0_amd64.AppImage](https://raw.githubusercontent.com/AsH131211/Kairo/downloads/v0.1.0/Kairo_0.1.0_amd64.AppImage) |
| Source code | [Kairo-0.1.0-source.zip](https://raw.githubusercontent.com/AsH131211/Kairo/downloads/v0.1.0/Kairo-0.1.0-source.zip) |

[SHA-256 checksums](https://raw.githubusercontent.com/AsH131211/Kairo/downloads/v0.1.0/SHA256SUMS) · [Installation instructions](https://github.com/AsH131211/Kairo#installation)

## Working with files

- Open tabs in either pane, switch between grid and details views, and drag files between folders.
- Search across folders and mounted locations, bookmark frequent destinations, and restore items from Trash.
- Queue local copies in **File Operations**. After an unexpected exit, you can resume waiting copies. Kairo never automatically replays running jobs or deletions.
- Browse removable drives and Android storage through GVfs. Unlock the phone and choose **File transfer** to use MTP.

| Shortcut | Action |
| --- | --- |
| F3 | Toggle split view |
| Ctrl+T / Ctrl+W | Open or close a tab |
| Ctrl+Tab | Switch tabs |
| Ctrl+D | Bookmark the current folder |
| F2 | Rename the selection |
| Ctrl+Z | Undo a supported local operation in the current window |

## Extracting large archives

Standard extraction uses `bsdtar` and keeps the original archive. For large files, right-click an archive and choose **Extract with HatchZip (Large Files)…**. The **Disk Space Plan** compares the free space needed to keep the archive with the space needed for in-place extraction.

**In-place extraction modifies the source archive and removes it on success.** Keep a separate backup of important data. If extraction stops, open **Interrupted Extractions** to resume or restore the archive. Some layouts, including single-frame `.tar.zst` files, cannot release space as they extract.

HatchZip is enabled by default. Set the automatic size threshold in **Preferences → Use HatchZip**.

## Benchmarks

These results come from one Linux machine with 16 CPU threads, 15 GiB RAM and a WD PC SN5000S NVMe drive. The home filesystem was Btrfs with `compress=zstd:1`. The workload used random, incompressible data, and file contents were verified with SHA-256.

### Copying 100 GiB

| Method | Elapsed time | Extra disk space |
| --- | ---: | ---: |
| Btrfs copy-on-write clone | 0.101 s wall time | Nearly zero initially |
| Byte-for-byte copy with cloning disabled | 18 min 43 s | 98.9 GiB |

The Btrfs clone shares disk blocks until the files change. The physical copy averaged **95.6 MB/s** and was limited by sustained disk writes.

### Extracting a 20 GiB tar archive

| Method | Time | Throughput | Extra space during extraction |
| --- | ---: | ---: | ---: |
| Standard extraction with bsdtar | 39.11 s | 549 MB/s | 20 GiB |
| HatchZip in place | 159.25 s | 134.9 MB/s | 2.125 GiB observed peak |

HatchZip used about **89% less additional space** and took **4.1 times as long**. Its initial plan estimated 513 MiB of free space. Actual usage peaked higher, so leave headroom.

A separate 2 GiB, nine-frame `.tar.zst` run verified pause, restore and resume. The restored archive matched the original, and resuming completed without a measured drop below the starting free space. The single-frame version correctly declined in-place extraction.

## Installation

Kairo packages target x86-64 Linux. From the directory containing the downloaded package, run the command for your system.

| System | Command |
| --- | --- |
| Arch Linux | `sudo pacman -U ./kairo-0.1.0-1-x86_64.pkg.tar.zst` |
| Ubuntu 24.04+ or Debian 13+ | `sudo apt install ./Kairo_0.1.0_amd64.deb` |
| Fedora | `sudo dnf install ./Kairo-0.1.0-1.x86_64.rpm` |
| AppImage | `chmod +x Kairo_0.1.0_amd64.AppImage && ./Kairo_0.1.0_amd64.AppImage` |

The AppImage needs a compatible Linux host with glibc 2.39 or newer and `bsdtar` for standard archive operations. Install GVfs and its MTP backend for Android devices, and `sudo` for administrator actions.

## Build from source

Install Rust 1.93 or newer, a C toolchain, pkg-config, GTK 4.8+, libadwaita 1.5+, GLib/GIO 2.62+ and libarchive's `bsdtar`. Include development headers for the native libraries.

```sh
cargo build --release --locked -p kairo
./target/release/kairo
```

Use `--no-default-features` to omit HatchZip. Default builds use `bsdtar` for RAR files. The optional `--features rar` build requires a C++ compiler and includes UnRAR under its [separate license](crates/hatchzip-core/LICENSE-UNRAR).

### Build Linux packages

From the repository root, use Podman for Debian, RPM and AppImage builds.

```sh
podman build -f packaging/linux/Containerfile -t kairo-linux-packager packaging/linux
podman run --rm -v "$PWD:/project" kairo-linux-packager
```

Packages appear under `target/linux-packages/app/release/bundle/`. On Arch, install the build dependencies listed in the [PKGBUILD](packaging/linux/PKGBUILD) and run the following as a regular user.

```sh
mkdir -p target/linux-packages/arch
export PKGDEST="$PWD/target/linux-packages/arch"
export BUILDDIR="$PWD/target/linux-packages/arch-build"
(cd packaging/linux && makepkg)
```

## License and credits

Kairo is distributed under the [MIT license](LICENSE). The [GTK application](crates/kairo-app) uses a separate [filesystem library](crates/kairo-fs) and a vendored copy of [HatchZip](https://github.com/xevrion/hatchzip) 0.1.14, available under [MIT](crates/hatchzip-core/LICENSE-MIT) or [Apache 2.0](crates/hatchzip-core/LICENSE-APACHE).

The icon adapts the [Rust Project logo](https://www.rust-lang.org/logos) gear under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/), with a graphite finish and a folder and brushstroke K in the center. Kairo is an independent project.
