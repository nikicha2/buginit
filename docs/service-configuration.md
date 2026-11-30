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
- **Purpose:** Declares services that are required for this service to start. A service with a `Requires` dependency should only start if all its required services start successfully and become ready.
- **Format:** One or more whitespace-separated service names, for example `Requires=database cache`.
- **Default:** No required services.
- **Validation:** Duplicate service names within the list and references to the service itself are rejected. References to other services are not checked during configuration parsing; they are resolved when building the startup graph.
- **Implementation status:** **Partially implemented.** The configuration parser and validator handle this attribute. Runtime dependency handling is not yet fully implemented. The runtime distinguishes `Starting` and `Ready` states, but the existing starter does not yet transition successfully spawned services to `Ready`.

### `[Unit] Wants`

- **Section:** `[Unit]`
- **Purpose:** Declares optional services that Buginit should attempt to start alongside this service. Unlike `Requires`, failure to start a wanted service must not prevent this service from starting.
- **Format:** One or more whitespace-separated service names.
- **Default:** No wanted services.
- **Validation:** The value cannot be empty. Names must be unique within `Wants`, and a service cannot list itself.
- **Implementation status:** **Parsed and stored, runtime behavior not implemented.** `Wants` is not consulted by the startup loop.

### `[Unit] After`

- **Section:** `[Unit]`
- **Purpose:** Specifies services whose startup attempt must be resolved before this service can start. The referenced service does not necessarily need to start successfully.
- **Format:** One or more whitespace-separated service names.
- **Default:** No ordering dependencies.
- **Validation:** The value cannot be empty. Names must be unique within `After`, and a service cannot list itself.
- **Implementation status:** **Partially implemented.** The runtime waits until every named `After` dependency exists and is no longer pending. It does not distinguish every possible final state; a dependency that starts or exits later satisfies this particular check. Missing dependencies keep the service waiting until it is eventually classified as unresolved. The startup loop can start services when their dependencies become ready even when a cyclic relationship exists outside this set.

### `[Unit] Before`

- **Section:** `[Unit]`
- **Purpose:** Describes services that this service should start before.
- **Format:** One or more whitespace-separated service names.
- **Default:** No ordering dependencies.
- **Validation:** The value cannot be empty. Names must be unique within `Before`, and a service cannot list itself.
- **Implementation status:** **Parsed and stored, runtime behavior not implemented.** `Before` does not affect startup ordering.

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
- **Implementation status:** **Partially implemented.** Both values are parsed and stored, but the runtime currently treats them identically. Successfully spawned processes enter `Starting`; `Ready` exists as a separate state, but no startup type currently causes a transition to it. The notification mechanism required by `notify` is not implemented.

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

## Complete example

The following file, if named `example.service`, uses every currently supported attribute:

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

- `Requires=database cache` declares the service's mandatory dependencies. The runtime waits for both named services to reach `Ready`.
- `Wants=network` is currently stored only; it does not start or gate `network` at runtime.
- `After=database cache` gives the runtime ordering dependencies. It waits for both named services to leave `Pending`.
- `Before=logger` and `OnFailure=notify clean-up` are stored and validated, but their runtime behaviors are not implemented.
- `Type=notify` is accepted and stored, while runtime startup currently has no notification behavior.
- `ExecStart` invokes `/usr/bin/example` with `--verbose`, `--port`, and `8080` as arguments. The quoted `8080` remains a single argument.
- `WorkingDirectory` and the environment settings are accepted and stored, but the process starter does not apply them yet.
- `EnvironmentFile` stores `/etc/example/environment` and `/etc/example/local`; the files are not loaded yet.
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

A file that cannot be read as UTF-8 text produces an I/O error. A syntactic or semantic error in a file produces a configuration parse or validation error that includes the file path and relevant location or detail. The loader does not skip a bad file and continue loading the remaining files.

## Implementation status summary

| Attribute | Current status |
|---|---|
| `[Unit] Requires` | **Partially implemented** — parsed, validated, and used to gate startup and detect required-service failure. |
| `[Unit] Wants` | **Parsed and stored, runtime behavior not implemented** — no startup effect. |
| `[Unit] After` | **Partially implemented** — parsed, validated, and used as a startup-ready check. |
| `[Unit] Before` | **Parsed and stored, runtime behavior not implemented** — no startup-order effect. |
| `[Unit] OnFailure` | **Parsed and stored, runtime behavior not implemented** — no failure activation effect. |
| `[Service] Type` | **Parsed and stored, runtime behavior not implemented** — only `simple` and `notify` are accepted. |
| `[Service] ExecStart` | **Implemented** — executable and arguments are parsed and passed to `Command`. |
| `[Service] WorkingDirectory` | **Parsed and stored, runtime behavior not implemented** — not applied to the child process. |
| `[Service] Environment` | **Parsed and validated, runtime behavior not implemented** — not added to the child environment. |
| `[Service] EnvironmentFile` | **Parsed and stored, runtime behavior not implemented** — files are not read. |
| `[Service] Restart` | **Parsed and validated, runtime behavior not implemented** — no automatic restart. |
| `[Service] RestartSec` | **Parsed and validated, runtime behavior not implemented** — no restart delay. |
| `[Service] RestartLimit` | **Parsed and validated, runtime behavior not implemented** — no restart count enforcement. |

### Intentional future functionality

The current implementation intentionally leaves these behaviors for future work:

- `Wants` and `Before` dependency relationships;
- `OnFailure` activation;
- `notify` readiness semantics;
- applying `WorkingDirectory`, `Environment`, and `EnvironmentFile` to child processes;
- interpreting `Restart`, `RestartSec`, and `RestartLimit` to perform supervised restarts; and
- enforcing a meaningful restart count limit or restart time window.
