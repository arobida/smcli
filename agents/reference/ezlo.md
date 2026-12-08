# ezlo

[denisidoro/ezlo](https://github.com/denisidoro/ezlo) is not a Warp repository. It was checked during the [Warp repositories](warp-repos.md) research because it solves the same problems. Commit `34ae2bd` (2026-10-26), version 0.2.0, Apache-2.0, 7 commits, about 37,000 lines including tests. Same author as navi.

It is a zsh-only autocomplete: a zle widget (`shell/ezlo.zsh`, 2,038 lines) sends the buffer on each edit to one daemon per user over a Unix socket. The daemon holds a spec index, a SQLite usage store mirrored in memory, and generator caches. The picker is ratatui. That is the same shape as smcli, so its choices transfer directly.

## Flag data

- Specs use ezlo's own `.ezlo` language (`src/spec/`), not Fig JSON. Three layers merge per command: user, bundled, generated.
- Only 46 spec files are bundled (`specs/`). `opt` line counts: `fd` 46, `rg` 99, `cargo` 192, `git` 229. Too few tools to vendor as a data source.
- For a command with no spec, ezlo runs zsh's own completion in a persistent `zsh -f` worker in a PTY (`src/shell/zsh/native.rs`).
- `ezlo import <cmd>` does parse `--help`, but only when the user asks, never while typing. The result goes to `~/.cache/ezlo/generated/` at the lowest priority. The probe (`src/import/probe.rs`) is the part worth copying if smcli ever runs `--help`:
  - macOS: `/usr/bin/sandbox-exec` with `(deny file-write* (subpath "/"))`, one scratch directory allowed, `(deny network*)`. It refuses to run when `sandbox-exec` is missing. Linux: Landlock and seccomp.
  - 500 ms wall timeout, output capped at 512 KB, `RLIMIT_CPU` 2 s, own process group so a timeout kills the whole group.
  - Binaries under `/sbin`, `/usr/sbin`, `/usr/libexec` and `/System` are never probed.
- The scraper (`src/import/scrape.rs`, 145 lines) is two regular expressions, one for option lines and one for subcommand lines, inside recognised section headers. The documentation calls it heuristic.
- `ezlo check --drift` (`src/import/drift.rs`) compares a spec with the tool's current `--help` and lists added and removed flags. This is the staleness check that command-signatures lacks. It would work against any vendored spec set.
- The bundled agent skill (`skills/spec/SKILL.md`) ranks sources for writing a spec: Fig, then fish, then zsh `_arguments`, then man page, then `--help`. That agrees with the order in [Warp repositories](warp-repos.md).

## Ranking and learning

- Score per token (`src/engine/rank/mod.rs`): `(3 * accepts + executions) * 0.5^(age / 14 days) + 1.5` when used in the current directory. An accepted suggestion counts three times a plain execution.
- Failure penalty: none for the first failure. From 2 failures on, subtract `4.0 * failures / (failures + successes)`. Tokens that never succeeded are not offered. This is a concrete form of the failed-exit penalty idea taken from warp (see [Warp repositories](warp-repos.md)).
- Exit codes 130, 131, 137, 141, 143, 146 and 148 are interruptions, not failures (`src/store/mod.rs:419`). smcli has the same idea with a shorter list: `INTERRUPTED_EXIT_CODES` is `[130, 141]` (`crates/smcli-core/src/history.rs:72`).
- "Current directory" means the enclosing git repository.
- Empty-prompt recall weights (`src/store/memory.rs`): this directory 1, same repository 0.5, another project of the same kind 0.2, anywhere else 0.05. Project kind comes from marker files up to the repository root (`Cargo.toml`, `package.json`, `go.mod`, and others in `src/store/project.rs`). The same-kind tier helps in a new project with no history of its own.
- History rows show where the line ran, whether its last run failed, its duration, and its age.

## Shell integration

- Tab: `compadd` is replaced by a function that records each match and its options, then the picked row is inserted by replaying the original `compadd` call (`shell/ezlo.zsh:130-225`). This is the `compadd` capture idea from the warp research with working code under a licence smcli can use.
- `Ctrl-R` opt-out is one line: `zstyle ':ezlo:keys' search ''`. It keeps fzf or atuin on that key.
- Risky-line warnings (`src/engine/preview/safety.rs`, 248 lines): `rm`, `mv`, `chmod` and similar aimed at `/`, the home directory or a system directory; an unset variable in a destructive path; `git push --force` without `--force-with-lease`; `dd of=/dev/...`; `>` over an existing file. It reads the filesystem and runs nothing.

## `ezlo import`, measured

Built from the clone (`cargo build --release`, 63 s, 6.3 MB binary) and run on installed tools. "Help" is the count of distinct long flags in the tool's own `--help`, by regular expression.

| Command          | Imported options | Help long flags | Time   |
| ---------------- | ---------------- | --------------- | ------ |
| `fd`             | 44               | 60              | 383 ms |
| `rg`             | 86               | 149             | 56 ms  |
| `jq`             | 23               | 29              | 54 ms  |
| `bun` (root)     | 96               | 98              | 247 ms |
| `bun install`    | 52               | 52              |        |
| `uv add`         | 77               |                 |        |
| `uv pip install` | 0                | 80              |        |
| `cargo test`     | 0                | 39              |        |
| `docker run`     | 14               | 103             |        |
| `kubectl get`    | 0                | 24              |        |
| `gh`             | 0                |                 | 157 ms |

- Import walks subcommands but stops partway. `uv` got options for 8 of 22 subcommands and `cargo` for 8 of 16; the rest are a header line only. Nested paths such as `uv pip install` are not reached.
- `gh` yields nothing: its help lists subcommands as `name:`, which the subcommand pattern does not match. `kubectl` yields 34 subcommands and no options.
- So the scraper is good on single-command clap tools and weak on cobra tools and deep trees. This supports asking the tool's own completion protocol first.
- `ezlo import` ignores `HOME` and honours `XDG_CACHE_HOME`.

## For smcli

smcli already has most of the ranking ideas, so the list is short.

1. Extend `INTERRUPTED_EXIT_CODES` from `[130, 141]` with ezlo's 131, 137, 143, 146 and 148 (`Ctrl-\`, SIGKILL, SIGTERM, `Ctrl-Z`). One line.
2. Already in smcli, nothing to take: a failed run weighs 0.25 (`crates/smcli-core/src/suggestion_index.rs:228-245`), search boost is `0.75 + 0.25 * success_rate` (`crates/smcli-search/src/corpus.rs:1168`), a same-kind project tier exists (`suggestion_index.rs`, test `same_kind_tier_agrees_between_scan_and_index`), and each key can be turned off (`ctrl_r_key`, `up_key`, `SMCLI_NO_KEYS`). smcli also treats exit code 1 from `grep`-like programs as an answer, which ezlo does not.
3. ezlo counts an accepted suggestion three times an execution. Whether smcli records accepts was not checked.
4. Use the `compadd` replay as the reference if smcli captures zsh completions.
5. If smcli ever probes `--help`, do it on request, cache the result, and use the same sandbox limits.
6. Do not adopt the `.ezlo` language or the bundled specs. smcli has tldr and cheat sources, and 46 specs add little.

## Not checked

- Daemon latency and the zsh widget were not run. ezlo 0.2.0 is already installed on this machine (`/opt/homebrew/bin/ezlo`); only the build from the clone was used.
- "Help long flags" comes from a regular expression, so it is an upper bound. Cells left empty were not counted.
- Why import stops partway through subcommands (time or count budget) was not traced in the code.
