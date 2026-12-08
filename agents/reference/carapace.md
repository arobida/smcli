# carapace

Research on the [carapace-sh](https://github.com/carapace-sh) organisation (46 public repositories, read 2026-12-01) as a source of flag and subcommand data for smcli. It continues [Warp repositories](warp-repos.md) and [ezlo](ezlo.md).

## Verdicts

| Repository                                                                    | License                  | Verdict                                     | Reason                                                                                                        |
| ----------------------------------------------------------------------------- | ------------------------ | ------------------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| `carapace-bin`                                                                | MIT                      | Use at runtime when installed               | `carapace <cmd> export` returns flags with descriptions as JSON in about 50 ms; best coverage measured so far |
| `scrape`                                                                      | MIT                      | Best static data to vendor                  | Specs for 92 tools, rebuilt from each tool's source at every release                                          |
| `man`                                                                         | none declared            | Do not vendor until the license is clear    | 747 commands, 51,215 spec files, per-flag documentation; mixed third-party licenses                           |
| `carapace-spec`                                                               | MIT                      | Adopt the YAML format if smcli stores specs | Small, documented, has a JSON schema                                                                          |
| `carapace_spec_clap`                                                          | MIT                      | Optional                                    | Lets a clap program print its own spec; smcli could publish one                                               |
| `carapace-spec-man`, `-kong`, `-kingpin`, `-urfavecli`, `-argparse`, `-usage` | MIT                      | Skip                                        | Authoring tools for spec writers, written in Go or Python                                                     |
| `carapace-rs`                                                                 | Apache-2.0 plus appendix | Watch, do not depend on                     | Version 0.0.10, a few hundred downloads, some features reserved                                               |
| `carapace-bridge`                                                             | MIT                      | Read for the protocol list                  | Covered in [Warp repositories](warp-repos.md)                                                                 |
| `tinycarapace`                                                                | MIT                      | Skip                                        | Zig interpreter for the same specs                                                                            |

The rest are lexers for single tools (`carapace-jq`, `carapace-ffmpeg`, `carapace-ssh`), enriched completers (`carapace-aws`, `carapace-gcloud`, `carapace-az`), forks and site tooling.

## carapace-bin at runtime

Commit `de3b83e9`, installed version 1.8.5, about 2,300 completers, one 59.6 MB Go binary.

The call is `carapace <command> export '' <words...> <current word>`. The empty string after `export` is required. Output is one JSON object:

``` json
{"version":"v1.18.2","values":[{"value":"--absolute-path","display":"--absolute-path","description":"Show absolute instead of relative paths","tag":"longhand flags"}]}
```

Each value has `value`, `display`, `description`, `tag` (for example `longhand flags`, `main commands`) and an optional `style`.

Measured with the current word `--`, against the count of long flags in the tool's own `--help`:

| Command          | carapace values | `--help` long flags | Time   |
| ---------------- | --------------- | ------------------- | ------ |
| `fd`             | 52              | 61                  | 56 ms  |
| `rg`             | 107             | 149                 | 47 ms  |
| `jq`             | 29              | 29                  | 47 ms  |
| `uv pip install` | 79              | 80                  | 50 ms  |
| `gh pr create`   | 23              | 23                  | 47 ms  |
| `docker run`     | 103             | 103                 | 331 ms |
| `kubectl get`    | 52              | 24                  | 52 ms  |
| `cargo build`    | 38              | 38                  | 126 ms |
| `git commit`     | 47              |                     | 55 ms  |
| `brew install`   | 50              | 52                  | 58 ms  |
| `npm install`    | 45              | 31                  | 55 ms  |
| `bun install`    | 0               | 52                  | 50 ms  |

- On deep command trees it beats every other source measured: the ezlo `--help` scraper gave 0 for `uv pip install` and `kubectl get`, and command-signatures missed 61 of 80 flags for `uv pip install`.
- An empty current word returns subcommands (`git`: 162 values) and nothing for a command with no subcommands (`fd`: 0). Ask with `--` to get flags.
- `bun install` returns nothing, so a fallback is still needed.
- `CARAPACE_EXCLUDES` silences a completer completely: empty output, exit code 0. This machine excludes `fd`, `git`, `rg`, `gh`, `uv`, `docker` and about 60 more. That was the cause of the empty output recorded as a dead end in [Warp repositories](warp-repos.md). A caller must unset `CARAPACE_EXCLUDES` for its own call.
- `CARAPACE_BRIDGES` (here `zsh,fish,bash,argcomplete,complete,click,kingpin,urfavecli,yargs`) makes carapace ask other shells and frameworks for commands it has no completer for.
- Some completers run the tool. `docker run` took 331 ms against about 50 ms for the others. A call can therefore have side effects or use the network.
- Other entry points: `carapace --list` (JSON), `--schema` (JSON schema for specs), `--run` (run a spec file), `--mcp` (MCP server). User specs load from `~/.config/carapace/specs`.

## scrape

Commit `cd61da4`, MIT. Ninety scraper folders under `scrapers/`, each a Dockerfile that clones the tool at a release tag, applies a small patch, and builds it so it prints its own carapace spec. For Rust tools the patch adds `carapace_spec_clap` and `clap_complete` (see `scrapers/bat/Dockerfile`). Dependabot bumps the version and the workflow publishes the result.

Published specs are on the `gh-pages` branch (commit `eb58e39`, 2026-12-01): 92 tool folders, 777 files, one YAML file per tool version.

| Tool      | Versions kept | Latest   | Lines  | Flag lines |
| --------- | ------------- | -------- | ------ | ---------- |
| `uv`      | 12            | 0.13.10  | 11,137 | 4,692      |
| `gh`      | 30            | v2.106.0 | 7,703  | 2,786      |
| `docker`  | 37            | v29.10.1 | 2,466  | 1,365      |
| `kubectl` | 17            | v1.37.3  | 2,383  | 1,096      |
| `cargo`   | 12            | 0.101.0  | 1,247  | 881        |
| `fd`      | 3             | v10.5.2  | 290    | 109        |

This is the answer to the staleness found in command-signatures. The data comes from the argument parser of the real tool, not from help text, and it is versioned, so smcli could pick the file that matches the installed version. The tool list is the modern set smcli users run: `atuin`, `bat`, `cargo`, `docker`, `eza`, `fd`, `gh`, `helm`, `jj`, `just`, `kubectl`, `pnpm`, `ruff`, `rustup`, `starship`, `uv`, `zellij`, `zoxide`. No `git`, `rg`, `npm` or `brew`.

## man

Commit `ecb588ca` (2026-11-06). The README is empty and there is no top-level license file.

- `cmd/` holds 747 commands in 51,215 YAML files, 240 MB. One file per subcommand, named `<tool>.<sub>.yaml` (`git` has 280).
- Counted by script: about 322,700 flag lines. 44,567 files have a `documentation` section and 4,294 have `examples`.
- `documentation` gives a full paragraph per flag, with links such as `cmd://git/rebase`. `cmd/git/git.commit.yaml` is 359 lines for 47 flags.
- Quality varies. `cmd/uv/uv.yaml` has a description paragraph and no flags. `cmd/fd/fd.yaml` gives `--exact-depth` the description "When to use colors".
- `.licenses/` holds license texts for `developer.mozilla.org`, `boto/botocore`, `mistral.ai/7b`, `stackexchange.com` and `wikipedia.org`. The content therefore comes from several sources with different terms, some of them share-alike. Which file comes from which source was not traced.
- `carapace-man` (MIT, Go) is the tool that compiles, splits, syncs and diffs these files.

The per-flag documentation is what smcli would want for an "explain this flag" view. The license question blocks vendoring it.

## Spec format

`carapace-spec` (commit `e7dd7db`, MIT). One YAML document per command:

``` yaml
name: touch
description: change file timestamps
flags:
  -c, --no-create: do not create any files
  -d, --date=: parse STRING and use it instead of current time
persistentflags:
  --color=: Control the use of color in output
completion:
  flag:
    date: ["$files"]
commands:
  - name: sub
```

Flag key suffixes: `=` takes a value, `*` repeatable, `?` optional value, `&` hidden, `!` required. `persistentflags` apply to every subcommand. `completion` names value sources through macros such as `$files`. The schema is at `https://carapace.sh/schemas/command.json`, also printed by `carapace --schema`.

For flag names and descriptions only, a reader needs `name`, `description`, `flags`, `persistentflags` and `commands`. The macros can be ignored.

## Rust pieces

- `carapace_spec_clap` 1.2.3 on crates.io, 154,038 downloads, MIT. A `clap_complete` generator that prints a carapace spec for a clap `Command`. smcli's CLI is clap, so smcli could print its own spec with it.
- `carapace-rs` (commit `53c978d`, 2026-10-31), described as an experimental Rust port. Crates `carapace-rs`, `carapace-rs-clap`, `carapace-rs-bridge` are at 0.0.10 with 347, 189 and 101 downloads. Apache-2.0 with a `LICENSE.appendix`: "For sustainability reasons, the features `Uid`, `Query`, and `Trace` are reserved for Tabdance™." The Go library `carapace` carries the same appendix.
- `carapace-rs-bridge/src/` has one file per protocol (`clap.rs`, `cobra.rs`, `click.rs`, `argcomplete.rs`, `fish.rs`, `kingpin.rs`, `carapace_bin.rs` and more). It is the shortest readable list of how to ask each framework for completions from Rust.

## For smcli

1. When `carapace` is on `PATH`, ask it first. One process, about 50 ms, JSON. Unset `CARAPACE_EXCLUDES` for the call, pass `--` as the current word, cache by binary path and modification time. Treat it like a generator: timeout, and never while the user types unless cached.
2. For users without carapace, vendor the latest spec per tool from `scrape` `gh-pages` (MIT, keep the notice through `make notices`). Start with the tools already measured as weak elsewhere: `uv`, `gh`, `docker`, `kubectl`, `cargo`, `fd`.
3. Read specs in carapace YAML instead of inventing a format or taking Fig JSON. Then user specs in `~/.config/carapace/specs` work in smcli for free.
4. Leave `man` alone until its license is known. Ask upstream.
5. Do not link `carapace-rs`. It is early and part of its feature set is reserved.

Source order from [Warp repositories](warp-repos.md), updated: carapace export, then scraped spec, then manual page, then vendor fish file, then Fig specs.

## Not checked

- Only counts were compared, not flag names one by one. `kubectl get` and `npm install` return more than `--help` lists, probably inherited and global flags.
- Whether smcli already has a YAML parser among its dependencies.
- Which completers run the tool or use the network. Only the `docker run` timing points at it.
- Size of the vendored subset from `scrape`. The `gh-pages` checkout is 349 MB with every version; one latest file per tool is far smaller but was not summed.
- Provenance and license of each file in `man`, and whether the documentation text is generated by a model.
- `carapace --mcp`, `--run`, `--detect` and `--diff` were not run. `carapace-spec-man` and the other spec generators were not run or compared with the fish manual page parser.
- Why `bun install` returns nothing.
- The other 30 repositories were judged from name, description and file list only.
