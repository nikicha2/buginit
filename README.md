# Buginit

## Documentation

- [Service Configuration](docs/service-configuration.md) — supported configuration options, their syntax, validation rules, and implementation status.

## QEMU Testing

### Dependencies

The following tools are required:

- Rust and Cargo
- `x86_64-unknown-linux-musl` Rust target
- musl toolchain
- QEMU (`qemu-system-x86_64`)
- `cpio`
- `gzip`

KVM must be enabled and available on the host to run QEMU with hardware acceleration.

Install the required packages using your distribution's package manager.

For Arch Linux:

```bash
sudo pacman -S qemu-system-x86 cpio gzip musl
```

For Ubuntu/Debian:

```bash
sudo apt install qemu-system-x86 cpio gzip musl-tools
```

Add the required Rust target:

```bash
rustup target add x86_64-unknown-linux-musl
```

### Linux Kernel

The QEMU environment uses the Linux kernel installed on the host.

Copy the kernel image to `qemu/vmlinuz`.

For Arch Linux:

```bash
cp /boot/vmlinuz-linux qemu/vmlinuz
```

For Ubuntu/Debian, check the available kernel images in `/boot/` and copy the appropriate one:

```bash
cp /boot/vmlinuz-<version> qemu/vmlinuz
```

### Build and Run

Build the Rust init process and copy it into the root filesystem:

```bash
make build
```

Build the initramfs:

```bash
make initramfs
```

Run the environment in QEMU:

```bash
make run
```

The `make run` command automatically builds the init process and initramfs before starting QEMU.

To exit QEMU, press `Ctrl+A`, then `X`.

**Note:** KVM must also be accessible to your current user. On some distributions, you may need to add your user to the `kvm` group and log in again for the changes to take effect.

### Supervision Tests

Run the automated scenarios for `Restart`, `RestartSec`, `RestartLimit`, `StartLimitInterval`, `StartLimitBurst`, `OnFailure`, the reaping of child processes, the cleanup of what a service leaves behind, and a console that is stopped or missing:

```bash
make test-qemu                    # all scenarios
make test-qemu SCENARIO="05 09"   # only some, by name prefix
make test-qemu QEMU_ACCEL=tcg     # without KVM, several times slower
```

This needs Python 3 in addition to the dependencies above, but no `sudo`. Every scenario boots its own virtual machine with the unit files from `qemu/tests/scenarios/<name>/` in place of `/etc/buginit/`. The expectations are defined in `qemu/tests/run.py`, and the console logs are written to `target/qemu-tests/`.

By default, the virtual machines use KVM. With `QEMU_ACCEL=tcg`, QEMU emulates the CPU in software instead. The scenarios and their expectations are the same, only the time limits are longer.

For every pull request to `main` and every push to it, GitHub Actions runs all scenarios with `QEMU_ACCEL=tcg` in a job of their own. If it fails, the console logs are attached to the workflow run as `qemu-test-logs`. Another job runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and the unit tests with `cargo test --all-targets`. A push to `main` publishes a release only if all jobs have passed.
