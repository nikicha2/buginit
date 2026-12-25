# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

Buginit is a Linux init system (PID 1) written in Rust that reads systemd-like `.service` files from `/etc/buginit/`.

## Commands

```bash
cargo test --all-targets                      # all tests
cargo test restart_limit                      # tests matching a substring
cargo test config::loader::tests::ignores_symlinks -- --exact   # one test
cargo clippy --all-targets
cargo fmt --check

make build       # static release build for x86_64-unknown-linux-musl
make initramfs   # build, copy into qemu/rootfs, pack the initramfs (uses sudo)
make run         # initramfs + boot in QEMU (exit: Ctrl+A, then X)
make test-qemu   # boot all scenarios in qemu/tests/ (without KVM: QEMU_ACCEL=tcg)
```

This is a binary-only crate, so there is no `--lib` target. `make run` needs KVM access and a host kernel copied to `qemu/vmlinuz`; see `README.md` for setup. The services booted in QEMU are in `qemu/rootfs/etc/buginit/`.

For pull requests to `main` and pushes to it, CI (`.github/workflows/build.yml`) runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, all tests and, in a separate job without KVM, all QEMU scenarios. Pushes to `main` also publish a GitHub release.

## Architecture

Boot pipeline, wired together in `src/main.rs`:

1. `config/` loads and parses unit files. A bad file is reported and left out, and the rest still load.
2. `StartupCoordinator::prepare` (`startup/coordinator.rs`) rejects invalid services (missing references, duplicate names) and builds the `startup_graph/`. Only `After`/`Before` create graph edges. Members of an ordering cycle are excluded and marked `Failed`.
3. `process/reaper.rs` runs a thread that only wakes the event loop on `SIGCHLD`. Only the main thread may start and reap children: `Command::spawn` waits for its own child if `exec` fails, and panics if another thread has already reaped it. The event loop reaps every child, including adopted orphans, with `reap_child`. That records the exit in the registry while the child is still a zombie, so its PID cannot be reused before that. If the child is the main process of a service, `reap_child` also kills the service's process group at this point, because the group has the same ID. If other processes of the group are left, the registry keeps the exit until `take_finished_cleanups` finds them gone, so restarts and `OnFailure` always follow the cleanup.
4. `event_loop.rs` owns everything else on the main thread. Each iteration reaps all exited children, handles their exits, runs due restarts, fires `OnFailure` for newly failed services, then calls `start_next_eligible` to advance startup by one step. Startup is therefore incremental and interleaved with child exits. Before every service start it reaps again, so nothing is started while an exited child is left. Orphans are only counted, and the number is reported at most once a minute.

`ServiceRegistry` (`process/starter/mod.rs`) is the single store of runtime state: service states, PID-to-name mapping, restart counts, start attempts, scheduled restarts, exits waiting for a process cleanup and pending failure transitions.

Behavior that spans several modules:

- `Requires` and `Wants` are not graph edges. The coordinator resolves them by recursive traversal (`start_config_with`), which returns `Deferred` to retry later and tells optional (`Wants`) cycles apart from mandatory ones.
- Every service process calls `setsid` before `exec` (`service_starter.rs`), so its PID is also the ID of its session and process group. Never signal the group after its leader has been reaped: once it is empty, another group can get the same ID.
- All messages go through `log!` (`console.rs`), because writing to the console can fail or block for any length of time. The macro only adds a message to a queue of limited size, which drops and counts the oldest ones when it is full. A thread writes them and handles all errors. It opens the console itself: services share the standard streams with Buginit and can make them non-blocking.
- A `simple` service is `Ready` as soon as it spawns. `Requires` checks `has_reached_ready`, so a dependency that has since exited still counts. `notify` services are marked `Failed` as unsupported.
- `mark_failed` queues the transition that triggers `OnFailure`. A target starts only if it is still `Pending`. Normal startup skips services that are only `OnFailure` targets until a service naming them is `Failed` (`active_services`); `Requires`/`Wants` from an active service still start them, `After`/`Before` do not.
- Restarts spawn directly from the event loop without going through the coordinator. Only unsuccessful exits count against `RestartLimit`, and a successful exit resets the count. A failed respawn marks the service `Failed` and is not retried.
- The start limit (`StartLimitInterval`, `StartLimitBurst`) is independent of `RestartLimit`. Every start goes through `start_service_with_at` (`process/starter/mod.rs`), which counts the attempt or rejects it. A rejected start has the same consequences as a failed spawn.
- Several `StartupCoordinator` methods (`start_services*`, the `prepare_*` variants) are not on the production path, which is `prepare` → `initialize_registry` → `start_next_eligible`.

## Constraints

- PID 1 must never exit or panic. Fatal errors in `main.rs` end in `keep_pid1_alive()`, and a single service's failure must not stop unrelated services.
- Never use `println!` or `eprintln!`, use `log!`. They can block the event loop, and panic if the console fails. `cargo clippy` rejects them.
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

`docs/service-configuration.md` is the reference for unit file syntax and validation; update it when behavior changes.
