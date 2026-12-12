# Packaging

CorrosionShell ships as three kinds of package, each for x86_64 and aarch64:

| Package | For | Built with |
|---|---|---|
| `.deb` | Debian 13+, Ubuntu 24.04+, Mint, Pop!_OS | [cargo-deb](https://github.com/kornelski/cargo-deb), dependencies worked out by `dpkg-shlibdeps` |
| `.rpm` | Fedora 40+, openSUSE Tumbleweed | [cargo-generate-rpm](https://github.com/cat-in-136/cargo-generate-rpm), dependencies by shared-library name |
| `.AppImage` | Everything else (Arch, Gentoo, ...), or no root | `appimage/build-appimage.sh` (linuxdeploy + GTK plugin) |

The `.deb` and `.rpm` use the distro's own GTK4, libadwaita, VTE and
GtkSourceView. The AppImage bundles them, so it runs on any distro with
glibc 2.39 or newer and needs nothing else installed.

## Files

| Path | What |
|---|---|
| `io.github.acidz67.CorrosionShell.desktop` | Applications-menu entry |
| `io.github.acidz67.CorrosionShell.metainfo.xml` | AppStream metadata (software centres) |
| `icons/` | App icon: full-colour SVG source, a `-symbolic.svg` for panels and the overview, and 16 to 512 px PNGs rendered from the SVG |
| `appimage/build-appimage.sh` | Builds the AppImage for the host architecture |
| `test/smoke-test.sh` | Installs a package in a clean container and checks the window opens |
| `../install.sh` | One-line installer (`curl ... \| sh`), published as a release asset |
| `test/install-test.sh` | Runs `install.sh` as a sudo user in a clean container against local packages |

The `.deb` and `.rpm` contents are listed in `crates/app/Cargo.toml` under
`[package.metadata.deb]` and `[package.metadata.generate-rpm]`.

If you change the SVG icon, re-render the PNGs:

```sh
for s in 16 32 48 64 128 256 512; do
  rsvg-convert -w $s -h $s icons/io.github.acidz67.CorrosionShell.svg \
    -o icons/io.github.acidz67.CorrosionShell-$s.png
done
```

## Making a release

1. Bump `version` under `[workspace.package]` in the top-level `Cargo.toml`,
   run `cargo check` so `Cargo.lock` follows, and commit.
2. Tag and push: `git tag v0.2.0 && git push origin v0.2.0`.

The **Packages** workflow (`.github/workflows/release.yml`) builds every
package on native x86_64 and arm64 runners, installs each one in clean
Ubuntu 24.04, Debian 13 and Fedora 43 containers to check it starts, and
runs `install.sh` against them on Fedora 43 (rpm), Ubuntu 24.04 (deb) and
Debian 13 (AppImage). It then creates a GitHub Release with the packages,
`install.sh` and a `SHA256SUMS` file, and finally runs the real one-liner
against that release on Fedora and Ubuntu. A tag with
a hyphen (`v0.2.0-beta.1`) becomes a pre-release, which the one-liner skips
unless asked for with `--version`. The workflow refuses a tag
that doesn't match the version in `Cargo.toml`.

To get packages without releasing, run the workflow by hand from the Actions
tab (or open a PR that touches `packaging/`); they're attached to the run as
artifacts.

## Building locally

On Ubuntu 24.04 or Debian 13 with the build dependencies from the main
README installed:

```sh
cargo install --locked cargo-deb cargo-generate-rpm
cargo build --release --locked -p corrosionshell
cargo deb -p corrosionshell --no-build --no-strip -o target/packages/
cargo generate-rpm -p crates/app -o target/packages/
APPIMAGE_EXTRACT_AND_RUN=1 packaging/appimage/build-appimage.sh 0.1.0
```

Then, with Docker running:

```sh
packaging/test/smoke-test.sh debian:trixie target/packages/corrosionshell_0.1.0-1_amd64.deb
packaging/test/smoke-test.sh fedora:43 target/packages/corrosionshell-0.1.0-1.x86_64.rpm
packaging/test/smoke-test.sh debian:trixie target/packages/CorrosionShell-0.1.0-x86_64.AppImage
```
