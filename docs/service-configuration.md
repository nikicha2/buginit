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
| `OnFailure` | Declares services to activate when this service fails. |

### `[Service]`

| Attribute | Purpose |
|---|---|
| `Type` | Defines the service startup type. |
| `ExecStart` | Specifies the executable and its arguments. |
| `WorkingDirectory` | Sets the working directory for the service process. |
| `Environment` | Defines environment variables passed to the service. |
| `EnvironmentFile` | Specifies files from which environment variables should be loaded. |
| `Restart` | Defines the conditions under which Buginit should restart a service. |
| `RestartSec` | Defines the delay before restarting a service. |
| `RestartLimit` | Defines the maximum number of restart attempts. |

## Attribute reference

### `[Unit] Requires`

- **Section:** `[Unit]`
- **Purpose:** Declares services that are required for this service to start. A service with a `Requires` dependency starts only if all its required services start successfully and become ready.
- **Format:** One or more whitespace-separated service names, for example `Requires=database cache`.
- **Default:** No required services.
- **Validation:** Duplicate service names within the list and references to the service itself are rejected. References to other services are not checked during configuration parsing; they are resolved when building the startup graph.
- **Implementation status:** **Implemented.** The parser and validator handle this attribute, the startup coordinator recursively starts required services first, and the dependent is marked `Failed` if any required service fails or does not reach `Ready`. Shared required services are started once. A cycle made entirely of mandatory `Requires` relationships is detected and reported as a dependency cycle. A cycle that includes `Wants` is not treated as a mandatory dependency cycle; traversal defers that optional branch and retries it after the optional relationship has been broken by normal startup.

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
  - A cycle containing only mandatory `Requires` relationships is still detected and both (or all) participating services are marked `Failed`. `After`/`Before` ordering cycles are separate ordering-cycle failures handled by the graph and are not converted into `Wants` failures.
  - Ordering constraints do not turn a wanted service into a mandatory dependency. A service listed in `After` or `Before` is an ordering predecessor/successor, not a required dependency, and does not gate readiness unless it is also named in `Requires`.

### `[Unit] After`

- **Section:** `[Unit]`
- **Purpose:** Specifies services that should be started before this service.
- **Format:** One or more whitespace-separated service names.
- **Default:** No ordering dependencies.
- **Validation:** The value cannot be empty. Names must be unique within `After`, and a service cannot list itself. The same referenced service cannot be listed in both `After` and `Before` on one service.
- **Implementation status:** **Implemented.** `After` creates a directed ordering edge from the referenced service to this service. The startup graph produces a deterministic topological order that places the referenced services before this service.

### `[Unit] Before`

- **Section:** `[Unit]`
- **Purpose:** Describes services that this service should start before.
- **Format:** One or more whitespace-separated service names.
- **Default:** No ordering dependencies.
- **Validation:** The value cannot be empty. Names must be unique within `Before`, and a service cannot list itself. The same referenced service cannot be listed in both `After` and `Before` on one service.
- **Implementation status:** **Implemented.** `Before` creates a directed ordering edge from this service to each referenced service. The startup graph produces a topological startup order that obeys these edges. Genuine ordering cycles are detected; their cycle members are excluded from the remaining startup order and marked `Failed`, while independent services can still start.

### `[Unit] OnFailure`

- **Section:** `[Unit]`
- **Purpose:** Names services that are started when this service reaches its final `Failed` state.
- **Format:** One or more whitespace-separated service names.
- **Default:** No failure actions.
- **Validation:** The value cannot be empty. Names must be unique within `OnFailure`, and a service cannot list itself. The parser does not verify that a referenced service exists.
- **Implementation status:** **Implemented.**

  - A service named in `OnFailure` is not started during normal boot. It waits until a service naming it is `Failed`.
  - It does start during normal boot if an active service pulls it in through `Requires` or `Wants`. `After` and `Before` only order services and do not activate it. A service that is itself still waiting for a failure does not pull anything in.
  - A service is `Failed` when it cannot be spawned, when its `RestartLimit` is exhausted, or when startup rejects it. An unsuccessful exit that is followed by a restart is not a final failure. An unsuccessful exit without a restart policy leaves the service `Exited`, not `Failed`, so it does not trigger `OnFailure`.
  - The target's own `Requires`, `Wants` and ordering are respected. A target that has already been started is not started again.
  - Targets are attempted independently. If one fails to start, the error is reported and the others are still attempted.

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
- **Implementation status:** **Implemented.** The executable and argument vector are passed to the process starter, which uses `Command::new(...).args(...)` to spawn the process.

### `[Service] WorkingDirectory`

- **Section:** `[Service]`
- **Purpose:** Records the directory in which the service process should run.
- **Format:** One path string, such as `WorkingDirectory=/var/lib/example`.
- **Default:** No working directory. It is `None` in the stored configuration.
- **Validation:** It may be specified only once. The value cannot be empty or contain a NUL character.
- **Implementation status:** **Parsed and stored, runtime behavior not implemented.** The process starter does not call `current_dir` or otherwise apply this setting.

### `[Service] Environment`

- **Section:** `[Service]`
- **Purpose:** Adds environment variable assignments for the service.
- **Format:** Repeat the attribute once per variable:

  ```ini
  Environment=MODE=production
  Environment=LOG_LEVEL=debug
  ```

  Each entry must use `NAME=value`. The value may contain additional `=` characters, as in `URL=a=b=c`. Multiple entries are kept in declaration order.

- **Default:** No extra environment entries.
- **Validation:** An entry cannot be empty or lack `=`. The variable name must begin with an ASCII letter or `_` and contain only ASCII letters, digits, or `_`. These entries do not support shell expansion.
- **Implementation status:** **Parsed and validated, runtime behavior not implemented.** The process starter does not add these assignments to the child process environment.

### `[Service] EnvironmentFile`

- **Section:** `[Service]`
- **Purpose:** Records files from which environment variables should be loaded.
- **Format:** One or more whitespace-separated path strings, for example `EnvironmentFile=/etc/example/environment /etc/example/local`. It may also be repeated on multiple lines.
- **Default:** No environment files.
- **Validation:** The whole attribute value cannot be empty. Every path item must be non-empty and cannot contain a NUL character. Paths containing spaces are not supported because the parser splits items by whitespace.
- **Implementation status:** **Parsed and stored, runtime behavior not implemented.** Buginit does not read these files or add their values to the process environment.

### `[Service] Restart`

- **Section:** `[Service]`
- **Purpose:** Selects when the service is restarted after its process exits.
- **Format:** `no`, `always` or `on-failure`, case-insensitively. `on-failure` restarts the service unless it exits with code 0.
- **Default:** `no`. The service is not automatically restarted.
- **Validation:** Any other value is rejected. It may be specified only once. `RestartSec` and `RestartLimit` are rejected unless `Restart` is `always` or `on-failure`.
- **Implementation status:** **Implemented.**

### `[Service] RestartSec`

- **Section:** `[Service]`
- **Purpose:** Specifies the delay before each automatic restart.
- **Format:** A finite, non-negative decimal number followed optionally by a unit. Supported units are:

  - No suffix or `s`, `sec`, `seconds`: seconds
  - `ms`, `milliseconds`: milliseconds
  - `m`, `min`, `minutes`: minutes
  - `h`, `hours`: hours

  Examples: `5`, `5s`, `250ms`, `1.5min`, `2h`.

- **Default:** The service is restarted immediately.
- **Validation:** Negative, empty, non-numeric, infinite/non-finite, and unknown-unit values are rejected. It may be specified only once and requires `Restart=always` or `Restart=on-failure`.
- **Implementation status:** **Implemented.** Other services keep starting and restarting during the delay.

### `[Service] RestartLimit`

- **Section:** `[Service]`
- **Purpose:** Limits consecutive automatic restarts after unsuccessful exits.
- **Format:** An unsigned 32-bit integer, for example `3` or `0`.
- **Default:** No limit.
- **Validation:** It must parse as a Rust `u32`. It may be specified only once and requires `Restart=always` or `Restart=on-failure`. Zero is valid and permits no restart after an unsuccessful exit.
- **Implementation status:** **Implemented.** The initial start is not counted, and a successful exit resets the count. An unsuccessful exit after the limit has been used up makes the service `Failed`.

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
```

`Description` is intentionally omitted because Buginit rejects it.

### Example section explanation

- `Requires=database cache` declares the service's mandatory dependencies. The runtime starts both named services first and marks this service `Failed` if either does not reach `Ready`.
- `Wants=network` attempts to start `network` before this service. `network` is optional: if it is missing, fails to spawn, or uses unsupported `notify` startup, this service can still become `Ready`. If `network` has its own `Requires`, those dependencies must reach `Ready` before `network` starts.
- `After=database cache` and `Before=logger` participate in the startup graph's topological ordering. They do not make `database`, `cache`, or `logger` mandatory dependencies of this service unless those names are also listed in `Requires`.
- `OnFailure=notify clean-up` starts both services once this service is `Failed`.
- `Type=notify` is accepted and stored, but runtime startup rejects it as unsupported and does not spawn it.
- `ExecStart` invokes `/usr/bin/example` with `--verbose`, `--port`, and `8080` as arguments. The quoted `8080` remains a single argument.
- `WorkingDirectory` and the environment settings are accepted and stored, but the process starter does not apply them yet.
- `EnvironmentFile` stores `/etc/example/environment` and `/etc/example/local`; the files are not loaded yet.
- `Restart=on-failure`, `RestartSec=5s`, and `RestartLimit=3` restart the service five seconds after an unsuccessful exit, at most three times in a row.

## Configuration loading

The default configuration directory is `/etc/buginit/`. The loader:

1. reads only the immediate entries in that directory;
2. ignores directories and symlinks;
3. considers only regular files whose exact extension is `.service`;
4. sorts matching paths lexically; and
5. reads and parses each file in that order.

Discovery is not recursive. A nested `.service` file is not loaded. If the directory does not exist, the loader returns an empty service list. Other directory-read or entry-inspection failures return an I/O error.

The service name is the filename stem: `database.service` produces the name `database`. The stem cannot be empty. Duplicate service names reject startup initialization, after configurations have been loaded.

A file that cannot be read as UTF-8 text produces an I/O error. A syntactic or semantic error in a file produces a configuration parse or validation error that includes the file path and relevant location or detail. The loader excludes the bad file and preserves valid service files in the partial report. This also means a contradictory `After`/`Before` declaration rejects only that service while valid services remain available to start.

## Implementation status summary

| Attribute | Current status |
|---|---|
| `[Unit] Requires` | **Implemented** — parsed, validated, and used to start dependencies and gate dependents on `Ready`. |
| `[Unit] Wants` | **Implemented** — existing wanted services are recursively attempted before the dependent, their own mandatory dependencies are enforced, and missing, failed, or unsupported wanted services do not block the dependent. Optional cycles are deferred and retried. |
| `[Unit] After` | **Implemented** — parsed, validated, and converted into startup graph ordering edges. |
| `[Unit] Before` | **Implemented** — parsed, validated, and converted into startup graph ordering edges. |
| `[Unit] OnFailure` | **Implemented** — targets wait for the final failure unless `Requires` or `Wants` pulls them into normal startup. |
| `[Service] Type` | **Partially implemented** — `simple` reaches `Ready`; `notify` is rejected as unsupported. |
| `[Service] ExecStart` | **Implemented** — executable and arguments are parsed and passed to `Command`. |
| `[Service] WorkingDirectory` | **Parsed and stored, runtime behavior not implemented** — not applied to the child process. |
| `[Service] Environment` | **Parsed and validated, runtime behavior not implemented** — not added to the child environment. |
| `[Service] EnvironmentFile` | **Parsed and stored, runtime behavior not implemented** — files are not read. |
| `[Service] Restart` | **Implemented** — `no`, `always` and `on-failure`. |
| `[Service] RestartSec` | **Implemented** — delays restarts without blocking other services. |
| `[Service] RestartLimit` | **Implemented** — limits consecutive restarts after unsuccessful exits. |

### Intentional future functionality

The current implementation intentionally leaves these behaviors for future work:

- `notify` readiness semantics;
- applying `WorkingDirectory`, `Environment`, and `EnvironmentFile` to child processes; and
- a restart time window.
