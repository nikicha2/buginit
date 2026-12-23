# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

Buginit is a Linux init system (PID 1) written in Rust that reads systemd-like `.service` files from `/etc/buginit/`.

## Commands

```bash
cargo test --all-targets                      # all tests (what CI runs)
cargo test restart_limit                      # tests matching a substring
cargo test config::loader::tests::ignores_symlinks -- --exact   # one test
cargo clippy --all-targets
cargo fmt --check

make build       # static release build for x86_64-unknown-linux-musl
make initramfs   # build, copy into qemu/rootfs, pack the initramfs (uses sudo)
make run         # initramfs + boot in QEMU (exit: Ctrl+A, then X)
```

This is a binary-only crate, so there is no `--lib` target. `make run` needs KVM access and a host kernel copied to `qemu/vmlinuz`; see `README.md` for setup. The services booted in QEMU are in `qemu/rootfs/etc/buginit/`.

Pushes to `main` publish a GitHub release (`.github/workflows/build.yml`).

## Architecture

Boot pipeline, wired together in `src/main.rs`:

1. `config/` loads and parses unit files. A bad file is reported and left out, and the rest still load.
2. `StartupCoordinator::prepare` (`startup/coordinator.rs`) rejects invalid services (missing references, duplicate names) and builds the `startup_graph/`. Only `After`/`Before` create graph edges. Members of an ordering cycle are excluded and marked `Failed`.
3. `process/reaper.rs` runs a thread that turns `SIGCHLD` into `Event::ChildExited` on an mpsc channel. It calls `waitpid(-1)`, so it reaps every child, including adopted orphans.
4. `event_loop.rs` owns everything else on the main thread. Each iteration drains events, runs due restarts, fires `OnFailure` for newly failed services, then calls `start_next_eligible` to advance startup by one step. Startup is therefore incremental and interleaved with child exits.

`ServiceRegistry` (`process/starter/mod.rs`) is the single store of runtime state: service states, PID-to-name mapping, restart counts, scheduled restarts and pending failure transitions.

Behavior that spans several modules:

- `Requires` and `Wants` are not graph edges. The coordinator resolves them by recursive traversal (`start_config_with`), which returns `Deferred` to retry later and tells optional (`Wants`) cycles apart from mandatory ones.
- A `simple` service is `Ready` as soon as it spawns. `Requires` checks `has_reached_ready`, so a dependency that has since exited still counts. `notify` services are marked `Failed` as unsupported.
- `mark_failed` queues the transition that triggers `OnFailure`. A target starts only if it is still `Pending`. Normal startup skips services that are only `OnFailure` targets until a service naming them is `Failed` (`active_services`); `Requires`/`Wants` from an active service still start them, `After`/`Before` do not.
- Restarts spawn directly from the event loop without going through the coordinator. Only unsuccessful exits count against `RestartLimit`, and a successful exit resets the count. A failed respawn marks the service `Failed` and is not retried.
- Several `StartupCoordinator` methods (`start_services*`, the `prepare_*` variants) are not on the production path, which is `prepare` → `initialize_registry` → `start_next_eligible`.

## Constraints

- PID 1 must never exit or panic. Fatal errors in `main.rs` end in `keep_pid1_alive()`, and a single service's failure must not stop unrelated services.
- Spawning is injected as a closure (`*_with_spawn`, `start_service_with`) so tests can use fake PIDs. Follow this for new code that starts processes.

## Development Guidelines

- Prefer simple, readable Rust implementations over unnecessary
  abstractions or premature generalization.
- Follow the existing project architecture and patterns.
- Avoid introducing new dependencies unless genuinely necessary.
- Keep changes focused on the requested task; don't refactor
  unrelated code.
- Preserve existing behavior unless the task explicitly changes it.
- Add or update tests for behavioral changes.
- Update `docs/service-configuration.md` whenever service
  configuration behavior changes.
- Never remove or weaken tests just to make an implementation pass.
- Before finishing, run relevant tests, `cargo clippy --all-targets`
  and `cargo fmt --check`.

## Documentation

`docs/service-configuration.md` is the reference for unit file syntax and validation; update it when behavior changes. One part is out of date: it says a missing config directory yields an empty list, while the loader returns an error. `WorkingDirectory`, `Environment` and `EnvironmentFile` are still parsed but not applied.
