# Install Rust Swarm

If you have used Go Swarm on this machine, follow the [migration guide](operations/go-to-rust-migration.md) before installing Rust.

## macOS with Homebrew

```sh
brew install --cask Nathandela/swarm/swarm-rust
swarm version
```

The separate legacy `swarm` Cask installs Go v0.29.32. Update the Rust Cask through Homebrew.

## Linux or manual install

Open [Rust 1.0.14](https://github.com/Nathandela/swarm/releases/tag/rust/v1.0.14) and download the archive for your machine. Choose `linux_amd64` for x86-64, `linux_arm64` for arm64, or `darwin_all` for macOS. Save `checksums.txt`, `checksums.txt.sig`, `release-signers.json`, `rust-native-preview.json`, `swarm-rust-install.py`, and `swarm-rust-install.md` from the same release in the download directory.

Use Python 3.10 or later, OpenSSL 3, and the verifier and public key from the [trusted release source](https://github.com/Nathandela/swarm/tree/rust/v1.0.14). Run the following from the download directory, adjusting the archive filename for your machine. The install prefix must be new.

```sh
git clone --depth 1 --branch rust/v1.0.14 https://github.com/Nathandela/swarm.git swarm-release-source
mkdir -p -m 700 "$HOME/.local/share/swarm-rust"
prefix="$HOME/.local/share/swarm-rust/install"
python3 swarm-release-source/scripts/release-rust.py verify "$PWD" swarm-rust_1.0.14_linux_amd64.tar.gz \
  --public-key swarm-release-source/packaging/release/swarm-rust-release.pem \
  --prefix "$prefix" --managed --check-media
mkdir -p "$HOME/.local/bin"
ln -s "$prefix/swarm" "$HOME/.local/bin/swarm"
"$HOME/.local/bin/swarm" version
```

Put `$HOME/.local/bin` on PATH if needed. Run `swarm` to open the board. For a managed install, use `swarm upgrade` to check the signed Rust feed and follow the [managed update instructions](operations/rust-preview-release.md#managed-rust-updates).
