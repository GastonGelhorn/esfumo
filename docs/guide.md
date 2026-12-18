# Esfumo guide

[Overview](../README.md) · [Installation](#installation-and-updates) · [Agent workflows](#agent-workflows) · [Recipes](#recipes) · [Restricted sessions](#restricted-native-sessions) · [Verification](#trust-and-verification)

## Quick start

Run in a trusted project or set `-C /absolute/project`. Use a separate worktree for each writer.

```sh
esfumo context
esfumo prepare --check
esfumo plan
esfumo run -- php artisan test
esfumo up
esfumo metrics
esfumo run --json -- php -v
esfumo logs
esfumo down
```

- A standalone `run` provisions a temporary environment and releases it even on a nonzero exit. It skips web and background processes. With an existing session it inherits that session's environment.
- `up` returns the session ID, selected versions, forwarded ports and a loopback URL when a site is configured. The default check confirms that the supervisor reserved the loopback port and validated the nginx configuration. Set `web.health` for an application check.
- `status` lists sessions without renewing their lifetime. The memory field counts directly supervised per-session processes. Shared services and child workers are separate. `doctor` reports installations, free disk and the macOS pressure level.
- Use `--agent NAME` or `ESFUMO_AGENT` to distinguish terminals. Codex threads are detected automatically. The fallback is `local`. An explicit `--session ID` selects a session from another directory. The session must still belong to the calling agent. Use the same agent identity for commands and teardown. To recover after losing a client, use a previously chosen stable agent name or let the owner PID or idle deadline release the session. Sessions serialize commands per worktree. Retry `WORKSPACE_BUSY` or choose a separate worktree.
- Management commands emit versioned JSON on stdout and errors on stderr. `run` passes through stdout, stderr and the exit code. Use `run --json` for bounded, structured output. Arguments after `--` are passed literally.
- `esfumo schema` prints the recipe schema and pinned catalog. `inspect` and `plan` do not install packages or execute project code.
- Close a session with `down`. Idle sessions expire after 1,800 seconds. Change this with `--idle-timeout SECONDS`. Requests and tasks renew activity. Long tasks hold the session lock. Shared databases stop 60 seconds after the last client leaves. `gc` reclaims abandoned sessions and unused engines immediately.

## Agent workflows

The [Esfumo skill](../skills/esfumo/SKILL.md) guides agents through local tests, builds, lint and app checks. Copy `skills/esfumo` to `~/.codex/skills/esfumo` for Codex or its `SKILL.md` to `~/.claude/skills/esfumo/SKILL.md` for Claude Code. The agent chooses when to activate it. User instructions, required runners and project conventions take priority, including any server that already runs the site. There are no shell hooks.

- `esfumo context` summarizes the runtime, detected test, lint and build commands, missing dependency directories, session and configuration warnings. It does not execute project code, renew the session or check a URL. An existing session takes precedence over detection.
- `context` and `prepare` list possible `external_services` from local config, direct client dependencies and environment keys. Hints cover Elasticsearch, OpenSearch, Meilisearch, Typesense, Solr, Kafka and RabbitMQ. They reveal only names and never probe or launch services. Check the actual test configuration before starting a backend. The separate `managed_services` field in `context` lists configured services in the current recipe or session. Search connection errors can yield `SEARCH_UNAVAILABLE` and a JUnit `search_failures` count. Review remaining failures separately.
- `esfumo check /` performs a loopback GET against an existing session. It uses macOS curl, follows no redirects and returns status, media type, elapsed milliseconds and bytes downloaded. It discards the body. Responses outside the 200–399 range fail the command. The timeout is 15 seconds and the body limit is 32 MiB.
- `esfumo test [path ...]` runs local PHPUnit, Pest, pytest or Vitest under the native backend and reads JUnit XML. Explicit test files choose their runner by language. Use `--runner phpunit|pest|pytest|vitest` to select one explicitly. Install test dependencies first. The Python runner requires pytest inside the session environment. Run `up` before installing it there.
- `test` reports `status`, `exit_code` and the original `runner_exit_code` per runner. For PHPUnit output with only the missing coverage driver warning, exit 1 becomes `passed_with_warnings` (exit 0) with `COVERAGE_DRIVER_UNAVAILABLE`. This requires a complete matching JUnit report with at least one test, all passed, an exact warning recap, no truncation and empty stderr. Coverage was unavailable. Use `test --strict-coverage` for CI or whenever coverage is required. Esfumo keeps the original runner invocation and never retries.
- `test --failed` uses private failure selectors for this checkout and runner, including after a transient run. Test names can contain data. Use synthetic test inputs. Some runners filter by name, so similarly named tests can also run. A passing run clears the selectors. `test --changed` checks staged, unstaged and untracked paths relative to HEAD. It selects changed tests or matching nearby tests by language. Deleted or ambiguous changes trigger a full run for the relevant runners. The result names the selection and reports counts, up to ten failure groups, and the runner's exit code. The XML limit is 16 MiB. No coverage graph is inferred.
- `esfumo run --json --timeout 120 --max-output 8192 -- command arg` drains both output pipes and limits each captured stream. Defaults are 300 seconds and 32 KiB per stream. When `truncated` is true the CLI keeps complete lines from both ends, allocating about a third to the start. A line longer than its budget may disappear. For `php artisan test`, a recognized Collision recap in the final 4 KiB of stdout also yields numeric `tests` counts independent of the display limit. Missing counts mean no recognized recap. Check `exit_code` in every case. The command keeps its original exit even for coverage warnings. Failures include a diagnostic code, retry hint and suggestion based on the captured text. Exit codes 124 and 130 indicate timeout and cancellation respectively. Use `esfumo cancel` in another shell with the same project and agent identity. The CLI terminates the task's process group. Independently detached sessions can escape this group.

### Local usage

```sh
esfumo stats
esfumo stats --days 7 --last 5
esfumo -C /absolute/project stats --project
```

The report groups completed calls by client and command. `projects` counts distinct checkout paths. `--project` filters by the canonical directory, `--days` uses rolling 24-hour windows and `--last` adds up to 100 events, newest first. Totals cover all matching retained events. The Unix timestamp `at` is in seconds. A nonzero exit counts as a failure. Totals include `environment_failures`, `project_failures`, `unclassified_failures` and successful `passed_with_warnings` calls. Classification is a diagnostic hint. Older failures and ambiguous outcomes stay unclassified. Internal installs count once as preparation. The reported client is an environment hint, independent of session ownership. Set `ESFUMO_CLIENT=claude`, `codex` or `local` for wrappers without reliable client markers. A named owner without a known client appears as `custom`. A call alone cannot distinguish automatic skill selection from an explicit instruction.

The CLI records `up`, `run`, `test`, `check`, `prepare`, `deps`, `snapshot`, `restore`, `reset`, `cancel` and `down` after resolving the workspace. Discovery, diagnostics, recovery, `prepare --check` and empty teardown are excluded. MCP jobs use the same CLI path. `duration_ms` measures wall time inside the CLI, including queueing. `cpu_us` sums user and system CPU time for the CLI and children it waited for. `peak_rss_bytes` is the larger of their macOS high-water marks. Use `metrics` for live services and shared memory accounting.

Two private files, `usage.jsonl` and `usage.previous.jsonl` under the Esfumo home, retain at most 1 MiB together. The log stores a hashed project key and command category. It excludes paths, arguments, URLs, output, session IDs and owner names. Set `ESFUMO_STATS=0` to disable new entries. Statistics are local and best effort. Lock contention, forced termination or disk failure can leave gaps. `skipped` counts malformed lines. No additional services or background sampling are involved.

### Optional agent feedback

The skill runs `esfumo context --invite` on first use in a conversation. A short yes/no invitation appears once across Codex, Claude Code and all projects sharing the same Esfumo home. Saying no or ignoring it ends the flow. The invitation uses a few tokens in an existing reply. Drafting and publishing an issue can use more.

An explicit yes lets the agent run `esfumo feedback --join`. If it already has a concrete improvement from the current task, it can show a draft immediately. After that, suggestions are limited to one every 30 days and only when the agent encounters a new Esfumo problem. Run `esfumo feedback --leave` to stop them. No timers, surveys or background jobs are involved.

The agent shows the exact title, body, public destination [GastonGelhorn/esfumo](https://github.com/GastonGelhorn/esfumo/issues) and posting account. Approval is required for every issue. The agent uses your GitHub connection. Esfumo never sends feedback itself.

Plain `context` stays read-only. With `--invite`, the first agent receives `"feedback":"ask"` and creates an empty private `feedback.offered` file. Only opt-in replaces it with the time of consent or last suggestion. An eligible `"feedback":"ready"` lets the agent check `esfumo feedback --invite` if it has a proposal. This checks existing usage for the same checkout and client in the past day. No feedback text is stored. `ESFUMO_FEEDBACK=0`, `ESFUMO_STATS=0` and CI suppress prompts.

### Guardrails and checkpoints

Context checks common production markers and database endpoints in local environment files and recipe variables. Structured command output masks known sensitive values. Plain terminal output streams unchanged. Review output before sharing. These checks are best effort. Shell expressions, custom database code and configuration generated by the app can bypass them. Recognized destructive commands such as `migrate:fresh` require an explicit `run --allow-destructive` and are refused when production or external database markers are present. This flag is unavailable via MCP.

Use `esfumo snapshot` after `up` to replace the current session's database checkpoint. `esfumo restore` overwrites the managed database from that checkpoint. `esfumo reset` restores its original template or an empty database. See [server checkpoints](#server-checkpoints) for MySQL, MariaDB and PostgreSQL. SQLite uses its online backup API for consistent copies including committed WAL data. Only the private default SQLite file or the managed SQLite service named `db` qualifies. External database paths and linked files are refused. Quiesce application writers before restoring or resetting. Checkpoints disappear with the session.

### Scheduling

`esfumo capacity` returns the number of sessions, active and parked pools, macOS pressure, total process usage and the heavy task queue. It never wakes a session. Tests and recognized build commands use the queue. Add `run --heavy` for other expensive jobs. Use `--priority` to put interactive work ahead of queued jobs and `--wait 0` for immediate failure when full. Existing sessions have priority over new background jobs. The default wait is 30 seconds. Running tasks are never preempted by queue priority.

Optional `~/.esfumo/limits.toml` settings apply across projects using the same store. The default is four slots, reduced under memory pressure. The optional memory threshold is an admission check on live Esfumo processes. It cannot cap allocations after a task starts. Waiting CLI processes own the queue and remove stale tickets. No background sampler is needed.

```toml
max_tasks = 4
memory_mib = 2048
min_free_mib = 16
```

## Recovery and regression checks

- A session needs 16 MiB free in the store by default. Change the admission watermark with `min_free_mib` in the limits file. New tasks and snapshots also check it. Cleanup remains available below the watermark. The filesystem can still fill during a write. The CLI reports LOW_DISK for filesystem and SQLite capacity errors. Package downloads have a separate free space requirement.
- A supervisor timer continues across sleep. On resume the supervisor reevaluates idle deadlines, skipping workspaces with a running command. When a registered owner exits, tasks have two seconds to finish before Esfumo cancels them. The next client holding the workspace lock reclaims an interrupted command before launching another.
- A port taken during recovery affects only its own site. Status and context mark it as `port_busy` and suppress its URL. The supervisor retries the bind. Use `check` to verify the response after recovery.
- The `recovery` object in `doctor` counts abandoned jobs, surviving process groups with a dead leader, port conflicts and unreadable sessions. A failed metadata read on a ready session preserves its directory and database. Restore valid metadata or use the matching CLI before cleanup. Detection uses Esfumo's private process records. A process that creates a separate session escapes group cleanup.

Run `/usr/bin/python3 tests/stability.py` after a release build for 2,000 disposable SQLite session cycles across eight directories. The runner makes a private copy of the binary and reports its SHA-256 digest so concurrent builds cannot change an active run. Every tenth cycle checks a real task and its PID. One anchor keeps the supervisor alive for footprint and file descriptor comparisons between the first and last quarters. The check fails for growth above 1 MiB or three descriptors, a restarted supervisor, inconsistent session IDs or incomplete teardown. This measures a short workload. Native tests exercise the web and database runtimes separately.

GitHub Actions runs formatting, Clippy, debug and release tests and a shorter 400-cycle check on pull requests, pushes to main and release tags. Run the native suite separately on an Apple Silicon Mac with the pinned packages.

## Resource accounting and agent lifetime

`esfumo metrics` returns JSON on demand. It never renews activity or starts PHP. Use `--project` to scope it to the current directory or `--session ID` to select one session. Only an unfiltered report includes shared services.

- `active` counts sessions with live processes of their own or an active shared PHP pool. `php_suspended` counts parked PHP pools. A parked site can still have an active worker or database service. Static sites only use the shared gateway.
- Each session has a status, idle time and `usage`. The unfiltered `total` includes `shared` once for the supervisor, nginx, shared PHP masters with their workers, and pooled databases. `gateway_running` reports whether nginx is running. A session with `php_shared` set can have zero private bytes. Native descendants and in-flight tasks are included. Docker VM internals and unrelated programs are outside the measurement.
- `memory_bytes` sums macOS physical footprints. Shared pages can affect attribution. `cpu_ms` is the accumulated CPU time of **currently live** processes and can fall when a worker exits. For a short sample use `esfumo metrics --sample-ms 250` (10 to 5000 ms). `cpu_percent` is measured across processes present in both snapshots, with 100% representing one CPU core. Live process measurements have no background sampler or history.
- An agent that knows its own long-lived PID can call `esfumo up --owner-pid "$AGENT_PID"`. The supervisor checks PID and start time, and reclaims the session when the process exits. Avoid the PID of a one-shot shell. Deleted worktrees are also reclaimed during sweeps. Active CLI tasks hold the session lock until they finish.

## Preparing a fresh checkout

Use a trusted checkout. Start with a read-only project check when planning work.

```sh
esfumo prepare --check
esfumo prepare
esfumo test
```

- `prepare --check` compares pinned runtimes with PHP and Node manifest constraints, reports missing dependency directories and lists suggested database or Redis services. Recommendations use connection types from `.env.example`, `.env`, `.env.testing` and the recipe in that order. Review them before including them in a recipe. Preparation never starts those services, copies credentials or modifies application configuration.
- `prepare` restores missing Composer and npm or pnpm dependencies in one call from the main Git checkout. Select a different trusted source with `--from /path/to/checkout`. Matching APFS copies are published independently. Existing directories are preserved. Run it before `up`. Only `--check` is available while your session is active.
- Use `esfumo prepare --only php --from /path/to/checkout` to restore only `vendor`, even with mixed frontend lockfiles. Use `--only node` for `node_modules`. The chosen manifest must exist. Combine either scope with `--check` or `--install`. For scoped preparation, `ready` refers only to the selected ecosystem.
- On a fresh clone without a local source, explicitly enable `prepare --install` to allow locked downloads. The CLI runs Composer, npm or pnpm in temporary storage on the same APFS volume, with package lifecycle scripts and Composer plugins disabled. A successful install is checked and cloned into place. Private registry configuration, custom dependency layouts and workspaces may require the normal package manager setup. Review any necessary post-install steps separately. Restricted projects cannot use this fallback.
- `ready` covers the checked manifests, pinned runtimes and presence of supported dependency directories. It does not verify installed versions, run migrations, provision Python packages or verify the web app. Exit status 1 reports an incomplete setup. Inspect `issues`, `dependencies` and `warnings` before proceeding.

### Selecting tests in mixed projects

`test --changed` works from Git changes under the current project. Selection `related` uses name conventions. For example, `app/Billing/Price.php` can select `tests/Unit/Billing/PriceTest.php`, `src/Price.ts` can select `src/Price.test.ts`, and `src/shop/price.py` can select `tests/shop/test_price.py`. Use a full suite for final validation. These conventions cannot establish complete coverage.

Mixed changes run each applicable runner sequentially in one session with a shared timeout. The response includes aggregate counts and a `runners` array with individual selections. Shared files of unknown type fall back to all detected suites. If a changed language has no runner, install it or scope the command with `--runner`. `test --failed` reruns stored failures across detected runners. With no selection or paths, `test` retains the first detected runner as its default.

## Reuse installed dependencies

In a fresh trusted Git worktree, run `esfumo deps` to clone dependencies from the main checkout. To choose another trusted source use `esfumo deps --from /path/to/checkout`. Composer takes priority, followed by pnpm and npm. Select one explicitly with `--manager composer`, `--manager pnpm` or `--manager npm`. Run once per manager for a mixed project.

The source and destination must share an APFS volume. The command checks the manifest, lockfile and relevant local version or package manager files, then publishes an independent copy of `vendor` or `node_modules` using copy-on-write. Existing targets and external or broken symlinks are refused. It never runs install scripts. Use a known-good install with matching runtime, install flags and build inputs. If generated files depend on absolute paths, a workspace requires additional steps or the clone fails, run the usual package manager install. The normal download caches remain shared across tasks.

## Efficient agent sessions

Concurrent launches hand the supervisor lock directly to one child. The supervisor uses the macOS space-efficient allocator. Fresh `context` calls skip store creation and existing sessions use a read-only query. An open MCP connection reads context in process, using the same project and owner checks as the CLI. Each call reads fresh metadata. For Node projects, an empty or missing `.nvmrc` falls back to `.node-version` before consulting `package.json`.

For infrequent requests across many PHP sites, consider this recipe.

```json
{"web":{"opcache_file_only":true}}
```

This trades request speed and disk space for lower process memory. PHP checks file timestamps and validates cached bytecode. Each session writes its own files under its private directory. Parking the FPM master removes these files, and `down` removes the entire session. Disk consumption depends on how many scripts are loaded while the pool is active. There is no hard quota. Use a private, suspendable FPM pool with OPcache enabled and immediate timestamp checks. Keep the default in-memory cache for repeated requests, latency-sensitive work or projects that inspect shared-memory OPcache statistics.

Compare `/usr/bin/python3 tests/benchmark.py` with `/usr/bin/python3 tests/benchmark.py --file-opcache` on the same prepared fixture. Each reports process footprint, request latency, context timing and cleanup. File mode also reports allocated bytecode file space at the end of the warm requests.

## PHP web sessions

Each PHP-FPM session gets its own OPcache by default. PHP checks file timestamps on each request and avoids caching files modified in the last two seconds. CLI tasks keep their original PHP configuration. If an editor restores the original file timestamp, restart the session to flush cached bytecode.

Use `web.revalidate_after` only if a delay in seeing edits is acceptable. The default is zero for immediate checks. A value of 1–60 sets the OPcache revalidation interval in seconds. There is no response cache.

For locked Composer projects the HTTP runtime loads optional modules declared by the root and locked packages, plus modules required for configured services. Use `"web":{"extensions":["imagick","yaml"]}` to add implicit dependencies, or `"web":{"extensions":["all"]}` to load the full catalog. Missing or unreadable Composer files keep the full set. Recreate a session after changing runtime requirements.

To allow up to three compatible sites to share one FPM master, set the same `web.pool_group` name in their recipes. Use this only for mutually trusted projects under the same owner. PHP binaries, extensions and OPcache settings must match. Each pool has its own working directory, socket and worker environment. The master, OPcache, PHP logs and process lifetime are shared. One cache reset can affect another project, and the master can retain configuration until the group retires. A new group forms on activation from eligible parked sites. Independent pools remain the default.

By default `up` prepares the URL and leaves PHP parked until the first dynamic request. Static assets leave it parked. An internal nginx subrequest starts PHP before forwarding the request, including POST bodies. A dynamic `web.health` check warms the application at startup. Set `web.suspend_after` to zero to start PHP immediately and keep it running. Use `web.opcache` set to false for an uncached session.

`plan` and `up` show the detected profile. At each PHP activation Esfumo divides a quarter of physical RAM across registered PHP sites, estimating 128 MiB per Laravel worker, 96 MiB for WordPress and 64 MiB for plain PHP. This is a sizing heuristic. Default concurrency caps are four for Laravel and WordPress and two for plain PHP. Override the cap with `web.max_children` (1–64). Pressure can lower the effective cap to two. Use at least two workers for nested requests. The effective limit appears in `metrics` while the pool is running.

PHP workers retire after four idle seconds for Laravel and WordPress or two seconds for plain PHP. Under elevated pressure the next pool starts with a one-second worker timeout. After twelve seconds of inactivity (three under pressure by default) the supervisor can stop the empty master, keeping the URL, database and session ID. The supervisor also parks nginx after at least ten quiet seconds when all PHP pools are asleep and there are no proxy sites. The next connection stays queued on its original listening socket while nginx starts. No server process is needed for an idle PHP-only gateway apart from the supervisor. Cold starts recompile the application. These settings leave the session lifetime unchanged.

`esfumo logs` includes the status, total time and upstream time for requests lasting at least two seconds, client disconnects and server errors. These timing records omit URLs, headers and bodies.

## Optional MCP server

Launch `esfumo -C /absolute/project mcp` over stdio in a trusted checkout. The client can call `context`, `prepare`, `inspect`, `plan`, `up`, `status`, `metrics`, `capacity`, `run`, `test`, `check`, `logs`, `snapshot`, `restore`, `reset`, `cancel` and `down`. Restore and reset require `confirm=true`. Capacity returns global aggregates only. To interrupt a synchronous call, use a second client or shell with the same agent identity. The session and metrics output is scoped to the selected directory. Use a separate server for each worktree. Only enable this integration for a client you trust to execute local commands with your account.

`prepare` accepts an optional `check` boolean and an `only` scope (`php` or `node`). MCP does not expose alternate source paths or package downloads through this tool. `test` accepts an optional `runner` name and a `strict_coverage` boolean. `run` takes an argument array such as `{"argv":["php","artisan","--version"]}`. Calls return structured JSON and a text fallback. Limit commands to short, noninteractive tasks with small output. The server rejects messages and CLI responses over 1 MiB. Pass an optional file with `--spec` or explicitly opt in to `--elasticsearch 6.8.2` at server startup. Standard input carries the protocol.

## Installation and updates

Use macOS 27 on Apple Silicon, Xcode Command Line Tools and Rust 1.93 or later. From the repository root, run the following commands.

```sh
./install.sh
esfumo --version
```

The installer builds from `Cargo.lock` and places the CLI in `~/.local/bin`. Make sure that directory is on your `PATH`. Finish active sessions before upgrading and rerun the installer after updating the checkout.

For Codex or Claude Code, also [install the bundled skill](#agent-workflows). Verify the CLI version and check that the agent lists `esfumo` among its available skills.

The installer registers a per-user launchd recovery job at login and every five minutes. It exits when there is no work or when another supervisor owns the lock. Use `./install.sh --no-recovery` to skip registration. To disable a previously installed job, run the following commands.

```sh
launchctl bootout "gui/$(id -u)/io.github.gastongelhorn.esfumo.recovery"
rm "$HOME/Library/LaunchAgents/io.github.gastongelhorn.esfumo.recovery.plist"
```

All runtime data lives in `~/.esfumo`. Set `ESFUMO_HOME` to an absolute, private, dedicated directory for isolated tests. Keep paths short for Unix sockets. The launch agent uses the default store. Downloads require at least 10 GiB of free space. The 5 GiB eviction budget applies to cached runtime archives, separately from installed binaries and package manager caches.

## Recipes

Detection reads Composer, npm and Python metadata, version files, framework markers and static entry points. Override the defaults using `~/.esfumo/config.toml`, the local recipe path returned by `inspect`, `--spec file.json` or stdin with `--spec -`. Command flags have highest priority. Objects merge recursively. Set a detected property to null to remove it. Exact patch requests must exist in the catalog. Use a minor line or compatible range for portability.

```sh
esfumo up --spec - <<'JSON'
{
  "version": 1,
  "runtime": {"php": "8.4", "node": "22"},
  "services": {
    "db": {"type": "mariadb", "version": "10.11"},
    "cache": {"type": "redis"}
  },
  "web": {"type": "php-fpm", "root": "public"}
}
JSON
esfumo run -- php artisan migrate --no-interaction
esfumo down
```

The example assumes the project's Composer dependencies are present and its database configuration honors environment variables. Install project dependencies explicitly with commands such as `esfumo run -- composer install --no-interaction`, `esfumo run -- npm ci` or `esfumo run -- uv run pytest`. Package managers may write to the worktree and run project scripts. Esfumo does not perform migrations or imports unless requested.

The default Laravel connection uses a disposable SQLite file. The primary SQL service named `db` sets DB_CONNECTION, DB_HOST, DB_PORT, DB_DATABASE, DB_USERNAME and DB_PASSWORD, plus DB_NAME and DB_USER for WordPress. A service named `projection` sets PROJECTION_DB_* variables. Redis named `cache` or `redis` sets REDIS_HOST, REDIS_PORT and REDIS_PASSWORD.

Compatible MariaDB, MySQL and PostgreSQL versions share an engine. Each session gets random database and user names. Use `"dedicated": true` for a separate engine. Redis runs independently. Pass `"template": "sample"` to copy a closed, checkpointed SQLite database or import a trusted single-database SQL dump from `~/.esfumo/templates/sample`. Never point this at a live server data directory.

### Optional Elasticsearch 6.8.2 for legacy tests

Use only with trusted, disposable test data when the project requires this exact version. Review the project configuration and use a clean worktree. An external database warning blocks restricted sessions. Do not copy real credentials into a test recipe.

```sh
esfumo plan --elasticsearch 6.8.2
esfumo test --elasticsearch 6.8.2 tests/Feature/SearchTest.php
```

The flag is equivalent to `{"services":{"elasticsearch":{"type":"elasticsearch","version":"6.8.2"}}}`. Detection alone never downloads anything. The first explicit start needs an existing local JDK 21 (Homebrew, OpenJDK or Temurin) and downloads a checksum-pinned Elasticsearch OSS archive (68.4 MB). Esfumo caches the runtime. No Docker or persistent Java service is required. Other versions and search engines are diagnostic only.

The node uses a separate index directory, loopback-only ports and a 32–192 MiB JVM heap. Total memory also includes native allocations. The session runs in restricted mode. Use injected `ELASTICSEARCH_HOST`, `ELASTICSEARCH_PORT`, `ELASTICSEARCH_SCHEME` or `ELASTICSEARCH_URL`. A standalone `test` or `run` releases the node and its data when the task ends. For repeated tests use `up --elasticsearch 6.8.2` with a suitable recipe and end your own session with `down`. An existing session must match the requested configuration.

### Custom processes

Use a common parent workspace to run related projects. Each process can set a relative cwd, environment, argument array, health path and port. Port zero allocates a free loopback port. Pass `$PORT` as an argument for substitution. A named process also publishes its port as NAME_PORT. Keep servers in the foreground.

```json
{
  "version": 1,
  "runtime": {"python": "3.13", "node": "22"},
  "processes": {
    "api": {
      "cwd": "backend",
      "command": ["python", "-m", "http.server", "$PORT", "--bind", "127.0.0.1"],
      "port": 0,
      "health": "/"
    },
    "worker": {"cwd": "frontend", "command": ["node", "worker.js"]}
  },
  "web": {"type": "proxy", "process": "api", "health": "/"}
}
```

### Containers

Opt in with a recipe specifying a self-contained Linux image. The Docker CLI uses the local OrbStack context. Pin the image by digest for reproducibility. The project is mounted read-write at /workspace. For web workloads supply a port-bearing process and proxy configuration. Use an explicit container port and listen on all interfaces inside the container. Host publication is loopback-only.

```sh
esfumo run --spec - -- python --version <<'JSON'
{"backend":"container","image":"python:3.14-slim","services":null}
JSON
```

Esfumo requires a running OrbStack engine only for explicitly selected container work. If the engine goes offline during cleanup, the local session still closes. Esfumo remembers the exact container name and session label and retries on recovery. Check `doctor` for pending containers.

## Restricted native sessions

Use `esfumo up --restricted` or set `"restricted": true` in the recipe. A standalone `esfumo run --restricted -- command` works too. A restricted session keeps the policy on subsequent calls. An existing unrestricted session must be recreated to opt in. `plan` and `up` report the effective setting. `context` includes a `RESTRICTED` notice.

The profile covers native commands, tests, custom workers and private PHP-FPM pools. It refuses production or external database markers detected by the local checks, database overrides, containers and shared PHP masters. Calls fail if the macOS sandbox launcher is missing. A profile compilation or launch error never retries the command without the profile.

- Project processes may connect to generated loopback database, Redis and explicitly managed Elasticsearch ports. Other outbound socket connections are blocked. Preinstall dependencies before starting a restricted session.
- File writes are confined to the worktree and session, with narrow exceptions for test reports and terminal devices. Reads of the personal home and runtime store are restricted to the worktree, session and installed runtimes. Common sensitive paths including `.env*`, SSH, AWS, npm and Composer credentials are blocked. Supply synthetic settings via a private recipe.
- This is an extra precaution for trusted code. Runtime provisioning, the gateway, database tools and SQL templates run outside this profile. It does not isolate macOS users, all IPC, existing open descriptors, hard links or every possible secret file. Agent names coordinate local clients and are not authentication.

## Server checkpoints

The native service named `db` supports `snapshot`, `restore` and `reset` on MySQL, MariaDB and PostgreSQL. Keep writers stopped during these commands. Each logical export uses the tenant role and a private file with a tenant-specific SHA-256 integrity check. Large databases require time and disk space for the dump and a temporary rollback copy. Each export or import client has a five-minute deadline. Snapshots contain application data and expire with the session.

The CLI checks the owning session, pool, engine identity and local connection settings before using a server checkpoint. Restore and reset recreate only that tenant's database. Reset uses a checkpoint of the initial template or creates an empty database. Replacement is not atomic. A failed import attempts to restore the previous database. If interrupted after the rollback copy was made, use `esfumo restore --rollback` before the session expires. This explicitly overwrites current data with that copy. The server commands cover logical data and schema, excluding server configuration, roles and grants.

`down` reports `verified_database_releases` for SQL server leases. Esfumo checks the engine catalogs after removing the database and role, or removes the whole stopped pool if the final tenant is leaving. SQLite and Redis are session files or processes and do not count as SQL server leases.

## Trust and verification

Treat native projects, recipes and SQL templates as trusted local code. A private environment and isolated credentials prevent accidental collisions. By default, code runs with your macOS user permissions, can read project files including .env, and can access the network. A project that ignores injected variables may still use its own connections. Use a clean worktree without live credentials. Review logs before sharing them.

The catalog pins archive URLs and SHA-256 digests. Native PHP and database builds come from [NexusLocal](https://github.com/NexusLocal/binaries). Other sources are listed in catalog.json. Esfumo verifies downloads before extraction. It builds a private SQLite library for PHP-FPM and supports phpredis with LZ4 when required by project configuration. Cache hits reuse the installed packages.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked -- --test-threads=3
cargo test --release --locked -- --include-ignored --test-threads=3
/usr/bin/python3 tests/stability.py
/usr/bin/python3 tests/benchmark.py
/usr/bin/python3 tests/benchmark.py --mariadb
```

The opt-in suite provisions native packages. The Elasticsearch test also needs a local JDK 21. The benchmark runs 1, 5 and 10 copied projects, checks loopback requests and reports JSON lines. Use `--health` to include an HTTP health check in startup timing. Pass `--project`, `--database` and `--path /up` for a prepared Laravel fixture without secrets. To sample existing Esfumo sessions, pass `--external baseline.json` with a name, URLs and root process IDs. These sessions remain under your control.

To compare two Esfumo configurations, warm both and run `/usr/bin/python3 tests/benchmark.py --compare workload.json`. Supply the loopback ports in site order and live root PIDs for each isolated stack. Use unique local fixtures with matching data. The runner alternates order, performs one sequential stream per project, rejects bad responses and emits JSON with time, size, CPU and physical footprint per round. It does not start or stop services. If a process exits between samples its CPU time can be lost. Check `retired` in the output.

```json
{
  "rounds": 8,
  "requests": 10,
  "sites": [{"name": "example", "host": "example.localhost", "path": "/", "min_bytes": 1}],
  "stacks": {
    "previous": {"ports": [18001], "pids": [10001, 10002]},
    "current": {"ports": [18002], "pids": [10003]}
  }
}
```
