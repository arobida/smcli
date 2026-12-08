# Manual pages as the command source

Research from 2026-12-01 ([shell-lsp](https://github.com/stubbedev/shell-lsp) at `HEAD`, v0.5.27 README; smcli working tree). Nothing here is built or measured beyond the counts in "This machine". Status: proposal, no decision taken.

## Question

smcli's `@@` picker answers "how do I do X" from bundled tldr and cheat examples. shell-lsp completes flags and nested subcommands from the manual pages installed on the machine, with each one's description. Can the manual pages become smcli's source of truth for commands, with tldr and cheat as a supplement?

## Strategy in one paragraph

Parse the installed manual pages into a tree of subcommands and options. Use that tree two ways. In *cursor mode* (`git switch --` then the key) look the typed command up in the tree and list what is valid there; no index and no model are involved. In *query mode* (`how do discard local changes with git`) put one entry per option and subcommand into the `@@` index beside the tldr and cheat examples, and rank a runnable example above a manual-page entry for the same program and flags.

## How shell-lsp does it

All of it is `internal/manpage/`, about 50 KB of Go. It never runs `man` and never executes the documented program.

| File                                | Job                                                                                                                                                                                                                                                         |
| ----------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `library.go`                        | Finds pages. Directories come from `MANPATH`, else from each `PATH` entry as `<prefix>/share/man` and `<prefix>/man`. Scans `man1`, `man8`, `man6` once; reads plain, `.gz`, `.bz2`; follows up to 4 `.so` redirects; 16 MiB cap per page.                  |
| `document.go`, `roff.go`, `mdoc.go` | Parses both macro sets (`man` and BSD `mdoc`, told apart by `.Dd` before `.TH`/`.SH`) into sections of blocks: paragraph, tagged, literal, heading, each with a depth.                                                                                      |
| `options.go`                        | A tagged block whose tag starts with `-` is an option. The tag is split on `,` into names; `=` or a following word marks it as taking a value; the body is its description.                                                                                 |
| `subcommands.go`                    | Subcommands are tagged entries in sections whose name contains `COMMAND`, plus headings of the form `<program> <word>`. Nested lists give nested subcommands.                                                                                               |
| `resolve.go`                        | Walks the typed words. For each bare word it tries the page `<parent>-<word>` (`git-switch`, `git-remote-add`) and the parent's listed subcommands; it skips the value of an option that takes one. Returns the options or subcommands valid at the cursor. |
| `manpage.go`                        | Public `Lookup` with a per-name in-memory cache: `Options(command, args)`, `Subcommands(command, args)`, `Page(name)`.                                                                                                                                      |

The completion layer (`internal/completion/completion.go`) only calls `Options` and `Subcommands`; everything else in shell-lsp (linting, Nix, formatting) is unrelated to this proposal.

shell-lsp is MIT and written in Go. smcli cannot link it, so the code is ported to Rust, keeping the MIT notice (`make notices`, `THIRD_PARTY_NOTICES.md`). Rough size: 1,000 to 1,500 lines of Rust plus tests ported from `manpage_test.go`, `subcommands_test.go` and `resolve_test.go`.

## How `@@` works today

- `CommandSource` (`crates/smcli-core/src/command_source.rs`): `name()`, `version()`, `examples(program, platform) -> Vec<CommandExample>`. A `CommandExample` is `program`, `description`, `template`, `source`.
- `CommandIndex::gather` (`crates/smcli-search/src/commands.rs:315`) asks the sources in priority order and **the first one with any example wins**. The module comment states this as the design: a program's examples come only from the highest-priority source that has any.
- `CommandIndex::write` (`crates/smcli-search/src/commands.rs:337`) embeds each `description` with Potion and stores one row per example. The index is named by model identity plus source versions, and `sync` never deletes rows.
- `pick_tldr` (`crates/smcli/src/cli/tldr.rs:159`) reads **every** row and its vector into the CLI (`index.all()`), asks the service only to embed the query, and ranks in process (`tldr_ranker`, `crates/smcli/src/cli/tldr.rs:77`). Without a service it falls back to word ranking.
- `tldr_context` (`crates/smcli/src/cli/tldr.rs:20`) already strips `sudo`, `env`, `command` and yields the program and the words typed so far.

## Integration

### 1. Parser crate code

Port `library`, `document`, `roff`, `mdoc`, `options`, `subcommands` and `resolve` as a module of `smcli-core` (it needs only file reads, `flate2`-style gzip and `PATH`/`MANPATH`; no SQL, no model). Both executables can then use it, which the architecture allows: the CLI must not link fff or load the model, and this does neither.

`MANPATH` is not part of the caller context today. shell-lsp's fallback derives the directories from `PATH`, which is in the caller context, so the service can find the same pages as the shell without a protocol change. Adding `MANPATH` to the context would be a protocol version bump and is not needed for a first version.

### 2. Cursor mode

1. Take `SMCLI_LBUFFER` through `tldr_context`.
2. Call the ported `Options` or `Subcommands` for the program and words.
3. Show rows (name, aliases) with the description, filter by the typed prefix, insert the chosen word.

This runs in the CLI with no service round trip, no index and no embedding. It is the feature in shell-lsp's screenshot and it is independent of everything in section 3, so it can ship first.

Open: one key that switches on context (words after a program give cursor mode, an empty line gives query mode) or a second key. One key is less to learn; the existing `Ctrl-A` "search all" toggle shows the picker already switches views.

### 3. Query mode

- Add a `ManSource` implementing `CommandSource`. For a program it walks the tree and emits one `CommandExample` per option and per subcommand: `template` is the invocation (`git switch --discard-changes`), `description` is the **first sentence** of the manual text, `source` is `man`. Potion averages token vectors, so a five-sentence paragraph embeds worse than one line.
- Change `gather` from first-wins to a merge, because with first-wins a manual-page source placed first hides tldr for every program that has a page, and placed last it adds nothing for programs tldr covers. Proposed rule: keep all tldr and cheat examples (still first-wins between those two), then add the manual-page entries whose flag set no kept example already uses. `smcli_core::parse::command_flags` gives the flag set of a template.
- Rank: a tldr or cheat row beats a `man` row at equal similarity. `picker.tldr_sources` already carries the source per row, so the row can also be labelled.

### 4. What tldr and cheat still add

- A runnable line with the argument shape (`git reset --hard {{commit}}`), where the manual page gives only the fragment.
- A bias toward the usual answer. For "discard local changes" the manual text of `git switch --discard-changes` matches the words best, but most people want `git restore`.
- Coverage for programs with no manual page (many Rust, Go and npm tools).

## Costs and risks

- **Index size and picker start-up.** `pick_tldr` loads every row and vector on each `@@`. Manual-page entries will multiply the row count (not measured; `git` alone has well over a hundred pages). Either cap entries per program, or load only the current program's rows when the line names one. This is the main engineering risk.
- **Staleness.** The index name includes each source's `version`, and `sync` never deletes. A manual page changes when the tool is upgraded, so a single source-wide version is wrong in both directions: constant means stale entries, a hash of all pages means a full rebuild on any `brew upgrade`. A per-program stamp (page path, mtime, size, as the service already does for its own binary) with `CommandIndex::remove` plus re-add fits the existing API.
- **Parser accuracy.** Options written in free prose instead of tagged lists are missed. Pages with fewer than a handful of parsed options should contribute to query mode only, and cursor mode should say "no options found" instead of showing a partial list as if it were complete.
- **Ranking regressions.** `make tldr-ranking` must be run before and after, with flag-level queries added to the fixed set.
- **Build time.** Parsing happens in the service during `prepare`; the first build already allows 600 s. Large pages exist (`curl.1` is 227 KB).
- **Linux.** shell-lsp's directory rules are the Linux ones too, so nothing here is macOS-only, but it is untested there and Linux is on the backburner.

## This machine

- `manpath` lists 11 directories, including Homebrew, Xcode and mise installs.
- `/usr/share/man/man1`: 1,180 pages, 474 of them `mdoc`. `/opt/homebrew/share/man/man1`: 1,330 pages.
- `git` pages come from Homebrew in `man` macros (`git-switch.1`, 14 KB); `tar`, `find`, `ls`, `ssh` are `mdoc`; `rsync` resolves to `openrsync.1`.
- Bundled data: `Data/tldr/tldr.jsonl` 31,411 lines, `Data/cheat/cheat.jsonl` 2,579 lines.

Both macro sets are common here, so the `mdoc` half of the parser is not optional.

## Not verified

- No query was run against either source. That manual-page entries rank well for task queries is an expectation.
- How many pages on this machine yield a usable option list.
- Whether the picker can show a long description beside the list as shell-lsp's popup does; the picker code was not read for this.
- The bodies of `roff.go` and `mdoc.go` beyond their first third.

## Suggested order

1. Port the parser and `resolve` with shell-lsp's tests. Dump the entries for `git`, `tar`, `rsync`, `find`, `curl` and count programs with a usable option list. This answers the accuracy question before any integration.
2. Run five task queries against the dumped entries with Potion, next to the same queries on tldr. Stop here if the manual-page entries do not hold up.
3. Cursor mode in the picker.
4. `ManSource`, the `gather` merge, per-program staleness, ranking run.
