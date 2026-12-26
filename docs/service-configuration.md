# Buginit Service Configuration

Buginit reads systemd-inspired, INI-style service unit files. A file contains one or more sections, but only `[Unit]` and `[Service]` are supported. Attributes are written as `NAME=value`. Attribute names and section names are case-sensitive; `#` and `;` begin comments only when they are at the start of a trimmed line.

Every service file must contain:

- a `[Service]` section; and
- a `[Service] ExecStart` attribute.

The `[Unit]` section is optional. Unknown sections or attributes, malformed declarations, duplicate single-value service attributes, and semantic validation errors reject the file.

## Supported sections and attributes

### `[Unit]`

| Attribute | Purpose |
|---|---|
| `Requires` | Declares services required by this service. |
| `Wants` | Declares services that this service wants to have started, without making their success mandatory. |
| `After` | Specifies services that should be started before this service. |
| `Before` | Specifies services that should be started after this service. |
| `OnFailure` | Declares services to start when this service reaches its final `Failed` state. |

### `[Service]`

| Attribute | Purpose |
|---|---|
| `Type` | Defines the service startup type. |
| `ExecStart` | Specifies the executable and its arguments. |
| `WorkingDirectory` | Sets the working directory for the service process. |
| `Environment` | Defines environment variables passed to the service. |
| `EnvironmentFile` | Specifies files from which environment variables should be loaded. |
| `Restart` | Defines the conditions under which Buginit should restart a service. |
| `RestartSec` | Defines the delay before each automatic restart. |
| `RestartLimit` | Defines the maximum number of consecutive automatic restarts after unsuccessful exits. |
| `StartLimitInterval` | Defines the period of time to which `StartLimitBurst` applies. |
| `StartLimitBurst` | Defines the maximum number of start attempts within `StartLimitInterval`. |

## Attribute reference

### `[Unit] Requires`

- **Section:** `[Unit]`
- **Purpose:** Declares services that are required for this service to start. A service with a `Requires` dependency starts only if all its required services start successfully and become ready.
- **Format:** One or more whitespace-separated service names, for example `Requires=database cache`.
- **Default:** No required services.
- **Validation:** The value cannot be empty. Duplicate service names within the list and references to the service itself are rejected. References to other services are not checked during configuration parsing. They are checked before startup, and a service that requires a service that was not loaded is marked `Failed`.
- **Implementation status:** **Implemented.** The parser and validator handle this attribute, the startup coordinator recursively starts required services first, and the dependent is marked `Failed` if any required service fails or does not reach `Ready`. Shared required services are started once. A cycle made of `Requires` relationships, or of `Requires` combined with `After` or `Before`, is detected and reported as a mandatory dependency cycle, and its members are marked `Failed`. A cycle that includes `Wants` is not treated as a mandatory dependency cycle; traversal defers that optional branch and retries it after the optional relationship has been broken by normal startup.

  - A required service only has to reach `Ready` once. The dependent can still start if the required service has since exited, is waiting for a restart, or has become `Failed`. A restart or later failure of a required service does not affect dependents that are already running.
  - If a required service never reached `Ready`, the dependent is not started and is marked `Failed`. This includes a required service that failed to load, was rejected before startup, or could not be spawned. The same then applies to services that require the dependent.
  - `Requires` starts the required service first, so ordering it after its dependent is a contradiction. In this example, `a` needs `b` to be `Ready` before it starts, but `b` has to wait for `a`. Neither service is started, and both are marked `Failed`:

    ```ini
    # a.service
    [Unit]
    Requires=b

    [Service]
    ExecStart=/usr/bin/a
    ```

    ```ini
    # b.service
    [Unit]
    After=a

    [Service]
    ExecStart=/usr/bin/b
    ```

    `Before=b` in `a.service` has the same effect as `After=a` in `b.service`.

### `[Unit] Wants`

- **Section:** `[Unit]`
- **Purpose:** Declares optional services that Buginit should attempt to start alongside this service. `Wants` does not make the wanted service mandatory: a missing wanted service, a wanted service's startup failure, or a wanted service's unsupported type does not prevent the requesting service from reaching `Ready`.
- **Format:** One or more whitespace-separated service names.
- **Default:** No wanted services.
- **Validation:** The value cannot be empty. Names must be unique within `Wants`, and a service cannot list itself.
- **Implementation status:** **Implemented.** During recursive startup, Buginit attempts existing wanted services before starting the requesting service. `Wants` itself does not create an ordering edge or make the wanted service a mandatory dependency.

  **Runtime behavior:**

  - If a wanted service name does not exist, it is reported as a missing optional reference. The missing service is ignored, and the requesting service can still start normally.
  - If a wanted service starts successfully, it reaches `Ready`; once it is no longer pending, it is not started again during shared traversal.
  - If a wanted service fails to spawn, or is a `notify` service whose type is unsupported, it is left or marked `Failed`. This does not fail or block the requesting service.
  - A wanted service's own `Requires` dependencies are mandatory for that wanted service: all such dependencies must reach `Ready` before the wanted service starts. Failure of those dependencies makes the wanted service `Failed`, but does not make the original requester `Failed`.
  - A wanted service also participates recursively in ordering constraints. `After` and `Before` predecessors discovered for the wanted service are started or considered before it. A predecessor that fails does not by itself block the successor, unless the successor has a mandatory `Requires` relationship on that predecessor.
  - A wanted service can be deferred when recursive traversal encounters an optional cycle or an ordering predecessor that cannot yet be traversed. Mutual `Wants` cycles are broken for startup: one service starts first and becomes `Ready`, after which traversal retries the deferred wanted service. The same retry behavior applies to a wanted branch deferred by a mixed `Wants`/`Requires` cycle. No optional cycle is reported as a mandatory dependency-cycle failure.
  - A cycle that contains `Requires` relationships but no `Wants` is still detected and both (or all) participating services are marked `Failed`. `After`/`Before` ordering cycles are separate ordering-cycle failures handled by the graph and are not converted into `Wants` failures.
  - Ordering constraints do not turn a wanted service into a mandatory dependency. A service listed in `After` or `Before` is an ordering predecessor/successor, not a required dependency, and does not gate readiness unless it is also named in `Requires`.

### `[Unit] After`

- **Section:** `[Unit]`
- **Purpose:** Specifies services that should be started before this service.
- **Format:** One or more whitespace-separated service names.
- **Default:** No ordering dependencies.
- **Validation:** The value cannot be empty. Names must be unique within `After`, and a service cannot list itself. The same referenced service cannot be listed in both `After` and `Before` on one service.
- **Implementation status:** **Implemented.** A service whose `After` names a service that was not loaded is marked `Failed`. `After` creates a directed ordering edge from the referenced service to this service. The startup graph produces a deterministic topological order that places the referenced services before this service. `After` only orders services: it does not activate an `OnFailure` target that is waiting for a failure, and this service starts without waiting for such a target.

### `[Unit] Before`

- **Section:** `[Unit]`
- **Purpose:** Describes services that this service should start before.
- **Format:** One or more whitespace-separated service names.
- **Default:** No ordering dependencies.
- **Validation:** The value cannot be empty. Names must be unique within `Before`, and a service cannot list itself. The same referenced service cannot be listed in both `After` and `Before` on one service.
- **Implementation status:** **Implemented.** A service whose `Before` names a service that was not loaded is marked `Failed`. `Before` creates a directed ordering edge from this service to each referenced service. The startup graph produces a topological startup order that obeys these edges. Genuine ordering cycles are detected; their cycle members are excluded from the remaining startup order and marked `Failed`, while independent services can still start. Like `After`, `Before` only orders services and does not activate a waiting `OnFailure` target.

### `[Unit] OnFailure`

- **Section:** `[Unit]`
- **Purpose:** Names services that are started when this service reaches its final `Failed` state.
- **Format:** One or more whitespace-separated service names.
- **Default:** No failure actions.
- **Validation:** The value cannot be empty. Names must be unique within `OnFailure`, and a service cannot list itself. The parser does not verify that a referenced service exists. A missing target does not affect this service or the other targets. It is reported when the failure occurs, but not if this service is rejected before startup because its `Requires`, `After` or `Before` names a missing service.
- **Implementation status:** **Implemented.**

  **When targets are started:**

  Targets are started once, when the service becomes `Failed`, not after every unsuccessful process exit. A service becomes `Failed` when:

  - its process cannot be spawned, either at the initial start or during an automatic restart, for example because the executable or a required `EnvironmentFile` is missing. A failed spawn is not retried, whatever `Restart` and `RestartLimit` say;
  - its process exits unsuccessfully after `RestartLimit` has been used up;
  - a restart is due, even after a successful exit, but the [start limit](#service-startlimitinterval-and-startlimitburst) does not allow another start; or
  - startup rejects it, for example because a required service did not reach `Ready`, a `Requires`, `After` or `Before` reference is missing, it is part of an ordering cycle, or it uses `Type=notify`.

  Without a start limit, the restart settings therefore decide whether an unsuccessful exit leads to `OnFailure`:

  | Configuration | After an unsuccessful exit |
  |---|---|
  | `Restart=no` or omitted | The service stays `Exited`, not `Failed`. Targets are not started. |
  | `Restart=always` or `on-failure`, no `RestartLimit` | The service is restarted every time. Targets are started only if a restart cannot spawn the process. |
  | `Restart=always` or `on-failure`, with `RestartLimit` | The service is restarted until the limit is used up. The next unsuccessful exit makes it `Failed` and starts the targets. |

  A successful exit by itself never starts the targets. With `Restart=always`, they are started if the restart that follows cannot spawn the process or is rejected by the start limit.

  **Interaction with normal startup:**

  - A service named in `OnFailure` is not started during normal boot. It waits until at least one service naming it is `Failed`. Two services that are only named in each other's `OnFailure` therefore never start.
  - It does start during normal boot if an active service pulls it in through `Requires` or `Wants`. A service does not pull anything in while it is itself waiting for a failure, or if it is rejected before startup because of a missing reference or an ordering cycle.
  - `After` and `Before` only order services and do not activate a waiting target. A target may use `After` to name the service it handles, but this is not what starts it.
  - The target's own `Requires`, `Wants` and ordering are respected when it is started. If a service it requires never reached `Ready`, the target becomes `Failed` as well.
  - A target that has already been started is not started again, even if its process has since exited.
  - Targets are attempted independently. If one fails to start, the error is reported and the others are still attempted. A target that becomes `Failed` starts its own `OnFailure` targets.
  - If a unit file cannot be read or parsed, its `OnFailure` is not known. Services named only there are started during normal boot like any other service.

  In this example, `recovery` is not started at boot. If every run of `application` exits unsuccessfully, `application` is restarted twice, and its third unsuccessful exit starts `recovery`:

  ```ini
  # application.service
  [Unit]
  OnFailure=recovery

  [Service]
  ExecStart=/usr/bin/application
  Restart=on-failure
  RestartLimit=2
  ```

  ```ini
  # recovery.service
  [Service]
  ExecStart=/usr/bin/recovery
  ```

### `[Service] Type`

- **Section:** `[Service]`
- **Purpose:** Defines how Buginit determines when a service has successfully started and is ready.
- **Format:** `simple` or `notify`, case-insensitively.
  - **`simple`:** The service is considered ready immediately after Buginit successfully starts its process. No additional notification from the service is required.
  - **`notify`:** The service is considered ready only after it explicitly notifies Buginit that its initialization has completed. This allows a service to perform initialization tasks before other services that depend on its readiness are allowed to start.
- **Default:** `simple`.
- **Validation:** Any value other than `simple` or `notify` is rejected. The attribute may only be specified once.
- **Implementation status:** **Partially implemented.** `simple` services are spawned and transition from `Pending` to `Starting` and then to `Ready` on successful spawn, or to `Failed` on spawn failure. `notify` is parsed and stored, but `notify` services are not spawned; they are marked `Failed` and startup reports that the type is unsupported. There is currently no notification mechanism or notification-based readiness transition.

### `[Service] ExecStart`

- **Section:** `[Service]`
- **Purpose:** Identifies the executable and supplies its command-line arguments.
- **Format:** A shell-like command string. The first whitespace-separated token is the executable, and remaining tokens become arguments. Quotes and backslashes support grouped or escaped arguments:

  - Single quotes preserve backslashes and double quotes literally.
  - Double quotes preserve text and allow `\` escapes for the next character.
  - Backslashes outside quotes or in double quotes escape the next character.
  - `"hello world"` and `'hello world'` become one argument.

- **Default:** No default. This attribute is required for every service.
- **Validation:** It may be specified only once. The executable cannot be empty or contain a NUL character. Unterminated quotes are rejected.
- **Implementation status:** **Implemented.** The executable and argument vector are passed to the process starter, which uses `Command::new(...).args(...)` to spawn the process. It must run in the foreground, because the service ends with it (see [Process cleanup](#process-cleanup)).

### `[Service] WorkingDirectory`

- **Section:** `[Service]`
- **Purpose:** Sets the working directory of the spawned service process.
- **Format:** One path string:

  ```ini
  [Service]
  WorkingDirectory=/var/lib/my-application
  ExecStart=/usr/bin/my-application
  ```

- **Default:** No working directory is configured. The child is then spawned with the process starter's normal working directory.
- **Validation:** It may be specified only once. The value cannot be empty or contain a NUL character.
- **Implementation status:** **Implemented.** Before spawning the child, Buginit passes the configured path to `Command::current_dir`. If the directory does not exist or cannot be accessed, process spawn fails and the service is marked `Failed`. This also applies if the path exists but is not a usable directory. The service is therefore not started successfully while `WorkingDirectory` points to an invalid location.

### `[Service] Environment`

- **Section:** `[Service]`
- **Purpose:** Adds environment variable assignments to the environment passed to the service process.
- **Format:** Repeat the attribute once per variable:

  ```ini
  [Service]
  Environment=PORT=8080
  Environment=DEBUG=true
  ```

  Each entry must use `NAME=value`. The value may contain additional `=` characters, such as `URL=https://example.test?a=b`. Values are not interpreted or expanded by a shell.

- **Default:** No additional variables are configured. Environment variables inherited by Buginit remain available unless an assignment with the same name overrides them.
- **Validation:** An entry cannot be empty or lack `=`. The variable name must begin with an ASCII letter or `_` and contain only ASCII letters, digits, or `_`. For example, `PORT=8080`, `_PRIVATE=1`, and `EMPTY=` are valid. Names such as `9PORT` or `BAD-NAME` are rejected.
- **Implementation status:** **Implemented.** Buginit adds each assignment to the child process environment with `Command::env`. Multiple assignments are retained and all are passed to the spawned process. If the same variable is assigned more than once, the last assignment for that variable wins. Configured assignments override inherited variables with the same name, while inherited variables with unrelated names remain available.

### `[Service] EnvironmentFile`

- **Section:** `[Service]`
- **Purpose:** Loads environment variables from one or more external files and adds them to the service process environment.
- **Format:** Specify one or more whitespace-separated paths on an attribute line, and/or repeat the attribute:

  ```ini
  [Service]
  EnvironmentFile=/etc/buginit/application.env
  ```

  A complete environment file can look like this:

  ```bash
  SECRET=my-super-secret
  PORT=8080
  ```

  Files are plain text. Supported lines use `KEY=VALUE` assignments. The parser:

  - trims surrounding whitespace from variable names and values;
  - supports values containing spaces, for example `DESCRIPTION=application server`;
  - strips a matching pair of surrounding single or double quotes, for example `NAME='application server'` or `NAME="application server"`;
  - supports additional `=` characters in a value by splitting only at the first `=`, for example `URL=a=b=c`;
  - accepts empty values, such as `NAME=`;
  - ignores empty lines and comment lines whose trimmed line begins with `#` or `;`.

- **Default:** No environment files are loaded.
- **Validation:** The whole attribute value cannot be empty. Every path item must be non-empty, must be an absolute path (for optional entries, the path after `-` must be absolute), and cannot contain a NUL character. Paths containing whitespace are not supported because the parser splits the value by whitespace. Variable names in each file must begin with an ASCII letter or `_` and contain only ASCII letters, digits, or `_`. A line that has no `=` separator is malformed. Any invalid assignment, invalid variable name, or NUL byte in a value rejects the environment file.
- **Implementation status:** **Implemented.** Buginit reads and parses each file before spawning the child process. The variables become available to the spawned process and can be used by explicitly invoked shells or other programs that read environment variables.

  Environment files are processed in declaration order: items on a repeated or shared `EnvironmentFile` line are kept in order, and later files override earlier files for duplicate names. Environment-file settings are applied after `Environment=` assignments, so file values override `Environment` values for the same variable:

  ```ini
  [Service]
  Environment=PORT=8080
  EnvironmentFile=/etc/buginit/application.env
  ```

  Prefix a path with `-` to make that file optional:

  ```ini
  [Service]
  EnvironmentFile=-/etc/buginit/application.env
  ```

  A missing, permission-denied, or directory optional file (`NotFound`, `PermissionDenied`, or `IsADirectory`) is ignored, so it does not prevent service startup. Other read errors (such as non-UTF-8 contents) and invalid contents in an optional file (including malformed assignments, invalid variable names, and NUL bytes) still produce an error and prevent the service from starting. Missing or unreadable required files always prevent the service from starting.

  **Syntax limitations:** `EnvironmentFile` uses Buginit's simple `KEY=VALUE` format and is not a shell script. Shell variable expansion, command substitution, line continuation, and escape sequences inside quoted values are not supported. To expand a variable in a command, explicitly start a shell:

  ```ini
  ExecStart=/bin/busybox sh -c 'echo "Secret: $SECRET"'
  ```

### `[Service] Restart`

- **Section:** `[Service]`
- **Purpose:** Selects when the service is restarted after its process exits.
- **Format:** `no`, `always` or `on-failure`, case-insensitively.
  - **`no`:** The service is never automatically restarted.
  - **`always`:** The service is restarted after every exit, successful or not.
  - **`on-failure`:** The service is restarted only after an unsuccessful exit.

  An exit is successful only if the process exits with code 0. A non-zero exit code or termination by any signal is unsuccessful.

- **Default:** `no`. Omitting `Restart` is the same as `Restart=no`.
- **Validation:** Any other value is rejected. It may be specified only once. `RestartSec` and `RestartLimit` are rejected unless `Restart` is `always` or `on-failure`.
- **Implementation status:** **Implemented.** A service that is not restarted stays `Exited`, even after an unsuccessful exit, unless `RestartLimit` or the [start limit](#service-startlimitinterval-and-startlimitburst) prevents a restart. Before a restart, Buginit kills what the previous run has left behind (see [Process cleanup](#process-cleanup)). `Restart` reacts only to process exits: if the process cannot be spawned, at the initial start or during a restart, the service becomes `Failed` and is not retried.

### `[Service] RestartSec`

- **Section:** `[Service]`
- **Purpose:** Specifies the delay before each automatic restart.
- **Format:** A finite, non-negative decimal number followed optionally by a unit. Supported units are:

  - No suffix or `s`, `sec`, `seconds`: seconds
  - `ms`, `milliseconds`: milliseconds
  - `m`, `min`, `minutes`: minutes
  - `h`, `hours`: hours

  Units are case-insensitive. Only one number with one unit is allowed, so `1min 30s` is rejected.

  Examples: `5`, `5s`, `250ms`, `1.5min`, `2h`.

- **Default:** The service is restarted immediately. `RestartSec=0` has the same effect. Set a delay or a [start limit](#service-startlimitinterval-and-startlimitburst) if the service may exit right after its start. Otherwise it can be restarted more than a thousand times per second, which takes a lot of CPU time and can use up the memory of the whole system, so that the kernel panics. It can also cause more [messages](#console-messages) than the console can print, so that some are lost.
- **Validation:** Negative, empty, non-numeric, infinite/non-finite, and unknown-unit values are rejected, as are values too large for a restart time to be calculated (about 292 billion years). It may be specified only once and requires `Restart=always` or `Restart=on-failure`.
- **Implementation status:** **Implemented.** The delay starts when Buginit handles the process exit, after the [process cleanup](#process-cleanup), and is the same for every restart. It does not apply to the initial start. The service is `Restarting` during the delay. The delay does not block Buginit: other services keep starting, exiting and restarting, including services ordered `After` the delayed one.

  This service is restarted two seconds after each exit:

  ```ini
  [Service]
  ExecStart=/usr/bin/worker
  Restart=always
  RestartSec=2s
  ```

### `[Service] RestartLimit`

- **Section:** `[Service]`
- **Purpose:** Limits consecutive automatic restarts after unsuccessful exits.
- **Format:** An unsigned 32-bit integer, for example `3` or `0`.
- **Default:** No limit.
- **Validation:** It must parse as a Rust `u32`. It may be specified only once and requires `Restart=always` or `Restart=on-failure`. Zero is valid and permits no restart after an unsuccessful exit.
- **Implementation status:** **Implemented.**

  - The initial start is not counted. Only restarts after unsuccessful exits are counted, so with `Restart=always` a restart after a successful exit does not use up the limit. A [start limit](#service-startlimitinterval-and-startlimitburst) counts these starts as well.
  - A successful exit resets the count to zero. Nothing else does: there is no time window, so running for a long time before the next unsuccessful exit does not reset it.
  - An unsuccessful exit after the limit has been used up makes the service `Failed`. It is not restarted again, and its `OnFailure` targets are started.

  With the following configuration, a service that always exits unsuccessfully runs four times: the initial start and three restarts. The fourth unsuccessful exit makes it `Failed`.

  ```ini
  [Service]
  ExecStart=/usr/bin/worker
  Restart=on-failure
  RestartLimit=3
  ```

### `[Service] StartLimitInterval` and `StartLimitBurst`

- **Section:** `[Service]`
- **Purpose:** Together, they are the start limit of the service: at most `StartLimitBurst` start attempts are allowed within any period of `StartLimitInterval`. This also ends a restart loop in which every run exits successfully. `RestartLimit` does not count such restarts.
- **Format:** `StartLimitInterval` is a duration in the format of [`RestartSec`](#service-restartsec). `StartLimitBurst` is an integer from 1 to 65535.
- **Default:** No limit.
- **Validation:** Both must be specified and greater than zero, or both be omitted. Each may be specified only once. They do not require `Restart`, but have no effect without it, because the service is then started only once.
- **Implementation status:** **Implemented.**

  - Every attempt to start the service counts: the initial start and all automatic restarts, whether or not the process can be spawned, and however it exits. A successful exit does not reset the count. Every service has its own count.
  - An attempt counts until `StartLimitInterval` has passed since it was made. The time is measured with a monotonic clock, so changes of the system time have no effect.
  - If `StartLimitBurst` attempts still count when a restart is due, the restart is rejected. The service becomes `Failed`, even if its last exit was successful, and its `OnFailure` targets are started.
  - The end of the interval does not start or change anything by itself. For a service that is running or waiting for its restart, it only means that older attempts no longer count at the next restart. A service that is already `Failed` is not started again before the next boot.
  - `RestartSec` is not affected: the start limit is checked when the delay is over. If `RestartSec` multiplied by `StartLimitBurst` is at least `StartLimitInterval`, no restart is ever rejected.
  - `RestartLimit` is not affected either. It has its own count and is checked first, when the process exits. The limit that is exceeded first makes the service `Failed`.

  With the following configuration, a service that always exits right after its start runs five times, the initial start and four restarts, and then becomes `Failed`. If every run lasts at least 12 seconds, the service is restarted every time.

  ```ini
  [Service]
  ExecStart=/usr/bin/worker
  Restart=always
  StartLimitInterval=1min
  StartLimitBurst=5
  ```

## Process cleanup

The process started from `ExecStart` is the main process of the service. When it exits, successfully or not, Buginit kills everything that is left in the process group of the service. This also applies to services without `Restart`, cannot be configured, and approximates systemd's default `KillMode=control-group`:

- Every run of a service gets its own session and process group. The processes it starts belong to the same group, unless they leave it. A service that signals its whole group, for example with `kill 0`, does not reach other services.
- Buginit sends `SIGKILL` to the group. Processes cannot catch this signal, so they have no chance to finish their work. If they need one, the main process has to stop them and wait for them before it exits.
- Buginit handles the exit only when these processes are gone. The service is not restarted before that, and it neither becomes `Failed` nor starts its `OnFailure` targets. Usually this takes only a moment. A process that is blocked in the kernel, for example by an unreachable network file system, can take longer, and delays its own service until then. Other services are not affected.

A program that moves itself to the background therefore ends its service. Use its foreground option instead. Do not put `setsid` in front of the program in `ExecStart` either: it would run the program in the background, and the service has a session of its own anyway.

Processes that have moved to another session or process group before the main process exits are not killed, and can still be running when the service is restarted. Examples are programs started with `setsid` and background jobs of a shell with job control (`set -m`). If such a process has children in the group of the service, these are killed, but Buginit does not wait until they are gone. Do not rely on this to keep a daemon running: many daemons leave the group only after their first process has exited, and may be killed before that.

The session has two more effects:

- If a service opens a terminal such as `/dev/ttyS0` for reading, this usually becomes the controlling terminal of its session. When the main process exits, the kernel hangs up the terminal, and other services that have it open get errors until they open it again. This does not affect `/dev/console`.
- If the kernel groups processes by session for scheduling (`/proc/sys/kernel/sched_autogroup_enabled` is `1`), `nice` in `ExecStart` has no effect on how the CPU is shared with other services.

## Console messages

Buginit prints on the console when services start, exit or fail, and why. Services write to the console themselves, so the following applies only to the messages of Buginit:

- Buginit never waits for the console. If the console is slow or stopped, for example with `Ctrl+S`, services are still started, restarted and cleaned up. A service that writes to a stopped console can be blocked by it, however.
- Messages that cannot be printed yet are kept, at least the newest 4096. If older ones have to be dropped, `Buginit console error: messages lost: N` is printed in their place.
- If the console cannot be opened or written to, Buginit keeps trying until it can print the message.
- If the kernel starts Buginit without a usable console, services run as usual. The messages are printed once `/dev/console` is available. However, if `/dev/null` already exists when Buginit starts, the messages go there and never appear.
- If the system has no resources left to start the part of Buginit that prints messages, `Buginit console error: no messages will follow` is printed with the reason, if the console accepts it at once. Services run as usual, but without any messages.

The message `Orphaned processes reaped: N` counts ended processes that Buginit has reaped, that is, removed from the process table, although they were not the main process of a service. Their own parent has ended before them. This includes processes killed in the [process cleanup](#process-cleanup). It is printed at most once a minute.

## Runtime configuration example

The following configuration applies a working directory, direct environment assignments, an environment file, and a shell command to a service:

```ini
[Service]
WorkingDirectory=/var/lib/application
Environment=PORT=8080
EnvironmentFile=/etc/buginit/application.env
ExecStart=/bin/busybox sh -c 'echo "Application started with secret: $SECRET"'
```

With `/etc/buginit/application.env` containing:

```bash
SECRET=my-super-secret
PORT=8080
```

Buginit starts the process in `/var/lib/application`, adds `PORT=8080`, loads `SECRET` and `PORT` from the file, and then runs the BusyBox shell command. The environment-file value for `PORT` would override the direct `Environment=PORT=8080` assignment if it were different.

## Complete example

The following file, if named `example.service`, demonstrates all attributes that can currently be parsed:

```ini
[Unit]
Requires=database cache
Wants=network
After=database cache
Before=logger
OnFailure=notify clean-up

[Service]
Type=notify
ExecStart=/usr/bin/example --verbose --port "8080"
WorkingDirectory=/var/lib/example
Environment=MODE=production
Environment=LOG_LEVEL=debug
EnvironmentFile=/etc/example/environment /etc/example/local
Restart=on-failure
RestartSec=5s
RestartLimit=3
StartLimitInterval=1min
StartLimitBurst=3
```

`Description` is intentionally omitted because Buginit rejects it.

### Example section explanation

- `Requires=database cache` declares the service's mandatory dependencies. The runtime starts both named services first and marks this service `Failed` if either does not reach `Ready`.
- `Wants=network` attempts to start `network` before this service. `network` is optional: if it is missing, fails to spawn, or uses unsupported `notify` startup, this service can still become `Ready`. If `network` has its own `Requires`, those dependencies must reach `Ready` before `network` starts.
- `After=database cache` and `Before=logger` participate in the startup graph's topological ordering. They do not make `database`, `cache`, or `logger` mandatory dependencies of this service unless those names are also listed in `Requires`. All three must still be loaded, or this service is marked `Failed`.
- `OnFailure=notify clean-up` starts both services once this service is `Failed`. `notify` here is a service name, unrelated to `Type=notify`.
- `Type=notify` is accepted and stored, but runtime startup rejects it as unsupported and does not spawn it. As written, this service therefore becomes `Failed` during startup and its `OnFailure` targets are started. The restart settings and the start limit would take effect only with `Type=simple`.
- `ExecStart` invokes `/usr/bin/example` with `--verbose`, `--port`, and `8080` as arguments. The quoted `8080` remains a single argument.
- `WorkingDirectory` is applied to the child process. The environment settings are accepted and stored; `Environment` is applied to the child, while `EnvironmentFile` is loaded before spawn.
- `Restart=on-failure`, `RestartSec=5s`, and `RestartLimit=3` would, with `Type=simple`, restart the service five seconds after an unsuccessful exit, at most three times in a row. The next unsuccessful exit would make it `Failed`.
- `StartLimitInterval=1min` and `StartLimitBurst=3` would allow only three starts within a minute, including the initial one. If every run failed right after its start, the third restart would therefore be rejected, and the service would become `Failed`.

## Configuration loading

The default configuration directory is `/etc/buginit/`. The loader:

1. reads only the immediate entries in that directory;
2. ignores directories and symlinks;
3. considers only regular files whose exact extension is `.service`;
4. sorts matching paths lexically; and
5. reads and parses each file in that order.

Discovery is not recursive. A nested `.service` file is not loaded. If the directory does not exist or cannot be read, or an entry cannot be inspected, the loader returns an I/O error. Buginit then reports the error and stays running without starting any services.

The service name is the filename stem: `database.service` produces the name `database`. The stem cannot be empty. If several files produce the same service name, all of them are reported and excluded, and the other services are still loaded.

A file that cannot be read as UTF-8 text produces an I/O error. A syntactic or semantic error in a file produces a configuration parse or validation error that includes the file path and relevant location or detail. The loader excludes the bad file and preserves valid service files in the partial report. This also means a contradictory `After`/`Before` declaration rejects only that service while valid services remain available to start.

## Implementation status summary

| Attribute | Current status |
|---|---|
| `[Unit] Requires` | **Implemented** — parsed, validated, and used to start dependencies and gate dependents on `Ready`. |
| `[Unit] Wants` | **Implemented** — existing wanted services are recursively attempted before the dependent, their own mandatory dependencies are enforced, and missing, failed, or unsupported wanted services do not block the dependent. Optional cycles are deferred and retried. |
| `[Unit] After` | **Implemented** — parsed, validated, and converted into startup graph ordering edges. |
| `[Unit] Before` | **Implemented** — parsed, validated, and converted into startup graph ordering edges. |
| `[Unit] OnFailure` | **Implemented** — targets wait for the service's final `Failed` state unless `Requires` or `Wants` pulls them into normal startup. |
| `[Service] Type` | **Partially implemented** — `simple` reaches `Ready`; `notify` is rejected as unsupported. |
| `[Service] ExecStart` | **Implemented** — executable and arguments are parsed and passed to `Command`. |
| `[Service] WorkingDirectory` | **Implemented** — applied with `Command::current_dir`; missing or invalid directories make spawn fail. |
| `[Service] Environment` | **Implemented** — added to the child environment. |
| `[Service] EnvironmentFile` | **Implemented** — files are read, later files override earlier files, and file settings override `Environment=` assignments. |
| `[Service] Restart` | **Implemented** — `no` (default), `always` and `on-failure`. |
| `[Service] RestartSec` | **Implemented** — delays restarts without blocking other services. |
| `[Service] RestartLimit` | **Implemented** — limits consecutive restarts after unsuccessful exits; exhausting it makes the service `Failed`. |
| `[Service] StartLimitInterval` | **Implemented** — the time for which each start attempt counts towards `StartLimitBurst`. |
| `[Service] StartLimitBurst` | **Implemented** — limits all start attempts within `StartLimitInterval`; a rejected restart makes the service `Failed`. |

### Intentional future functionality

The current implementation intentionally leaves `notify` readiness semantics for future work.
