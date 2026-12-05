# Installed Rust PTY recovery rehearsal

The signed Swarm 0.1.0 artifacts were built from `5e42c2cf3cba0c5c05a938bf97378ae23b973134`. Each witness verified the archive with the disposable Ed25519 public key, bootstrapped a fresh managed prefix inside its scratch root, then executed the installed stable `prefix/swarm` launcher for the daemon, CLI and board. The sandbox blocked external network traffic.

| Native host | Signed archive SHA-256 | Installed Swarm SHA-256 |
| --- | --- | --- |
| macOS arm64 | `59a5e2cf27de75062e3f91bb1b86973973d0f3bbfb1bdea4900cdc954e45bde0` | `6e094c861110bcffeafdeb425d7ac69ea63391a91b4d73a8147c5c609ba4fb5c` |
| Linux x86_64 | `c3b61207cc308528b2b3be75db4fb478ecba1ea5ae5964ff2cd2b3a2e3152c41` | `4daf7038b3b9b7cc35dd773f8dc8f9ebf05ab5d33c85319f24f3115df952b521` |

Both receipts show the pinned bundled media self-check, PTY launch and attach, input and resize, daemon SIGKILL, and restoration of the same session and worker birth identity from a different daemon PID. The shim's writer lease remained held with the old daemon exited, then released after the worker and replacement daemon exited. The installed generation stayed selected, the terminal settings were restored and cleanup reported no survivors. These checks cover the shipped media self-test and PTY lifecycle. A live encrypted call has its own qualification gate.

Run the witness with an unused evidence path and space to unpack the selected archive. On the Linux test VM, `TMPDIR=/dev/shm` supplied disposable space after the root volume's `/tmp` filled.

```sh
python3 scripts/verification/parity/installed_board.py \
  --dist /path/to/signed-dist \
  --archive swarm-rust_0.1.0_linux_amd64.tar.gz \
  --public-key /path/to/trusted-disposable-public.pem \
  --evidence /tmp/installed-pty.json
```

## Separate first-hop and ownership canaries

The genuine v0.29.22 Go binary read the public stable release metadata and reported itself current. Its GOBIN copy refused self-staging and identified Go as the owner. The native archive installer refused the occupied predecessor prefix and the Go executable retained its SHA-256. A new private managed prefix passed signed installation, reported Rust 0.1.0 and passed the packaged media check. The old explicit path still reported Go v0.29.22. The side-by-side canary left Go state in its original custody.

The exact Rust image also refused self-staging through a disposable Caskroom symlink and through a private dpkg database, reporting the relevant package manager. These package-owner probes used isolated copies to represent the external owners. The installed PTY witness above exercises the managed launcher and its leases. No existing service or package installation changed.


## Linux arm64 managed generation

The same signed `5e42c2cf` package was installed and exercised inside an offline ARM64 Linux guest on Apple Silicon. The ordinary test user (UID 65534) launched the dashboard and both daemon generations by the stable managed path. The surviving shim kept the writer lock after SIGKILL. The replacement daemon reattached to the same worker. The lease was released after worker exit, terminal settings matched the original, and the reaper reported zero survivors. The bundled native media self-check passed. The guest powered down with status 0.

| Item | SHA-256 |
|---|---|
| Signed Linux arm64 archive | `73bc972cf5691acbcc8a6f0a8a4186ec3eefaa4dd449643892aec5405a662cbe` |
| Executed Rust generation | `676d8687c8318627bd6c4891cbdf3a6483b42cfbf264ac31f4ae7d126080599e` |
| Full guest serial capture | `a23fd61f326b91adf2aa30ed8a312d196eff6081bfa9d9f2d40b843a3f2414db` |

The CPU architecture was native to the host. The guest kernel was LinuxKit 6.10.14 with an ext4 filesystem and an isolated Debian Bookworm userland. The guest setup and kernel hash are recorded in the [archive rehearsal](rust-managed-upgrade.md). The stable-launcher test used witness revision `64b037f5`.


## macOS x86_64 under Rosetta

The same signed universal archive passed the stable-launcher rehearsal from an x86_64 Python process under Rosetta on the Apple Silicon Mac. It rejoined the same worker, restored terminal settings and observed the writer lease across daemon death and release after worker exit. An independent macOS sample identified the actual media-checking Swarm process as `X86-64 (translated)`. The signed package's cold media check took 24.56 seconds in this translated rehearsal. The installed-package witness times media verification separately from terminal input and recovery. The receipt SHA-256 is `666bddaba33fc8d46271cf199f45edb4fc2663f361cf839b8847bd144059c215`. Native Intel hardware was not exercised in this run.

## Signed development checkpoint from November 26

The signed archives for `ded21c92e384ac8560827ce11d3567da0ed190a6` passed the managed install, packaged-media self-check, writer-lease continuity, PTY recovery and fixture cleanup on all four exercised targets. The ARM Linux guest was offline under Apple's Virtualization framework. This checkpoint uses a disposable signing key.

| Execution environment | Archive SHA-256 | PTY receipt SHA-256 |
| --- | --- | --- |
| macOS arm64 native | `bb34a9c08b9074e990611630d63a780bedb59d5be0fa0adcdb11c3bacdca6d5f` | `cc21db32c0b0349912dac963927120192321268fb9321cde4df89b5f9ad73398` |
| macOS x86_64 under Rosetta | `bb34a9c08b9074e990611630d63a780bedb59d5be0fa0adcdb11c3bacdca6d5f` | `3748dda299a04e671f8bd279bbc48e947995f5cc879624996c7171d6b2ab719a` |
| Linux x86_64 native | `23002ac6613ad459054ab122a0e12df8a1a2fdc0b232957ad3b3196767ad5c64` | `895b19c8730caa4576667abcde320c3f2d309f673adde45aefd6d5c5476fec8d` |
| Linux arm64 guest on Apple Silicon | `cd06e43267757469dfbaaaac11b13ed531bc136787fc30130c86bb2253a34ee7` | `f4c11874298033b9fe107c35993e77b8d77163f423ea8cd807f6e2539b57291f` |

The signed `1ceed43c` build passed verification for all three archives. Its managed PTY and bundled media checks also passed on native macOS arm64, translated macOS x86_64 and native Linux x86_64. Their receipt SHA-256 values are `0459e5190c540e5dfd85ea19dab94a4f2ab31ca3cb24257f687e1db65a3c95f9`, `ecf6dbed639b2e1e7779d8f70b56c598c34aa34c71f138fae776a889b144212a` and `80719cbfe7e9cd7714b529f4ecffc8efcd86bcbaadd6f2824becd7450603e3cd`, respectively.

The signed `3d15e157` build repeated the managed-install, bundled media, PTY recovery and fixture cleanup checks on all four execution environments. Native Linux x86_64 also compared signed Go v0.29.24 and this Rust archive through checkout inventory, preserving original Go metadata and proving read-only inventory across worktrees and queued receipts. Its checkout witness SHA-256 is `f6941e72de8e0b942ef25b13dd464ae89bf7b47fc9408c2f6a589b7f6eab787a`.

| Execution environment | Archive SHA-256 | PTY receipt SHA-256 |
| --- | --- | --- |
| macOS arm64 native | `1a613de0b13557d5cf3678272909914471dfc05c50d4ede909a8d52bcc8a90cf` | `b747c65a9688a0f5d25e98de62f4cb1f56ed81e4867d92fec33fbb762022e245` |
| macOS x86_64 under Rosetta | `1a613de0b13557d5cf3678272909914471dfc05c50d4ede909a8d52bcc8a90cf` | `0607b0822eb73c66776e40ae40103e2147f9bc9e108ebe75615d9e540076b690` |
| Linux x86_64 native | `7d8866cbc58644448ec9b075701c3e5c384518e4e9b953220a9ce8829914de5f` | `ce65a99919709ef52dca90f5b17d42f464da55e77f961959e34bf9d164f3cbfe` |
| Linux arm64 guest on Apple Silicon | `01ae3adea3d5f80f7ac24e1130ae334d1f5d0791bfe12aac0dc58d137528f0e3` | `ada17b958cbf57ef81dd91d41f322692407657bcc564a9d8531753ae69a5bf0d` |

## Signed `52e77ee5` qualification

The clean detached source build produced all three signed archives. All four execution environments verified a private managed installation, the packaged media helper, PTY recovery of the same worker after daemon SIGKILL, and writer lease release and terminal restoration after exit. Cleanup left zero fixture processes.

The explicit Rust archive test ran on macOS arm64 and Linux x86_64 against these exact signed assets. Each validated the signature and every member across the three archives, then refused a changed archive digest. Test log SHA-256 is `766a216592c63f8c55c7f2e7381302a2329debea824052dde87fd63e5ea79df2` on macOS and `7872a6cae5473280aef614e0a26debfc8ea005bf0382743d5af1c53416e52db1` on Linux.

Rosetta used `arch -x86_64` for the installed entry points. Kernel process flags confirmed translation for both boards and daemons, the surviving shim, the media checker and the bundled x86_64 Node. The process census SHA-256 is `1d0b7eedc6ff0613dbe28ffd327d38848976db28dc3a42017eaf313fb3ef88cd`. The aarch64 test used an offline Apple Virtualization guest with LinuxKit 6.10.14 and Debian 12. Its serial capture SHA-256 is `44547653770c76af0aae01790f4c24a40036fe1f017da79c5584c82d8e26451c`.

| Execution environment | Archive SHA-256 | PTY receipt SHA-256 |
| --- | --- | --- |
| macOS arm64 native | `0a89875d2fe2db60d088f7c941f38c79d2fdaf667a11575c61e375c10d2dd88d` | `00d10fae1a8bdc3dd44460dd44fa2f511f3b4af093d49fc50877ff8b8067e9ea` |
| macOS x86_64 under Rosetta | `0a89875d2fe2db60d088f7c941f38c79d2fdaf667a11575c61e375c10d2dd88d` | `972e01a7bbf35d39a5817720457f0bf45ebde4ab4afbb73c63ee5add29e452d0` |
| Linux x86_64 native | `51fea5361817bbe5890ca86ae64521f70a10a1a7599e05f4ac40e3038a3c6680` | `c9a9b54cd492b86f201e948d4db098f47d85a9e04e5451c2def54b7c8045aea5` |
| Linux aarch64 in the offline Apple VZ guest | `7ce95658e4bdb485a6ffa1e93e6f7b3556a3f37cee4ef89ce1a8aca6252e5019` | `312422fcaefc952923993edd8e7152d97250f97ae5e2cdf918bb705d68aeef18` |

## December 5 private signed preview

Frozen source `d74cb35c2285ceb196c36960d83691bb70bbd454` built four optimized targets and produced the three 0.1.0 preview archives below. The release verifier authenticated all three with a disposable Ed25519 key. The build used the independently verified Node 24.17.0 archives and pinned DAVE source. The two Linux archives were built and verified on the Mac. Their runtime qualification was outside this round.

| Archive | SHA-256 |
| --- | --- |
| Universal Darwin | `6f9c7b3f0c6dce4010c1122353328700f8fbf05efba93df8f579dd5088c27192` |
| Linux x86_64 | `3fb6b15559f37a304c3759ee2103008069d57372190936071facb0964155022d` |
| Linux aarch64 | `4199cabec21b79e8548818b6a04ca035c65e252a3adda4c31d1f3f29e63f8eb9` |

Private installed macOS arm64 and x86_64 under Rosetta passed real PTY input and resize, daemon SIGKILL, recovery of the same worker, release of the writer lease, and terminal restoration. The bundled media self-check passed including Opus, cipher and DAVE. Kernel process flags verified the translated executables. Exact installed binary SHA-256 is `1289a0a47b8997c2c4b601f8e64a178029ed98eb0f19194e34e0274085c45d9c`. The PTY receipts are `671683c5bd6fc53ba18dec744f6e8278803e490e65fc5112329ab56bfd4078c4` and `f3b357c793bf0f7319a24102f7e0b66996e7a77f58a66cfb71a0d10925005176`. The separate translated media log hash is `817783b42e79fed7d29ad8a7f2b6e74f132abacfa2f64bcca99a7ff37d5b2945`.

The native Rust verifier independently accepted all three signatures and archive member sets and refused digest tampering. Its log SHA-256 is `e2bae6d0908ba5f3960a20a2d10fec61297954727c6745f46c9a179e83b0fb84`. Package installation refused a wrong key and an appended archive byte before creating a prefix. Staging through disposable Caskroom, GOBIN and Cargo paths correctly deferred to their owners. The negative-test receipt SHA-256 is `e71d4059f9aa1ccec28681f68751343b4f75a7eeb6ca8670fca75ac22310f616`.

On native macOS the installed stopped Go roster inspector refused both a held canonical lock and a real Go owner that used different lock and socket paths. A clean read preserved state bytes, modes and inodes and left no managed generation effect or inflight marker. A real Rust daemon was the positive control and created the effect marker. Manual rollback of a scratch launcher and original Go companion worked before a writer started, and after a scoped stopped Claude label edit Go reopened the same identity with the edits intact. Receipt SHA-256 is `89904bf49d7c59b1288005b12d40ca77fd0849f964249a1a2180ade1100b8405`. This uses a manually controlled fixture launcher. A shipped package-manager transition, a live Discord call and downloaded Gatekeeper execution require separate evidence.
