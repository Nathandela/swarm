#!/usr/bin/env python3
"""Three networkless x86 Linux boots, real systemd + Codex, synthetic Claude and model.

Run with the distro Python. Requires static busybox, cpio, e2fsprogs, QEMU and
a matching Ubuntu kernel and virtio_blk. All mutable files are temporary.
"""
import argparse
import os
from pathlib import Path
import re
import select
import shutil
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent


def build_image(directory, args):
    root, ram = directory / "root", directory / "initramfs"

    def copy(source, destination, mode=0o755):
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, destination)
        destination.chmod(mode)

    def add_libraries(binary):
        libs = subprocess.check_output(["ldd", binary], text=True)
        for path in re.findall(r"(/\S+) \(", libs):
            if not (root / path[1:]).exists():
                copy(path, root / path[1:])

    def executable(binary, target):
        copy(binary, root / target)
        add_libraries(binary)

    for name in ["dev", "proc", "sys", "newroot", "bin"]:
        (ram / name).mkdir(parents=True)
    copy("/usr/bin/busybox", ram / "bin/busybox")
    copy(args.block_module, ram / "virtio_blk.ko", 0o644)
    (ram / "init").write_text("""#!/bin/busybox sh
set -e
/bin/busybox --install -s /bin
export PATH=/bin
mount -t devtmpfs devtmpfs /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
insmod /virtio_blk.ko
for i in 1 2 3 4 5; do test -b /dev/vda && break; sleep 1; done
mount -o rw /dev/vda /newroot
chown -R 0:0 /newroot
mount --move /proc /newroot/proc
mount --move /sys /newroot/sys
mount --move /dev /newroot/dev
exec switch_root /newroot /sbin/init
""")
    (ram / "init").chmod(0o755)
    with (directory / "initrd").open("wb") as out:
        entries = b"".join(os.fsencode(p.relative_to(ram)) + b"\0" for p in ram.rglob("*"))
        subprocess.run(["cpio", "--null", "--owner=0:0", "-H", "newc", "-o"],
                       cwd=ram, input=entries, stdout=out, check=True)

    for name in ("dev proc sys run tmp sbin usr/bin home etc/dbus-1 etc/default var/tmp var/log "
                 "var/lib/dbus var/run lib/systemd/system etc/systemd/system root proof state "
                 "fixture/work fixture/home/.codex fixture/home/.claude/projects/-fixture-work").split():
        (root / name).mkdir(parents=True, exist_ok=True)
    (root / "tmp").chmod(0o1777)
    for name in ("state", "proof", "fixture/home", "fixture/home/.claude", "fixture/home/.codex"):
        (root / name).chmod(0o700)
    copy("/usr/bin/busybox", root / "bin/busybox")
    for name in "cat sh sleep touch".split():
        (root / "bin" / name).symlink_to("busybox")
    for name in ("systemd", "systemd-shutdown"):
        path = "usr/lib/systemd/" + name
        executable("/" + path, path)
        (root / "lib/systemd" / name).symlink_to("/" + path)
    (root / "sbin/init").symlink_to("/usr/lib/systemd/systemd")
    executable("/usr/bin/systemctl", "usr/bin/systemctl")
    for unit in ("systemd-reboot.service final.target shutdown.target reboot.target "
                 "umount.target systemd-poweroff.service poweroff.target").split():
        path = "lib/systemd/system/" + unit
        copy("/" + path, root / path, 0o644)
    (root / "etc/hostname").write_text("swarm-test\n")
    (root / "etc/passwd").write_text("root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:Nobody:/:/sbin/nologin\n")
    (root / "etc/group").write_text("root:x:0:\ntty:x:5:\nnogroup:x:65534:\n")
    (root / "etc/os-release").write_text('ID=ubuntu\nNAME=Test\nPRETTY_NAME="Swarm disposable reboot witness"\n')
    (root / "etc/machine-id").write_text("0b7c4bb08c764f54b60f36a5e9988541\n")
    (root / "etc/fstab").write_text("/dev/vda / ext4 rw 0 0\n")
    (root / "etc/systemd/system/default.target").write_text("""[Unit]
DefaultDependencies=no
Description=Private reboot witness
Wants=exercise.service
""")
    (root / "etc/systemd/system/exercise.service").write_text("""[Unit]
DefaultDependencies=no
Description=Swarm lifecycle exercise
Conflicts=shutdown.target
Before=shutdown.target
[Service]
Type=simple
KillMode=control-group
TimeoutStopSec=20
ExecStart=/usr/bin/python3 -uB /guest.py
StandardOutput=tty
StandardError=tty
TTYPath=/dev/console
""")
    if args.legacy:
        executable(args.legacy, "bin/swarm")
    executable(args.candidate, "bin/swarm-next" if args.legacy else "bin/swarm")
    for path in (root / "etc/systemd/system").iterdir():
        path.chmod(0o644)
    copy(args.codex, root / "bin/codex")
    copy(HERE / "reboot/claude", root / "bin/claude")
    copy(HERE / "reboot/guest.py", root / "guest.py")
    for path in ("parity_ipc.py", "parity_runtime.py", "parity_codex.py", "parity/swarm-parity"):
        copy(HERE / path, root / path)
    copy(HERE / "parity/swarm-parity", root / "fixture/bin/driver")
    executable("/usr/bin/python3", "usr/bin/python3")
    stdlib = Path("/usr/lib") / f"python{sys.version_info.major}.{sys.version_info.minor}"
    shutil.copytree(stdlib, root / "usr/lib" / stdlib.name, ignore=shutil.ignore_patterns("__pycache__"))
    for library in stdlib.glob("lib-dynload/*.so"):
        add_libraries(library)
    image = directory / "guest.raw"
    with image.open("xb") as disk:
        disk.truncate(896 << 20)
    subprocess.run(["mkfs.ext4", "-q", "-F", "-m", "0", "-E",
                    "lazy_itable_init=0,lazy_journal_init=0,root_owner=0:0", "-d", root, image], check=True)
    shutil.rmtree(root)


def boot(directory, args, stage):
    cmd = [args.qemu, "-no-reboot", "-accel", "tcg", "-cpu", "max", "-smp", "2", "-m", "1800",
           "-nodefaults", "-display", "none", "-serial", "stdio", "-nic", "none",
           "-kernel", args.kernel, "-initrd", "initrd", "-append",
           "console=ttyS0 panic=-1 quiet random.trust_cpu=on systemd.log_target=console swarm.disposable=1",
           "-drive", "if=virtio,file=guest.raw,format=raw"]
    if args.rom_dir:
        cmd.extend(["-L", Path(args.rom_dir).resolve(strict=True)])
    if args.bios:
        cmd.extend(["-bios", args.bios])
    env = {key: value for key, value in os.environ.items()
           if key in ("PATH", "LD_LIBRARY_PATH", "QEMU_MODULE_DIR")}
    env.update(HOME=str(directory), TMPDIR=str(directory))
    vm = subprocess.Popen(cmd, cwd=directory, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, env=env)
    deadline = time.monotonic() + 420
    output = b""
    try:
        while time.monotonic() < deadline:
            if not select.select([vm.stdout], [], [], 1)[0]:
                continue
            chunk = os.read(vm.stdout.fileno(), 4096)
            if not chunk:
                break
            sys.stdout.buffer.write(chunk)
            sys.stdout.flush()
            output = (output + chunk)[-65536:]
            if b"GUEST_TEST_FAILED" in output:
                raise RuntimeError("guest test failed")
            if stage == 1 and b"CUT_POWER_NOW" in output:
                # Only this subprocess owns the private guest. It has no host mounts.
                vm.kill()
                vm.wait()
                return
        if vm.wait(timeout=3) or b"WITNESS_STEP_OK" not in output or stage == 1:
            raise RuntimeError("guest ended without the expected shutdown witness")
    finally:
        if vm.poll() is None:
            vm.kill()
            vm.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ["candidate", "codex", "kernel", "block-module"]:
        parser.add_argument("--" + option, type=Path, required=True)
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--bios")
    parser.add_argument("--rom-dir")
    parser.add_argument("--legacy", type=Path, help="start the first boot with a pre-recovery Rust binary")
    options = parser.parse_args()
    options.kernel = options.kernel.resolve(strict=True)
    if options.bios:
        options.bios = Path(options.bios).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="sw-reboot-") as folder:
        build_image(Path(folder), options)
        for stage in range(3):
            boot(Path(folder), options, stage)
    print("Three distinct boots, graceful shutdown and sudden power loss passed.")
