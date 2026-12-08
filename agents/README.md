# Agents documentation

Working notes, reviews and reference material for agents. Nothing here is built or tested; the code lives in
`crates/`.

## reference/

- `baseline.md` — benchmark method, historical Swift-era latency numbers and the pinned fff verification notes.
- `fff-licenses.md` — transitive license audit for the pinned fff, its Rust crates and bundled C code.
- `commits.md` — stage, caveman-commit messages, and push-to-remote runbook for agents.
- `manpage-completion.md` — research on using installed manual pages (shell-lsp's approach) as the `@@` command source, with tldr and cheat as a supplement.
- `warp-repos.md` — research on which warpdotdev repositories can improve smcli: command-signatures, workflows, command-corrections, warp and the vte fork, with licenses and verdicts.
- `ezlo.md` — research on denisidoro/ezlo, a zsh autocomplete with the same shape as smcli: flag data, failure ranking, sandboxed `--help` import and `compadd` capture.
- `carapace.md` — research on the carapace-sh repositories as a flag data source: `carapace export` at runtime, versioned scraped specs, the `man` spec set and the YAML spec format.

## plans/

- `roadmap.md` — open work that is not scheduled: fgrep, search, capture gaps, known limits, release items and the Linux backburner.
- `audit-fixes-2026-11-08.md` — three-wave plan to fix the 2026-11-08 audit findings on macOS.
- `shipit-checklist.md` — licensing and distribution checklist that must pass before any public binary ships.
- `archive/codebase-review-fixes.md` — wave plan and agent assignments for fixing the 2026-10-30 review findings.
- `archive/semantic-search-accuracy.md` — design for natural-language Tab search accuracy: query correction, coverage gate, head-command boost, evidence/relevance scoring.
- `archive/architecture-remediation.md` — full plan for the 2026-11-04 architecture audit (H1–H3, M4–M8, L9–L12): service-only model ownership, content-hash model identity, storage ownership, caller context and scrubbed service env, typed requests, housekeeping and the `cli.rs` split.

## reviews/

[Codebase review — 2026-11-08](reviews/codebase-review-2026-11-08.md)
