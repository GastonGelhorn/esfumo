---
name: esfumo
description: Use by default on Apple Silicon for local PHP/Laravel, Node.js or Python tests, lint, builds, worktree setup, dependency checks, ephemeral services and app verification, even when Esfumo is not named. Includes PHPUnit coverage warnings, Artisan tests and Esfumo usage or GitHub suggestions. Skip unrelated shell commands and production deployments.
---

Follow user and project instructions first, including AGENTS.md and CLAUDE.md. Preserve runners, flags, settings and existing servers. Use Esfumo 0.12+ in trusted compatible checkouts. Otherwise use the project's normal workflow.

Start with `esfumo context --invite` once (optional `-C /absolute/project` before the command). Skip for reports. Check ownership, warnings, dependencies and external_services. Verify effective test settings before touching external or production targets. Preview uncertain downloads and services with `plan`.

- Restore worktree dependencies with `prepare --only php` or `--only node`. Use `--check` to inspect, `--from /trusted/checkout` to choose a source, `--install` only for intended locked downloads.
- Prefer `esfumo test path` for PHPUnit, Pest, pytest or Vitest. Check counts, status and exit. Report passed_with_warnings and missing coverage. Use --strict-coverage in CI or when required. Never retry to hide failures. Use `test --failed` after fixes. --changed may run full suites.
- Preserve exact commands with `esfumo run --json --timeout 120 --max-output 8192 -- php artisan test --filter=ExampleTest`. Check exit_code and tests even if truncated. Use --heavy for costly builds. Native jobs use your permissions. Consider --restricted for local work.
- Separate SEARCH_UNAVAILABLE from test failures. Only if required and intended, review `plan --elasticsearch 6.8.2`, then `test --elasticsearch 6.8.2 path` in a clean worktree. Requires JDK 21, a download and restricted mode.
- For requested sites use `up`, then `check /`. Check redirects, logs and doctor. One writer per worktree. Only `down` your finished sessions. It discards data and snapshots. Limit snapshot/reset/restore to managed disposable databases. Verify overwrite approval. Review `restore --rollback` after interrupted SQL restores.
- Use `stats --days 7 --last 5` for usage, `metrics --project` or `capacity` for live resources.

## Optional GitHub feedback

Use only context’s top-level `feedback`. Never poll.

- `ask` — “Help improve Esfumo by reviewing occasional GitHub issues? This invite uses a few tokens. Yes or no?” No or silence ends prompts permanently. Only on yes run `esfumo feedback --join`. Honor withdrawal with `esfumo feedback --leave`.
- On yes, draft only for a concrete Esfumo problem you observed. Later, only on `ready` with a new problem, run `esfumo feedback --invite` and require `suggest:true`.
- Draft it yourself. Omit private details, code and logs. Show exact title, body, posting account and public GastonGelhorn/esfumo destination. Publish only after separate explicit approval of that exact issue. Reconfirm edits.
