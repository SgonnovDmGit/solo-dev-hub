# Solo Dev Hub

> 🇷🇺 Русская версия — [README.ru.md](README.ru.md)

**Solo developer's portfolio cockpit. Bugs, requirements, deploy — all in markdown.**

Managing 10 GitHub repos as one person hits friction GitHub itself doesn't solve: bugs scattered across per-repo Issues, no portfolio-wide overview, multi-repo features (client + server + microservice) demand mental coordination, deploy automation gets hand-rolled in every new project. And the moment you delegate a bug fix to an AI agent, "the agent said it's done, I forgot to verify" silently becomes the failure mode.

Solo Dev Hub is a single-window desktop app that organizes your portfolio, **locks every bug into a verifiable AI-agent workflow**, tracks tasks in commit-able Markdown, syncs requirements between repos, and bundles deploy automation — all under one roof.

![Solo Dev Hub — Dashboard with portfolio KPIs, top-3 hot projects and daily flow charts](docs/screenshots/hero-dashboard.png)

## Why?

Built for solo developers, indie hackers, and freelancers running 5+ active GitHub repos who don't want to:

- Pay for team-tier project-management SaaS (Linear / Jira) for one person
- Use GitHub Issues across N repos and lose any portfolio-wide view
- Hand-roll deploy YAML / Dockerfile in every new project
- Lose track of which repo has the most active bugs this week

**AI-ready by design.** Bugs, tasks, requirements, project metadata, and CLAUDE.md sections all live as Markdown inside your repos. Every AI assistant (Claude, ChatGPT, Copilot) reads your entire portfolio context without an API integration — `git clone` is the integration.

## Features

- **AI-agent bug closure with a safety net** — the bug status workflow (`created` → `in-progress` → `testing` → `confirmed` / `rejected`) splits roles cleanly: the AI agent takes a bug, applies a fix, moves it to `testing` with a comment describing what it did; **you** verify and click ✓ or ✗. The agent **cannot** edit `description`, `severity`, `category`, or `fix_attempts` — only `status` and `comment` are AI-writable. The attempt counter auto-increments on every `testing` transition, so "how many tries did this take" is honest history, not a self-report. Net effect: no bug falls through the gap between "agent said it's fixed" and "I forgot to check".
- **Portfolio dashboard** — period-filtered KPIs (open / closed / fix rate / attempts per period), top-3 hot projects, daily bugs/tasks flow charts, category efficiency bars. See your portfolio at a glance.
- **Markdown bugs** — every bug lives in `docs/bug-reports.md` of the affected repo. SQLite is the source-of-truth, the MD file is a 2-way-synced LLM-readable view. Severity, category, append-only event log per bug.
- **Cross-repo requirements** — `REQ-NNN.md` exchange between client ↔ server ↔ microservice. Sender writes the ask, recipient writes the receipt, the app handles file movement between repos. No GitHub Issues, no email threads.
- **Peer channels** — two repos at the *same* level (client ↔ client, server ↔ server, or servers in two different products) exchange through `docs/InOutBox/`: an outbox you write, an inbox the app fills, and a shared folder for two-sided agreements. Requirements only work downhill, where one side owes the other an answer; between equals nobody does, so `declined` is a normal answer and the channel carries agreements, handovers and notes instead of demands. Peers are connected deliberately — a shared role opens nothing.
- **Contributor mode** — a helper works in your repositories with their own install on their own machine. You switch a repository to shared mode, approve the helper's join request, and from then on tasks, done items and bugs travel through git, merge by id, and carry their author. Each install issues ids from its own number band, the helper takes your rules as they are, and nothing is ever force-pushed or pushed to `master` / `main`.
- **Project graph** — visualize a project as a 1-hop graph: server in the center, repos and connected microservices around it. Click any node to navigate. Built on Cytoscape.
- **Multi-environment deploy** — generate Docker + GitHub Actions deploy pipelines per environment (prod / staging / test / any custom name) with native GitHub Environments integration and per-secret role/scope flags.
- **Deploy report** — portfolio-wide view of every deploy environment across all repos in one screen (domains, branches, image tags, secret counts), grouped by project. Click any row to jump straight to that environment's setup.
- **Secret bundles** — reusable, locally-encrypted sets of secret values (the SSH / DB / npm keys you reuse across servers). Enter them once, then apply to any repo's or deploy environment's GitHub secrets instead of re-typing per repo. AES-256-GCM at rest, key in the OS keyring — no master password.
- **Tasks (todo.md / done.md)** — each repo has an append-only completion log auto-tagged with versions. Universal data grid: filter, sort, persist preferences per tab.
- **Activity timeline** — multi-source events (bugs, tasks, syncs, deploys, repo renames) across the entire portfolio. Date-range / kind / repo / search filters.
- **Templates** — per-language seeds for `.gitignore`, `.gitattributes`, deploy YAML, CLAUDE.md sections. Customize once in the app, sync into every project.
- **PAT in OS keyring** — your GitHub token goes into the OS keyring (Windows Credential Manager, the Secret Service on Linux, the Keychain on macOS), never SQLite, never `.env`, never a plaintext file.
- **Single .exe, ~19 MB** — Tauri v2 + WebView2. No Electron bloat. No daemon. No telemetry. The only background network call is the update-checker pinging GitHub Releases once on startup; everything else is on your explicit action.

![Bugs tab — per-repo bug list with severity, category, status workflow and per-bug attempts counter](docs/screenshots/repo-bugs.png)

![Tasks tab — todo.md as a sortable, filterable grid with priority, status and release-version columns](docs/screenshots/repo-tasks.png)

![Project architecture graph — server in the center, clients and connected microservices around it (dashed edges for cross-project microservices)](docs/screenshots/project-graph.png)

![Deploy environments — master list of per-repo deploy targets (prod / staging / test, any custom name)](docs/screenshots/repo-deploy-master.png)

![Deploy environment drill-down — per-secret role flags (BUILD / DEPLOY / RUNTIME) and per-env include/override controls](docs/screenshots/repo-deploy-detail.png)

![Requirements Sync — cross-repo REQ flow between client ↔ server ↔ microservice, with sent / responded statuses and one-click confirm](docs/screenshots/requirements-sync.png)

## Tech Stack

- **Framework** — Tauri v2 (Rust backend + WebView2 frontend, single-binary distribution)
- **Frontend** — SvelteKit + Svelte 5 + TypeScript
- **Backend** — Rust: SQLite via `rusqlite`, file I/O for sync, the OS keyring (Windows Credential Manager / Linux Secret Service / macOS Keychain) via `keyring`
- **GitHub API** — `@octokit/rest` (called directly from the JS side, never proxied through Rust)
- **Graph** — Cytoscape.js with concentric layout, theme-aware
- **i18n** — Russian (default) + English, ~850 type-safe keys, no runtime dependency
- **Autoupdate** — `tauri-plugin-updater` with Ed25519 signing; Gitea Actions builds packages for GitHub Releases

## Getting started

### Install

> Builds are **Windows x64, Linux x64 and macOS** (Apple Silicon and Intel).

**Windows**

1. Download `Solo.Dev.Hub_<version>_x64-setup.exe` from the [Releases page](https://github.com/SgonnovDmGit/solo-dev-hub/releases)
2. Run the installer.
3. **First launch may show a Windows SmartScreen warning** ("Unrecognized publisher"). Authenticode code-signing is on the v2.0.0 roadmap. Until then: click "More info" → "Run anyway".

**Linux** (Ubuntu 22.04+ or another distribution with WebKitGTK 4.1)

- `.deb`: download the `…_amd64.deb` asset from the [Releases page](https://github.com/SgonnovDmGit/solo-dev-hub/releases) and run `sudo apt install ./<file>.deb` (apt pulls in the system libraries).
- AppImage: download the `…_amd64.AppImage` asset, `chmod +x` it and run it (needs `libfuse2`).
- The token is kept in the Secret Service (GNOME Keyring or a compatible keyring), so a desktop session with an unlocked keyring is expected.

**macOS**

1. Download `…_aarch64.dmg` (Apple Silicon) or `…_x64.dmg` (Intel) from the [Releases page](https://github.com/SgonnovDmGit/solo-dev-hub/releases), open it and drag Solo Dev Hub into Applications.
2. **The build is not notarized yet** (Apple signing is on the v2.0.0 roadmap), so the first launch is blocked. Open it once through System Settings → Privacy & Security → "Open Anyway", or run `xattr -dr com.apple.quarantine "/Applications/Solo Dev Hub.app"`. Updates install without this step.
3. git: the app finds Homebrew's git (`/opt/homebrew/bin/git` or `/usr/local/bin/git`) or the Command Line Tools one (`xcode-select --install`). The token is kept in the login Keychain.

**Git.** Contributor mode and requirement exchange between separate installations need Git 2.38 or newer on each machine (Ubuntu 22.04 ships 2.34: install a newer one from `ppa:git-core/ppa`). Everything else works with an older Git.

### First-time setup

1. **Generate a GitHub Personal Access Token** at [github.com/settings/tokens](https://github.com/settings/tokens) with these scopes:
   - `repo` — full repository access (read your repos, manage Actions secrets)
   - `workflow` — required for the deploy automation
   - `read:user` — read your profile info
2. Open Solo Dev Hub → **Settings** (cog icon) → paste the PAT → save. The token goes into the OS keyring — never on disk in plaintext.
3. **Set your workspace root** — Settings → Workspace. This is the directory under which the app expects your repos to be cloned (e.g. `C:\Users\You\Development\`).
4. Click **🔄 Sync** in the sidebar. The app fetches your repo list from GitHub.
5. **Organize**: drag repos into projects in the sidebar, or click a repo to assign a role (server / client / microservice / landing / tool / etc.).

![Settings — GitHub PAT in OS keyring, appearance, workspace and repository templates](docs/screenshots/settings.png)

### Daily flow

- **Sidebar** shows your projects → repos. Click a repo → tabs for Bugs / Tasks / Done / Changelog / Deploy / Secrets / Stats.
- **Add a bug** via "+ Add bug" — instantly committable in `docs/bug-reports.md` (the MD is a view; SQLite is the SoT).
- **Dashboard** (📊 in the sidebar) — portfolio-wide KPIs filtered by period and projects.
- **Timeline** (📅) — chronological event feed across the whole portfolio.
- **Deploy** — click on a deploy-capable repo → Deploy tab → set up environments + secrets → generate Dockerfile + workflow with one click.

## Development

### Prerequisites

- Node.js v18+
- Rust (via [rustup](https://rustup.rs))
- Microsoft C++ Build Tools (Tauri requirement)
- WebView2 Runtime (pre-installed on Windows 11)

### Local

```bash
npm install
npm run tauri dev          # local dev with hot reload
```

### Tests

```bash
cargo test --manifest-path src-tauri/Cargo.toml --lib  # default Rust suite
# Full Linux CI suite. Git-heavy tests can take much longer on Windows.
cargo test --manifest-path src-tauri/Cargo.toml --lib -- --include-ignored --skip db::migrations::tests::export_fresh_schema_db
npm test                            # frontend (Vitest)
npm run check                       # svelte-check
```

### Production build

The owner sends the same annotated tag to GitHub and Gitea. Gitea builds all four targets and verifies the signed update packages before publishing to GitHub Releases. A manual Gitea run rehearses the build without publishing.

```powershell
& ".\scripts\release.ps1" -Check
& ".\scripts\release.ps1" -Version X.Y.Z -Description "Release description"
```

The full release runbook (key rotation, CI troubleshooting, hotfix flow) — [docs/RELEASING.md](docs/RELEASING.md).

### Contributing

Start with [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — the layer map, the load-bearing design decisions and why they were made, and the cross-repo requirement flow. Database schema, ER diagram and per-table notes live in [docs/schema/](docs/schema/); per-feature deep dives in [docs/flows/](docs/flows/).

### AI rules

`CLAUDE.md` (gitignored) carries the in-project AI rules. The app's "Sync to ~/.claude/CLAUDE.md" feature installs a thin always-on core (file formats, versioning, commit conventions) into your user-level Claude Code config, plus the workflow-heavy rules (cross-repo requirements, announcements, api.md contract, phase workflow, release lifecycle) as on-demand `sdh-*` skills in `~/.claude/skills/` — they surface only when relevant instead of loading every session. The same skill content syncs into each repo's `docs/sdh_skills/`, so any AI agent (not just Claude Code) can read it. Per-project CLAUDE.md sits in each repo's root.

## Roadmap

**Shipped**

- **v1.26.10** *(2026-12-28)* — if a shared repository becomes public, SDH stops sending documents there until the owner agrees. The owner's InOutBox links reach participants by themselves, and repositories whose edit chronology was stuck catch up again.
- **v1.26.9** *(2026-12-28)* — background sync rests when nothing has changed: no Git processes for quiet projects. Edit chronology no longer stops for good on old history, and environment secrets turn off only after GitHub removes them.
- **v1.26.8** *(2026-12-26)* — a missing folder or an unreadable document no longer costs tasks or bug edits. Contributor mode works with the Git that ships with macOS, and GitHub access uses only the token saved in SDH.
- **v1.26.6** *(2026-12-25)* — InOutBox delivers published requests and replies without switching the sender's branch. Sync identifies Git rules that hide new documents and asks before removing them.
- **v1.26.5** *(2026-12-24)* — enrolled contributors recover their project and role without reapplying. Builds run on Gitea Actions; updates still come from GitHub Releases.
- **v1.26.4** *(2026-12-20)* — shared Sync uses the saved SDH token. Join requests and approvals retry in the background without a separate Git sign-in.
- **v1.26.3** *(2026-12-17)* — retry failed join requests in the background, keep Sync controls in place and accept ordinary receipts for the current announcement text. Server-only projects no longer need an admin client to receive practices.
- **v1.26.2** *(2026-12-17)* — send a join request from the repository card before joining a project. Owners see requests as soon as the branch is fetched. Unrelated requirements can sync while older copies remain disputed.
- **v1.26.1** *(2026-12-13)* — browse rule proposals and save decisions without waiting for Git. Delivery continues in the background, and a global auto-accept setting can override repository modes.
- **v1.26.0** *(2026-12-12)* — a Center holds one repository and can open a two-way peer channel with any other repository. Setup is covered in the in-app Help.
- **v1.25.4** *(2026-12-11)* — quieter startup, Rules open without waiting for Git, and unfinished bug imports can be retried from the Bugs tab.
- **v1.25.3** *(2026-12-10)* — contributors can see the owner's project structure without cloning every repository. Connected projects can exchange approved requirements. Shared sync checks UTC chronology in the background and supports large documents.
- **v1.25.2** *(2026-12-02)* — shared sync resumes interrupted UTC activation, recovers manual Git edits and deletions at their original author time, and repairs diverged branches through ordinary sync and pull.
- **v1.25.1** *(2026-11-29)* — UTC chronology activates after a fresh successful owner sync. Shared branches converge without publishing personal commits, the Dashboard stays usable during startup sync, and automatic rule approvals retry failed receipts without losing the decision.
- **v1.25.0** *(2026-11-28)* — UTC chronology for the shared sync: a committed edit-clock ledger, fleet-wide activation protocol, and UTC-LWW resolution give shared files the time axis they never had — the REQ ping-pong is proven converged, fleet bug deletion finally propagates, and rule proposals can be auto-decided by the machine after every sync pass.
- **v1.24.6** *(2026-11-23)* — remote truth reaches a pending or contributor install's checked-out branch, so a join approval arrives by sync with no manual pull; the owner's skill-approval receipts reach contributors; a stale remote can no longer roll back a versioned task header (`remote_file_stale`); a re-dropped `.ack` marker survives the trip to the owner and is judged by what its author saw, not commit ancestry.
- **v1.24.5** — a diverged shared branch no longer deletes work its tip never held: the detached republish is three-way now (merge-base decides), a skill under an open proposal is held until the owner's decision, and the peer mirror only retracts deliveries this install actually made. A corrupt `.git/index` names its own repair.
- **v1.24.4** — a task row deleted on one side stays deleted on oscillating histories (the merge-base decides), and a current branch holding your own unpushed commits no longer carries them to origin: the sync commit rides the remote tip instead.
- **v1.24.3** — an approved join request commits and pushes itself to the dev branch instead of waiting for the owner's next sync.
- **v1.24.2** — the `tool` role pairs horizontally and `landing` counts as `client` for peer links; a contributor's `.approved` marker actually becomes a rule proposal the owner sees.
- **v1.24.0** — a diverged shared branch merges itself when the merge is clean (the manual Merge button remains for real conflicts); the codex mirror reaches contributor installs under the same `share_specs` flag.
- **v1.23.0** — clone a repository with no local folder straight from the app; `docs/superpowers/` specs travel to contributors; a contributor's rule edit becomes a proposal the owner decides on; all cross-repo channels share the `docs/InOutBox/` layout; announcements get per-participant acknowledgements; `.approved`/`.conflict` markers stay out of git.
- **v1.22.1** — a join request shows on the Participants tab without a repo switch; native macOS window chrome; a Linux clone is found when its folder case differs from the GitHub name.
- **v1.22.0** — macOS builds (Apple Silicon and Intel); a sync button on the repository screen; the owner sees when a participant last pushed; shared mode in organization repositories; a mark on rules whose canon moved after your edit.
- **v1.21.0** — removing repositories the current token cannot see; a better merge base for shared task files; the close button stays in a narrow window on Linux.
- **v1.20.0** — contributor mode: a helper with their own install works in the same repositories; tasks, done items and bugs travel through git and merge by id.
- **v1.19.0** — a Rules screen: which rules were changed, where an edit came from, settling two repos that handed one rule back differently; Linux builds (AppImage and .deb).
- **v1.18.0** — an approved rule edit is never lost silently; sync problems in the interface language; the rules compressed to less than half (19 skills, a new one for starting a project).
- **v1.17.0** — rules deliver themselves: an applied rule reaches every agent on save and on startup, and an agent's edit travels back from its own copy; peers can be linked only to equals.
- **v1.16.0** — the second half of the help screen: cross-repo links, deploy, and the AI agent contract; a revision of the working rules (18 role-scoped skills, a new one on debugging); the task-event leak stopped.
- **v1.15.0** — channels between equals: two repositories on the same level exchange through `docs/InOutBox/`, links created explicitly; number registries in every outgoing channel.
- **v1.14.0** — operations tasks: classes of no-code work that never block a release, and a Type column in the task lists.
- **v1.13.0** — the in-app help screen: the onboarding core (quick start, project setup, bug workflow), ru/en.
- **v1.12.0** — a skill for splitting development across several AI agents by role, plus release-workflow fixes.
- **v1.11.x** — the Codex: a publishing project type that broadcasts a svod of practices to consumers along role lanes.
- **v1.10.0** — contributor documentation: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) and a generated SQLite schema reference ([`docs/schema/`](docs/schema/), tbls — ER diagram plus a page per table).
- **v1.9.x** — the AI rule set moved from always-on instructions to 12 role-scoped on-demand skills; auto-commit now respects `.gitignore`; sync moved off the UI thread; cross-repo requirement teardown hardened.
- **v1.8.0** — Reports section: portfolio deploy report and secret-push audit, with CSV export.
- **v1.7.0** — workflow automation: auto-sync on a timer, auto-commit of synced cross-repo files, requirement auto-close via `.impl.md`.
- **v1.6.0** — deploy secret values persist between sessions, encrypted at rest.
- **v1.5.0** — UI component splits (project detail and secrets panel).
- **v1.4.x** — internal refactor milestone: the Rust command layer and TypeScript bindings split into per-domain modules.
- **v1.3.0** — reusable encrypted secret bundles: enter SSH / DB / npm values once, apply to any repo or deploy environment.
- **v1.2.0** — portfolio deploy report with drill-down; `.gitattributes` managed template.
- **v1.1.0** — verdict rollback for bugs (↩ reopen on confirmed/rejected).
- **v1.0.0** — public launch (2026-05-18), MIT-licensed open source.

**Next**

- **v2.0.0** — Windows Authenticode code signing (removes the SmartScreen warning), read-only API viewer + client/server compatibility matrix.

Per-release detail lives in the [Changelog](Changelog.md); the day-to-day task list is kept locally and is not part of the repository.

## Support development

The app is free and ad-free. If it saves you time, consider supporting development:

- **Boosty** — [boosty.to/sgonnovdm/donate](https://boosty.to/sgonnovdm/donate) (RUB / cards / СБП)
- **TON** — `UQA-0I3SN2vw8F2ZzEoOTXT36-ToF0mu4Yp4_6pVmsR_dI0S`

Or use the in-app About screen — one-click links and copy-to-clipboard for the TON address.

## License

[MIT](LICENSE) © 2026 Sgonnov D.A.

Built with [Tauri](https://tauri.app), [SvelteKit](https://kit.svelte.dev), and AI assistants.
