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
- **Purpose:** Records services that should be activated if this service fails.
- **Format:** One or more whitespace-separated service names.
- **Default:** No failure actions.
- **Validation:** The value cannot be empty. Names must be unique within `OnFailure`, and a service cannot list itself. The parser does not verify that a referenced service exists.
- **Implementation status:** **Parsed and stored, runtime behavior not implemented.** Child exits and process failures are recorded, but Buginit does not start `OnFailure` services.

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
- **Purpose:** Selects the stored restart policy.
- **Format:** `always` or `on-failure`, case-insensitively.
- **Default:** No restart policy. A service is not automatically restarted.
- **Validation:** Any other value is rejected. It may be specified only once. `RestartSec` and `RestartLimit` cannot be present unless `Restart` is also present.
- **Implementation status:** **Parsed and validated, runtime behavior not implemented.** Child exits are recorded, but the process starter and event loop do not restart services.

### `[Service] RestartSec`

- **Section:** `[Service]`
- **Purpose:** Specifies the stored delay between restart attempts.
- **Format:** A finite, non-negative decimal number followed optionally by a unit. Supported units are:

  - No suffix or `s`, `sec`, `seconds`: seconds
  - `ms`, `milliseconds`: milliseconds
  - `m`, `min`, `minutes`: minutes
  - `h`, `hours`: hours

  Examples: `5`, `5s`, `250ms`, `1.5min`, `2h`.

- **Default:** No delay is stored when omitted.
- **Validation:** Negative, empty, non-numeric, infinite/non-finite, and unknown-unit values are rejected. It may be specified only once and requires `Restart`.
- **Implementation status:** **Parsed and validated, runtime behavior not implemented.** Buginit does not wait before restarting or use this value in supervision.

### `[Service] RestartLimit`

- **Section:** `[Service]`
- **Purpose:** Stores the maximum number of restart attempts.
- **Format:** An unsigned 32-bit integer, for example `3` or `0`.
- **Default:** No restart limit is stored when omitted. No runtime behavior is implemented regardless of this setting.
- **Validation:** It must parse as a Rust `u32`. It may be specified only once and requires `Restart`. Zero is valid and represents zero permitted restart attempts. Runtime enforcement is not yet implemented; the source's validation tests currently confirm only that the field is accepted with a valid policy and that it is rejected in the absence of one. There is no implemented interpretation of `0` or other numeric values.
- **Implementation status:** **Parsed and validated, runtime behavior not implemented.** Buginit does not track or enforce restart counts.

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
```

`Description` is intentionally omitted because Buginit rejects it.

### Example section explanation

- `Requires=database cache` declares the service's mandatory dependencies. The runtime starts both named services first and marks this service `Failed` if either does not reach `Ready`.
- `Wants=network` attempts to start `network` before this service. `network` is optional: if it is missing, fails to spawn, or uses unsupported `notify` startup, this service can still become `Ready`. If `network` has its own `Requires`, those dependencies must reach `Ready` before `network` starts.
- `After=database cache` and `Before=logger` participate in the startup graph's topological ordering. They do not make `database`, `cache`, or `logger` mandatory dependencies of this service unless those names are also listed in `Requires`.
- `OnFailure=notify clean-up` is stored and validated, but its runtime activation behavior is not implemented.
- `Type=notify` is accepted and stored, but runtime startup rejects it as unsupported and does not spawn it.
- `ExecStart` invokes `/usr/bin/example` with `--verbose`, `--port`, and `8080` as arguments. The quoted `8080` remains a single argument.
- `WorkingDirectory` is applied to the child process. The environment settings are accepted and stored; `Environment` is applied to the child, while `EnvironmentFile` is loaded before spawn.
- `Restart=on-failure`, `RestartSec=5s`, and `RestartLimit=3` are parsed and validated, but Buginit does not currently restart processes or delay or count restarts.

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
| `[Unit] OnFailure` | **Parsed and stored, runtime behavior not implemented** — no failure activation effect. |
| `[Service] Type` | **Partially implemented** — `simple` reaches `Ready`; `notify` is rejected as unsupported. |
| `[Service] ExecStart` | **Implemented** — executable and arguments are parsed and passed to `Command`. |
| `[Service] WorkingDirectory` | **Implemented** — applied with `Command::current_dir`; missing or invalid directories make spawn fail. |
| `[Service] Environment` | **Implemented** — added to the child environment. |
| `[Service] EnvironmentFile` | **Implemented** — files are read, later files override earlier files, and file settings override `Environment=` assignments. |
| `[Service] Restart` | **Parsed and validated, runtime behavior not implemented** — no automatic restart. |
| `[Service] RestartSec` | **Parsed and validated, runtime behavior not implemented** — no restart delay. |
| `[Service] RestartLimit` | **Parsed and validated, runtime behavior not implemented** — no restart count enforcement. |

### Intentional future functionality

The current implementation intentionally leaves these behaviors for future work:

- `OnFailure` activation;
- `notify` readiness semantics;
- interpreting `Restart`, `RestartSec`, and `RestartLimit` to perform supervised restarts; and
- enforcing a meaningful restart count limit or restart time window.
