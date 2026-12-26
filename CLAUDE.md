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

This is a binary-only crate, so there is no `--lib` target. `make run` and `make test-qemu` need a host kernel copied to `qemu/vmlinuz` and KVM access (`make test-qemu` also works without KVM, see above); see `README.md` for setup. `make run` boots the services in `qemu/rootfs/etc/buginit/`.

## Testing and CI

- Unit tests are in the source files. Where possible, they use fake PIDs and pass the time as an argument, see [Constraints](#constraints).
- The QEMU scenarios test what needs a real PID 1 and kernel: restarts of real processes, process groups, orphans and the console. Each has a directory in `qemu/tests/scenarios/` and an entry in `SCENARIOS` in `qemu/tests/run.py`, with its last expected event and its checks. The comment at the top of `run.py` explains the special files. `make test-qemu SCENARIO="05 09"` runs only some, and the console logs are in `target/qemu-tests/`.
- Locally, the scenarios run with KVM. CI uses software emulation (`QEMU_ACCEL=tcg`), which is several times slower. Scenarios must wait for events instead of assuming how long something takes.
- For pull requests to `main` and pushes to it, CI (`.github/workflows/build.yml`) runs two independent jobs: `test` with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and all unit tests, and `qemu` with all scenarios. Pushes to `main` also publish a GitHub release, but only if both jobs and the release build have passed.

## Architecture

Boot pipeline, wired together in `src/main.rs`:

1. `config/` loads and parses unit files. A bad file is reported and left out, and the rest still load.
2. `StartupCoordinator::prepare` (`startup/coordinator.rs`) rejects invalid services (missing references, duplicate names) and builds the `startup_graph/`. Only `After`/`Before` create graph edges. Members of an ordering cycle are excluded and marked `Failed`.
3. `process/reaper.rs` runs a thread that only wakes the event loop on `SIGCHLD`. Only the main thread may start and reap children: `Command::spawn` waits for its own child if `exec` fails, and panics if another thread has already reaped it. The event loop reaps every child, including adopted orphans, with `reap_child`. That records the exit in the registry while the child is still a zombie, so its PID cannot be reused before that. If the child is the main process of a service, `reap_child` also kills the service's process group at this point, because the group has the same ID. If other processes of the group are left, the registry keeps the exit until `take_finished_cleanups` finds them gone, so restarts and `OnFailure` always follow the cleanup.
4. `event_loop.rs` owns everything else on the main thread. Each iteration reaps all exited children, handles their exits, runs due restarts, fires `OnFailure` for newly failed services, then calls `start_next_eligible_with_spawn` to advance startup by one step. Startup is therefore incremental and interleaved with child exits. Before every service start it reaps again, so nothing is started while an exited child is left. The exits found then are handled in the next iteration, so services that exit again and again cannot keep one from ending. Orphans are only counted, and the number is reported at most once a minute.

`ServiceRegistry` (`process/starter/mod.rs`) is the single store of runtime state: service states, PID-to-name mapping, restart counts, start attempts, scheduled restarts, exits waiting for a process cleanup and pending failure transitions.

Behavior that spans several modules:

- `Requires` and `Wants` are not graph edges. The coordinator resolves them by recursive traversal (`start_config_with`), which returns `Deferred` to retry later and tells optional (`Wants`) cycles apart from mandatory ones.
- Every service process calls `setsid` before `exec` (`service_starter.rs`), so its PID is also the ID of its session and process group. Never signal the group after its leader has been reaped: once it is empty, another group can get the same ID. Processes that have moved to another group escape the cleanup; finding them would need cgroups.
- All messages go through `log!` (`console.rs`), because writing to the console can fail or block for any length of time. The macro only adds a message to a queue of limited size (`MAX_WAITING`), which drops the oldest ones when it is full. A thread writes them, reports how many were dropped, and after an error reopens the console until the message is written. It opens the console itself: services share the standard streams with Buginit and can make them non-blocking. If the thread cannot start, `start` tries once to report that without blocking, and no messages follow. Without a console, PID 1 has closed standard streams, and the Rust runtime aborts if `/dev/null` is missing too. `open_missing_streams` runs before the runtime to prevent that.
- A `simple` service is `Ready` as soon as it spawns. `Requires` checks `has_reached_ready`, so a dependency that has since exited still counts. `notify` services are marked `Failed` as unsupported.
- `mark_failed` queues the transition that triggers `OnFailure`. A target starts only if it is still `Pending`. Normal startup skips services that are only `OnFailure` targets until a service naming them is `Failed` (`active_services`); `Requires`/`Wants` from an active service still start them, `After`/`Before` do not. Services that `prepare` rejects and members of an ordering cycle are never active. The former are not in `configurations()` either, so their own targets are started by the normal startup.
- Restarts spawn directly from the event loop without going through the coordinator. Only unsuccessful exits count against `RestartLimit`, and a successful exit resets the count. A failed respawn marks the service `Failed` and is not retried.
- The start limit (`StartLimitInterval`, `StartLimitBurst`) is independent of `RestartLimit`. Every start goes through `start_service_with_at` (`process/starter/mod.rs`), which counts the attempt or rejects it. A rejected start has the same consequences as a failed spawn.
- Several `StartupCoordinator` methods (for example `start_services*`, `start_next_eligible` and most `prepare_*` variants) are not on the production path, which is `prepare` → `initialize_registry` → `start_next_eligible_with_spawn`, and `start_on_failure_target_with_spawn` for `OnFailure`.

## Constraints

- PID 1 must never exit or panic. Fatal errors in `main.rs` end in `keep_pid1_alive()`, and a single service's failure must not stop unrelated services.
- Never use `println!` or `eprintln!`, use `log!`. They can block the event loop, and panic if the console fails. `cargo clippy` rejects them.
- Spawning is injected as a closure (`*_with_spawn`, `start_service_with`) so tests can use fake PIDs, and code that depends on the time takes `now` as an argument (for example `*_at`). Follow this for new code that starts processes or measures time.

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
