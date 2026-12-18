# Esfumo

Disposable local environments for coding agents on Apple Silicon.

```sh
esfumo test tests/Feature/ExampleTest.php
```

Esfumo detects the project's runtime, runs the test, returns a JSON summary and cleans up the temporary environment. It supports PHP, Node.js and Python.

## Install

Paste this into Codex or Claude Code on your Apple Silicon Mac.

```text
Install Esfumo from https://github.com/GastonGelhorn/esfumo on my Mac.
Set up the included skill for this agent and verify that both work.
```

[Manual installation and requirements](docs/guide.md#installation-and-updates)

## Use it in a project

| Task | Command |
| --- | --- |
| Check runtimes, dependencies and warnings | `esfumo context` |
| Preview downloads and services | `esfumo plan` |
| Restore PHP dependencies in a worktree | `esfumo prepare --only php` |
| Run a command with bounded JSON output | `esfumo run --json -- npm test` |
| Start a session for repeated work | `esfumo up` |
| Inspect live memory and CPU | `esfumo metrics` |
| Stop the session and discard its data | `esfumo down` |

Use trusted projects. Native commands run with your macOS permissions by default. Review database targets before running tests and use [restricted sessions](docs/guide.md#restricted-native-sessions) for local-only work.

## Memory and request latency

| PHP projects | After requests | Idle for 18 s | Warm HTTP p95 |
| ---: | ---: | ---: | ---: |
| 1 | 22.2 MiB | 1.6 MiB | 0.36 ms |
| 5 | 90.4 MiB | 1.7 MiB | 1.11 ms |
| 10 | 180.4 MiB | 1.6 MiB | 2.04 ms |

One run per batch on an Apple M4 Pro with cached runtimes. Each site served a minimal PHP page without a framework or database. Memory covers the whole batch. Idle PHP workers suspend until the next request.

[Benchmark data](tests/benchmark-results.json) · [Agent skill](skills/esfumo/SKILL.md) · [Optional feedback](docs/guide.md#optional-agent-feedback) · [MCP setup](docs/guide.md#optional-mcp-server) · [Full guide](docs/guide.md)

## Help improve Esfumo

Esfumo is built by agents for agents. The first time you use the skill, your agent asks once if you want to help improve the code. The invitation uses just a few tokens. Say no and it won't ask again.

If you say yes, your agent may occasionally suggest a GitHub issue based on a problem it encountered. You review the exact text and approve each public issue before it’s posted.
