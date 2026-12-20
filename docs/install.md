# Install Rust Swarm

If you have used Go Swarm on this machine, follow the [migration guide](operations/go-to-rust-migration.md) before installing Rust.

**Already using personal Discord?** Read the [upgrade limits](ops/personal-discord.md#upgrading-an-older-installation) before starting 1.1.0. Stop the connector and writers for a consistent backup. Activating personal history writes inbox version 4 even when slash commands are disabled. Older readers reject it. A 1.0.16 managed install needs a separate transition.

## macOS with Homebrew

```sh
brew install --cask Nathandela/swarm/swarm-rust
swarm version
```

The separate legacy `swarm` Cask installs Go v0.29.32. Update the Rust Cask through Homebrew with `brew upgrade --cask Nathandela/swarm/swarm-rust`.

## Linux or manual install

Open [Rust 1.1.0](https://github.com/Nathandela/swarm/releases/tag/rust/v1.1.0) and download the archive for your machine. Choose `linux_amd64` for x86-64, `linux_arm64` for arm64, or `darwin_all` for macOS. Save `checksums.txt`, `checksums.txt.sig`, `release-signers.json`, `rust-native-preview.json`, `swarm-rust-install.py`, and `swarm-rust-install.md` from the same release in the download directory.

The macOS binary is ad hoc signed. Gatekeeper rejected a quarantined copy during release checks. The bundled audio runtime requires macOS 13.5 or later. On Linux it requires glibc and the C++ runtime. See the [platform checks](verification/personal-discord-1.1.0.md#package-contents-and-platform-floor).

Use Python 3.10 or later, OpenSSL 3, and the verifier and public key from the [trusted release source](https://github.com/Nathandela/swarm/tree/rust/v1.1.0). Run the following from the download directory, adjusting the archive filename for your machine. The install prefix must be new. For a terminal-only installation you can omit `--check-media`. Run `swarm release-check-media` before enabling voice.

```sh
git clone --depth 1 --branch rust/v1.1.0 https://github.com/Nathandela/swarm.git swarm-release-source
mkdir -p -m 700 "$HOME/.local/share/swarm-rust"
prefix="$HOME/.local/share/swarm-rust/install"
python3 swarm-release-source/scripts/release-rust.py verify "$PWD" swarm-rust_1.1.0_linux_amd64.tar.gz \
  --public-key swarm-release-source/packaging/release/swarm-rust-release.pem \
  --prefix "$prefix" --managed --check-media
mkdir -p "$HOME/.local/bin"
ln -s "$prefix/swarm" "$HOME/.local/bin/swarm"
"$HOME/.local/bin/swarm" version
```

Put `$HOME/.local/bin` on PATH if needed. Run `swarm` to open the board. For a managed install, use `swarm upgrade` to check the signed Rust feed and follow the [managed update instructions](operations/rust-preview-release.md#managed-rust-updates).
