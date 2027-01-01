# Changelog

Format: [Keep a Changelog](https://keepachangelog.com/). Russian version: [Changelog.ru.md](Changelog.ru.md).

## [Unreleased]

Update the owner first, then the participants. Until a participant updates, the owner's letters keep moving, but the participant's own check of the repository can stay blocked.

### Added
- The owner can move a participant to another branch or remove them on the Participants tab. Task and bug numbers stay with the login: nobody else gets the range of a removed participant, and they get it back if they return. Everything they sent stays and still counts as theirs. Removal waits until the remaining participants run 1.26.11 (T-000358).
- SDH says why letters of a shared repository wait: the folder is on another branch, is behind GitHub or has commits that were not pushed, the history is still being read, a participant runs an old version or their branch is gone. A manual sync says it at once, the repository's status line once the reason has lasted a whole round of auto-sync (T-000362).

### Fixed
- Checking a long history no longer holds the repository for minutes. The history is read while syncs and letters use the repository, and the answer is remembered, a refusal too. In a repository with two thousand commits every check used to take it for almost three minutes, now for a few seconds (T-000361).
- A folder without local changes that is only behind GitHub is brought up to date at once instead of waiting for the check. Letters are not put into a folder that is behind (T-000361).
- Auto-sync comes back to a repository another operation held, once, as soon as it is free. It also no longer skips the exchange because the background check has just fetched the same branches (T-000360).
- A participant's branch deleted or renamed on GitHub no longer stops the exchange for everybody else. The Participants tab shows it (T-000359).
- Edits made while resolving a merge no longer block a shared repository for good: a renumbered task or a rewritten line counts as an edit made at the time of the merge. What a person has overruled in the owner's branch with a merge does not come back. A record that a merge dropped returns if it is still in somebody's branch (T-000364).
- Several lines with one number in `done.md` or `todo.md` are kept when SDH puts the file together. They used to disappear from the result, and the check then refused it (T-000364).
- A line whose time nobody can prove keeps the owner's version instead of stopping the whole repository (T-000364).

## [1.26.10] — 2026-12-28

### Changed
- Announcements are no longer copied to the old folders of shared repositories (`server-announcements`, `microservice-announcements`). Copies already there disappear when their exchange closes (T-000336).
- The window loads content only from the app itself and connects only to the GitHub API (T-000342).

### Added
- If a shared repository becomes public on GitHub, SDH stops sending tasks, bugs, requirements and other documents there until the owner agrees. The status line offers to keep sending; participants wait for the owner's decision. Switching shared mode off meanwhile sends only the removal of `.sdh/`, not local commits (T-000345).
- The owner's InOutBox links between shared repositories reach the participants by themselves: they no longer have to be repeated on every computer. A participant gets a link only when both repositories are already in their SDH; the names are not published. Links made by hand stay, and a link removed by hand does not come back until the owner links the pair again (T-000351).

### Fixed
- A new link between peer repositories appears in the project at once. The list used to wait for a check of all published branches, and background events kept discarding the result (T-000350).
- Edit chronology of a shared repository starts over even if old journals of files deleted long ago are left in it. SDH used to refuse its own update because of them, whatever version the participants ran (T-000355).
- New editions of the owner's rules reach `dev` again. A participant's SDH published the journals of these rules without the rules themselves, and the owner's delivery was then refused on every sync. The owner's local branch also returns to the published one when only a decision on an outdated rule proposal is left in it (T-000354).
- A working folder no longer stays behind GitHub for good because of edit-clock files that were never committed. When the documents have no local edits, the published clocks replace the local ones; a copy stays inside `.git` (T-000353).
- A local branch returns to the published one when the journals of the same edits differ only in the random marker of the installation. Such a branch used to move further ahead on every sync, although the documents were identical (T-000356).
- Before publishing a merged branch SDH lists its files with one Git command instead of starting Git for every shared file: in a large repository that was several hundred processes in a row (T-000356).
- Text with a dollar sign in a project's description is no longer lost in `CLAUDE.md` (T-000342).
- Writing deploy files reports every file that could not be written instead of only success (T-000342).
- A project name that leads out of its folder, such as `../..`, is refused: a codex or an API copy could have been written over other files (T-000342).
- Deleting the local `.git` of a repository no longer freezes the window (T-000342).

## [1.26.9] — 2026-12-28

Update every installation of a shared project. Chronology that has to start over waits until the owner and all contributors run 1.26.9.

### Changed
- With many shared repositories, long histories are no longer read again on every sync. A finished check now releases its memory (T-000352).
- Background checks of shared repositories no longer run Git when nothing has changed. SDH asks GitHub about all repositories in one request, runs at most three checks at a time and gives way to a manual sync. The first check of a long history starts far fewer Git processes (T-000347).
- Auto-sync waits the configured interval after a run ends. On a large portfolio a run took longer than the interval, so the next one started at once and Git never rested. Files synced by the run are committed together at its end (T-000347).
- Auto-sync skips projects where nothing has changed since the last complete run: no files, commits, pushes, links or rules. A full check still happens every four hours, and a manual sync always runs in full. `CLAUDE.md` and `docs/project.md` are no longer rewritten when their text is the same (T-000347).
- After a start, auto-sync waits for the first reading of long histories instead of going over the same projects several times (T-000347).
- Before a database upgrade SDH saves a copy next to it and applies each step completely or not at all. If the upgrade fails, a window explains what happened instead of the app closing silently (T-000338).
- Screens read the database without blocking the window (T-000341).

### Fixed
- Edit chronology no longer stops for good on old history. It starts from the published files: where the branches disagree and history gives no answer, the owner's version is kept, and tasks and bugs only a contributor has are preserved. Unchanged refusals are not recalculated every time, and the Participants tab shows the reason and progress (T-000348).
- On a large portfolio the first check of a long history no longer starts over again and again because other repositories pushed its progress out of memory. SDH also uses less memory (T-000348).
- A working folder accepts published chronology even if the mirror has already put the same files there uncommitted. Files that differ are still left alone (T-000348).
- A local branch that drifted away from GitHub because of old SDH commits returns to the published one when those commits add nothing to it. The previous tip stays under `refs/sdh/replaced/` (T-000348).
- Leftover chronology of read receipts no longer blocks the move to the compact format (T-000348).
- Old edit-clock files left in a working folder after the move to the compact format are removed when Git already has them. They held fresh copies of API documents and made every sync slower (T-000347).
- A local `dev` that is far behind no longer overwrites newer chronology. While the owner worked on another branch, a sync could return a contributor's branch to an older format (T-000348).
- Rules and the codex are delivered again in projects where the chronology started over: the first change of such a file used to be held for good (T-000348).
- A linked Git worktree whose folder was deleted no longer stops the chronology of its repository (T-000348).
- An ordinary `git pull` or a release merged with `--no-ff` no longer stops the edit chronology of a shared repository (T-000349).
- One document that an older SDH published without its journal no longer stops the chronology of the whole repository while every branch holds the same version (T-000348).
- While a long history is still being read, the Participants tab shows the progress instead of asking for a sync that would not help (T-000348).
- An old unsent SDH copy of a participant's branch no longer blocks delivery with a merge conflict nobody can resolve (T-000348).
- The Sync screen no longer stays on "Syncing..." while repositories are being checked (T-000347).
- Turning off an environment override or excluding a secret takes effect only after GitHub has removed the environment secret. Previously SDH showed it as off while deploys kept using the old value (T-000337).
- Switching repositories quickly on the Secrets tab no longer shows or sends secrets to the wrong repository (T-000340).
- An automatic commit stops after two minutes if a Git hook or signing prompt never returns. Previously sync could hang until a restart (T-000339).
- A Windows build started from a path with a lower-case drive letter no longer opens a blank window. The interface build checks its own result and fails instead of packing a broken one (T-000347).

## [1.26.8] — 2026-12-26

Version 1.26.7 was tagged but never published: its Linux package could not be built. All its changes are listed here.

### Changed
- Release builds survive brief GitHub outages: the Linux packaging tools are downloaded before the tests, with retries and pinned checksums, and a failed packaging step is repeated (T-000346).

### Fixed
- A missing repository folder or an absent `docs/todo.md` no longer deletes open tasks and their history. A missing folder is not recreated, and a missing `docs/bug-reports.md` no longer archives confirmed bugs. A `docs/todo.md` that is not UTF-8 is left alone, and an unreadable line no longer deletes the task it names (T-000331).
- `docs/bug-reports.md` with an unreadable row, such as an unescaped `|`, is left unchanged and the bug list shows what to fix. Previously the row was silently replaced from the database, losing the status and comment (T-000332).
- Sync no longer reports an error when project links may not be published to a private repository. Nothing is published in that case, as before (T-000322).
- The folder picker on a repository card opens in the folder already assigned to that repository (T-000320).
- Contributor mode works with Git 2.38 and newer, including the Git that ships with macOS. With an older Git, SDH names the version it needs, and ordinary repositories keep syncing (T-000327).
- The Sync screen no longer shows requirements as new or pending while their repository is busy. A pair that could not be checked is marked "Not verified" (T-000333).
- A manual sync names the repositories that were busy and repeats itself once they are free (T-000334).
- Cloning, switching contributor mode off and requirement exchange between installations now use only the GitHub token saved in SDH (T-000324).
- A contributor's remote requirements are delivered by automatic sync, and one repeated sync is enough for all routes. Previously the GitHub check expired before the next automatic run (T-000344).

## [1.26.6] — 2026-12-25

### Fixed
- InOutBox delivers documents from the owner's and contributors' published branches without switching the sender's branch. One Sync can publish a request or reply and deliver it to a ready recipient. If the source is unavailable, delivered copies stay in place (T-000319).
- Shared repositories check Git's effective ignore rules before publishing InOutBox files. A confirmed repair removes only the exact user rules shown in the warning (T-000321).
- Release publication follows the GitHub draft by ID and checks the result of interrupted uploads without repeating a write (T-000329).

### Changed
- Removed the read-only owner project summary from repository cards and the project's Connections tab. The assigned project and role remain visible (T-000330).

## [1.26.5] — 2026-12-24

### Changed
- Release builds run on Gitea Actions. Packages and signatures are verified before publication to GitHub Releases. The update channel stays the same (T-000326).

### Fixed
- If an enrolled contributor's repository appears under Unassigned, SDH restores its project and role after verifying the owner's data. No new join request is needed. Existing assignments and unrelated projects with the same name are preserved (T-000316, T-000325).
- The open repository and sidebar now update after recovery. A requested Sync continues when the project is ready, even after a restart, without turning on automatic sync (T-000317).
- Linux build containers now reap orphaned Git processes during testing and packaging (T-000328).

## [1.26.4] — 2026-12-20

### Fixed
- Shared Sync and enrollment read and publish on GitHub using the saved SDH token, without a separate Git sign-in (T-000323).
- Retry a join even when the first read fails. Record approval without waiting for the network, show it as pending until publication, and apply an existing enrollment without submitting another request (T-000318).

### Notes
- Live verification with two installations using only SDH tokens follows the release (O-000020).

## [1.26.3] — 2026-12-17

### Fixed
- Deliver Codex practices only to matching repository roles. Projects without an admin client sync quietly. Pending private topology approval stays in the owner's project instead of appearing as a failed file update (T-000315).
- Retry a requested join after a failed Git publication without a second click. Wait for the selected branch to save, show the fetched roster and keep Sync available to enrolled contributors without a local project (T-000314).
- Count ordinary announcement receipts for the current text without requiring a commit trailer. A stale marker or an undelivered branch cannot acknowledge a revision (T-000312).
- Keep repository actions in place while syncing. The Sync tooltip shows the current stage. A manual join check now reports Git access failures (T-000314).
- Refresh join requests after background fetch, clear the pending notice upon enrollment and skip unrelated owner locks during branch checks (T-000314).

## [1.26.2] — 2026-12-17

### Fixed
- Resume delivery after shared history verification without another click. Keep disputed REQ copies on their respective branches without blocking unrelated requirements (T-000309, T-000311).
- Recover task edits without restoring unclocked headings from old transport copies (T-000311).
- Check large activation indexes in batches so Windows can accept verified shared history (T-000311).
- Show enrolled participants' versions from their own fetched branches, not an older copy on the owner's branch (T-000311).
- Include the connected server in the same Git sync for local server–microservice REQ delivery (T-000309).
- Keep old or unverified announcement acknowledgements from triggering merge warnings or closing an announcement through its outbox copy (T-000312).
- Keep REQ closure quiet while shared history is still being verified, and explain current REQ and announcement behavior in the help (T-000308, T-000310).
- Save an explicit confirmation of the sender's REQ revision and resume closure when the shared recipient's history is verified (T-000310).
- Publish join requests from the verified remote branch even when the helper's checkout is detached, and only report them as sent after publication (T-000313).
- Let a helper send a join request from the repository's Sync button without waiting for project assignment, shared history verification, or the portfolio sync (T-000313).
- Refresh the owner's join requests as soon as Git fetches them and show the current stage of a manual project sync (T-000313).

## [1.26.1] — 2026-12-13

### Fixed
- Browse rule proposals and save decisions without waiting for Git. Background delivery resumes once the checkout can safely adopt the published chronology; acceptance receipts travel with the accepted rule text (T-000307).
- Back up stale, untracked chronology markers automatically so they no longer block adoption of verified shared history (T-000307).
- Start pending rule deliveries before portfolio-wide checkout maintenance and keep them running across batches of shared history verification (T-000307).
- Read shared history and clock journals in size-bounded Git batches to reduce rule delivery time on Windows (T-000307).

### Added
- A global Auto-accept rules setting overrides repository modes while enabled and preserves them when turned off.

## [1.26.0] — 2026-12-12

### Added
- Create a Center with one repository and link it to any other repository through the existing peer channels. The in-app Help covers setup and exchange (F-000047).

### Notes
- A move into a Center cannot split an already published shared project. Leave the repository in its current project and link it to the Center instead. Shared Centers require Solo Dev Hub 1.26.0 or newer.

## [1.25.4] — 2026-12-11

### Fixed
- Rules open and reset to bundled text without waiting for startup Git; checkout copies update in the background (T-000304).
- Routine waits for shared chronology are not reported as sync or bug-save errors. Open views refresh when verified data arrives, and Refresh retries an unfinished bug import (T-000303, T-000305).

### Changed
- Shorten shared repository toggles and remove passive help and warning lines; keep publication consent and proposal decisions available (T-000302, T-000305).

## [1.25.3] — 2026-12-10

### Added
- Contributors can view the owner's project parts and connections, including repositories that are not cloned locally, without changing their local project assignments or sync targets (F-000046).
- Connected project servers can approve a remote-only REQ route in Connections and exchange requests, receipts, and sender-confirmed closures through their own `sdh/req-exchange` refs without cloning the other repository or enabling shared mode (F-000046).
- A shared project owner can approve publication of the exact topology metadata to its verified private GitHub anchor in Connections, separately from REQ delivery (F-000046).
- Enrolled contributors can review and approve exact REQ drafts and replies for a verified public shared route in Requirements. Unapproved edits stay local rather than entering public source history or the exchange (F-000046).

### Fixed
- After the first verified task import, newly received tasks appear in the timeline with their author's name.
- After sending a join request, a participant sees that it is awaiting approval. Owners can see published requests while their local `dev` checkout catches up. The request disappears once the owner's branch records the approval.
- Large shared documents can activate UTC chronology and sync with their original Git edit timestamps.
- Whole-file edit clocks now hash the bytes Git stores, including when a working copy contains mixed line endings.
- Remote REQ routes can be revoked and reopened regardless of the size of their consent and revision history. Revocation clears the published Markdown. Manually closing a request on a reopened private shared route preserves implementation markers from the previous consent (F-000046).
- Revoking an unpublished shared REQ route leaves an opaque marker on the owner branch. Reopening a previously used private lane requires a fresh edit before an old draft can be sent (F-000046).
- Shared sync preserves verified paragraph and section deletions, including a single occurrence of a duplicate heading, without discarding a later explicit re-add (T-000293, T-000296).
- Shared sync keeps detached transport commits from replaying stale copies over newer edits. Equal journals no longer reject independently verified row edits or allow unverified changes to structure (T-000299).
- Upgrading a shared repository preserves a verified task edit previously delivered from a diverged owner checkout. A clean checkout can adopt the updated chronology while keeping its local Git history.
- When a local Git commit includes a shared task and private source code, sync can deliver the verified task edit with its original time while keeping the source code and commit ancestry local.
- Closing a local shared REQ removes only copies of the sender-confirmed revision and its verified replies and markers. Independent edits survive, and shared cleanup can retry after a rejected push (T-000298).
- The Rules header distinguishes pending proposals, automatic decisions, and reasons requiring attention from rule-text conflicts, and opens the matching proposal view (T-000297).

### Changed
- Shared repositories check and deliver verified UTC chronology in the background, independently of ordinary project auto-sync. The Participants tab reports the current outcome instead of offering a separate activation action (T-000295).
- Shared repositories switch to compact edit-clock paths in one checked atomic update once every enrolled writer has declared 1.25.3 or later on its own branch. If the server blocks the atomic update, background checkout and import continue on re-verified v2 refs while the upgrade retries. Existing v2 clocks and deletions are preserved; a missing activation origin is replaced only when independent Git history proves the data (T-000294).
- At first activation, shared copies with identical committed content and no recorded author edit keep their existing bytes. Their first authored change carries its original UTC time. SDH also recovers legacy Windows text clocks when it can match the stamped line endings to the committed file, preserving the original time.
- Upgrading an existing repository keeps API contracts delivered by the source before sharing began. A local edit superseded by that delivery on every branch carrying the edit can no longer roll the contract back.

### Known limitations
- Conflicting initial copies and historical hashes that cannot be matched are reported with the affected path.

## [1.25.2] — 2026-12-02

### Fixed
- Shared sync can retry interrupted chronology activation without publishing leftover worktree files as authoritative state. On retry, it recovers committed deletions using the original author time rather than the time of a later sync copy (T-000291, T-000292).
- Shared sync repairs already published stale content and clocks using Git edit history. If an activation stamp masks a real edit, the owner waits for compatible writer versions on both the canonical and enrolled branches, then publishes chronology v2 with the repaired pairs (T-000292).
- Chronology recovery preserves proven legacy moves from Todo to Done without treating sync time as completion time. It reads large document histories in bounded batches (T-000292).

## [1.25.1] — 2026-11-29

### Changed
- Shared repositories enable UTC chronology automatically after a successful fresh owner sync once all published versions meet the existing gate (T-000288).

### Fixed
- Successive local edits to the same value within one second keep the newest edit or deletion. When the working tree defers a merge, shared edits can still publish on the fetched tip without overwriting either history (T-000276, T-000290).
- Once the clock-path gate opens, contributors use the same journal layout as the owner. Disabling shared mode removes the protocol and tracked edit clocks along with the other shared metadata (T-000283).
- The Dashboard remains usable during the first portfolio sync. Rule delivery and repository reconciliation run in order in the background (T-000289).
- Shared sync fast-forwards clean linked worktrees and merges verified transport-only histories without publishing personal commits. It asks for a manual merge only when it confirms a conflict (T-000290).
- Announcement acknowledgments still travel through Git, but their validity depends on the reader and the announcement revision, not the file's edit clock (T-000278).
- Chronology activation waits for converged owner and participant branches; publishing is tied to verified branch tips and cannot recreate a deleted owner branch (T-000288, T-000290).
- Clocked REQ merges retain the winning whole document, and task imports retain composed reopen decisions and the author of clock-only changes (T-000276, T-000281, T-000285).
- Rule auto-approval rechecks manual competitor bindings without blocking UI database reads, and failed receipts are visible while they await retry (T-000287, T-000289).
- Clock files with ambiguous legacy names move to separate validated paths once all writers support the new names. Mixed-version sync holds collisions without sharing or discarding either artifact's clocks (T-000283).
- Automatic rule approval prepares identical proposals together and preserves pending receipts across retries. Proposal counts refresh after sync and decisions (T-000287).
- Incoming task imports use the text, edit clocks, and author history from the same Git commit. A dirty working copy no longer causes a false close or reopen (T-000285).
- A valid deletion clock takes precedence over local confirmation when a bug row is absent. The deletion also reaches participants who never saw the confirmation (T-000284).
- Shared document merges honor deleted headings and notes without disturbing surviving notes. Both input orders use the same skeleton when no valid structure stamp exists (T-000282).
- Task reconciliation compares stamps only when they match the actual row text. Row moves and checkbox changes use their own clock keys (T-000281).
- Removing an unknown approval marker rejects paths and filesystem aliases of a live rule's marker. The neighboring rule text is left untouched (T-000286).
- Far-future stamps now freeze the affected value, including deletions. Sync holds conflicting copies instead of picking one or reviving a row from the database (T-000280).
- A damaged or missing required edit-clock ledger holds its shared file back too. Sync reports the affected path instead of importing or publishing the content without its clocks (T-000279).
- When Git calls the shared-file driver during merge, rebase or cherry-pick, the driver reads edit clocks from the commits that supplied the file. If it cannot identify the inputs or read the required clocks, it reports the reason and leaves its output file unchanged instead of silently using legacy rules (T-000277).
- After chronology activation, reopening a task or deliberately restoring earlier file content is no longer mistaken for a stale copy just because its bytes match Git's merge base. A truly stale incoming snapshot is still held back before fast-forward (T-000276).
- Shared repositories receive the owner's chronology protocol together with the edit clocks. Activation preserves matching stamps found only on a participant branch. A corrupt or unsupported protocol now blocks the sync instead of silently switching merge rules (T-000275).

## [1.25.0] — 2026-11-28

### Added
- **UTC chronology for the shared sync — the time axis shared files never had (T-000265–T-000268, T-000273, T-000274).** The root cause of the three fleet symptoms (rolled-back todo edits, stuck skill approvals, REQ receipts never arriving) was structural: branches without common ancestry since 2026-11-01, a positional resolver, last-WRITER-wins instead of last-CHANGE-wins. The release builds the missing axis: a committed edit-clock ledger `.sdh/edit-clocks/` per shared file (sha-bound stamps, tombstones that never garbage-collect, quarantine for far-future stamps), a fleet-wide activation protocol `.sdh/protocol.json` with a one-time baseline stamping, UTC-LWW resolution in `merge_by_id` and for whole-file shared paths (REQ/InOutBox) — the REQ-018 existence ping-pong is proven converged in e2e. Pre-activation nothing changes: stamps are written but inert. Flow: `docs/flows/contributor-mode.md`.
- **Rule proposals can be decided by the machine (T-000264).** New per-repository setting `rule_proposals_mode` (default `auto`): after every sync pass the post-pass sweep accepts every conflict-free proposal with no owner click — through the very same decide machine the click uses, same CAS, same receipt, same canon write. A conflict — differing texts of one rule across the portfolio, or the canon moved since the proposal's base — stays manual forever, as does every legacy proposal without a base hash. The header chip counts manual-actionable proposals, carries the persisted auto-decided counter and turns red on conflicts or blocked receipt publications; the mode toggle lives next to the specs switch. Flow: `docs/flows/rule-proposals.md`.

### Fixed
- **Fleet-wide bug deletion finally propagates (T-000268).** A bug hard-deleted on one install was silently restored by every other install's mirror reconciliation — deletion had no transport. Disappearing rows now leave tombstones in the edit-clock ledger, and a tombstoned row is deleted from every database with its events cascaded. Guards keep the legacy restore when the file is absent, the ledger entry is missing, or the stamp is quarantined. Flow: `docs/flows/bug-tracking.md`.
- **A stuck `.approved` marker is removable from the app (T-000263).** The "marked but no such rule" issue used to be fixable only by hand-deleting the file on every install. The issue toast now carries a "Delete marker" action with confirmation — the canon is re-checked under lock so a marker whose rule did arrive is refused, and the rule copy next to the marker is never touched.
- **Review hardening of the chronology contract (post-review fixes).** Three confirmed review findings fixed before shipping: the ledger union now orders ties totally over `(t, src, h, del)` — commutativity held only while timestamps differed; MD↔DB clock consumption is inert until the owner activates the fleet, as specified; the auto-decider fails closed when any repo of the portfolio scan is unreadable instead of treating a partial scan as proof of no competition. The remainder of the review is filed as v1.25.1 tasks.

### Tests
- 1059 Rust (`cargo test --lib`) on Windows — one channel-timing test in the untouched `skills` module flaked once under the full parallel load and passes isolated; the activation-gate test needed a version-independence fix (it assumed a pre-1.25 binary). The change's git-spawning e2e ran by hand: the fleet bug-deletion round-trip (~20 min), the auto-mode proposal round-trip with an idempotent re-sweep (~8 min), the REQ-018 existence ping-pong convergence — the rest of the ignored suite runs on the Linux CI. 231 vitest, svelte-check clean.

## [1.24.6] — 2026-11-23

### Fixed
- **A pending or contributor install now merges remote truth into its checked-out branch (T-000262).** A pending helper whose own branch is the main one got no recipients at all — no merge, no request transport — and a contributor without an auto-commit branch hit the same wall, so an approved join only ever landed after a manual `git pull` refreshed the worktree `.sdh/project.json`. A pending install now always carries the main branch as a recipient (the request rides it), and the checked-out main branch is always a merge target regardless of the recorded own branch, so the approval arrives on the next sync by itself. Flow: `docs/flows/contributor-mode.md`.
- **The owner's skill-approval receipts reach contributors (T-000261).** The proposal/decision catalogs were read from the local `dev` ref only, so a stale or blocked local branch hid the owner's receipt — the proposal never resolved and the skill hold never lifted. Catalog readers now union the local and remote-tracking refs, fold by effective version and resolve same-name receipts by the effective-version sha (conflicting receipts fail closed); every reader and writer of the catalogs shares the union and an ancestry gate, so a receipt written against an unseen proposal revision cannot be answered with the wrong base. Flow: `docs/flows/rule-proposals.md`.
- **A stale remote can no longer roll back a versioned task-file header (T-000260).** `##` headers merged flat three-way without provenance, so an install syncing an older copy of `todo.md` read it as "theirs renamed" and reverted the newer header (d_lemma_admin's version headings kept returning to stale text while entity rows survived). Headers now get the same per-key merge base as entities; a separate stale gate closes the `ours == base` blind spot where merge-ort hands the file to theirs without ever calling the driver — a remote tip carrying timeline-older content is refused as `remote_file_stale` instead of merged, and the repair is a detached republish on the remote tip by the publishing role. The merge driver reads the remote commit from `GITHEAD_<oid>` for history-aware merges and falls back to the flat path (`merge.sdh.recursive = sdhflat`) inside recursive inner merges. Flow: `docs/flows/contributor-mode.md`.
- **A re-dropped `.ack` marker survives the trip to the owner.** Two transport defects hid each other: the no-op merge probe skipped any merge whose predicted tree equalled HEAD — but a remote delete-then-re-add lands on that same tree, so the foreign commit carrying the fresh marker was never merged; merge-ort's endpoint resolution then let the local deletion win because the remote's re-add ended at the base blob. The probe now passes only when every remote-only commit is signed by this install (`SDH-Participant:` trailer), and after a clean merge any shared path the remote touched since the merge base and still holds is adopted into the worktree so phase B records it.
- **Ack markers are judged by what the author saw, not by commit ancestry.** A marker travelling between branches through sibling plumbing commits can never descend from the body's own commit, so ancestry-based freshness flagged delivered markers as stale `VersionConflict`s — including the fresh one a revision reset is supposed to carry. A committed marker now counts when the add-commit signed by its own key (`SDH-Participant: <reader>`) carried the body's current blob in its tree; an uncommitted marker is fresh by construction. Flow: `docs/flows/cross-repo-announcements.md`.

### Tests
- 982 Rust (`cargo test --lib`) on Windows; the change's git-spawning e2e ran by hand — body-revision marker reset across the shared branch, helper-push auto-merge (v7), every-participant marker wait, stale-vs-sibling marker provenance, remote re-add adoption — 5 tests, ~56 min; the rest of the ignored suite runs on the Linux CI. 38 vitest on the touched shared-mode utils, svelte-check clean, `cargo fmt --check` clean.

## [1.24.5] — 2026-11-19

### Fixed
- **A diverged shared branch no longer deletes work its tip never held (T-000257, T-000258).** The detached republish a current branch gets when it carries foreign commits used to be a flat local-vs-remote diff: everything remote-only was deleted (a helper install erased delivered REQ bodies from both LenSA inboxes, the peer then re-printed its own side — the ping-pong of v1.24.4 dogfood) and every stale local byte overwrote newer remote state (the `todo.md` ghosts). The detached commit now runs through the same three-way planner as branch plumbing: the merge base decides what is a stale copy, a legitimate re-add after a shared deletion, remote-only foreign work (never touched), or a genuine local retraction (still deleted). Existing blobs publish by object id with their entry mode — clean/EOL filters never run a second time; a skill file whose owner-branch login has an unresolved rule proposal on dev is held before the whole matrix, released by the decision receipt with the matching `decided_rev`. Mirror pruning of the peer channel now consults a local delivery ledger (`peer_channel_deliveries`) so only what this install actually delivered — and whose bytes still match — is ever retracted. Flows: `docs/flows/contributor-mode.md`, `docs/flows/peer-channels.md`.
- **A corrupt `.git/index` names its own repair (T-000259).** Any sync issue carrying git's index-corruption signature now appends a repair hint — find the real index path with `git rev-parse --git-path index`, move it aside, `git reset` — instead of the raw `bad signature 0x00000000 / fatal: index file corrupt` alone.

### Tests
- 966 Rust (`cargo test --lib`) on Windows; the change's git-spawning tests ran by hand (three-way planner matrix, remote re-add, proposal holds, delivery-ledger backfill, mode/symlink preservation, corrupt-index hint). The rest of the ignored suite runs on the Linux CI. No frontend diff; `cargo fmt --check` clean.

## [1.24.4] — 2026-11-16

### Fixed
- **A deleted task row no longer resurrects on oscillating histories (T-000255).** The per-entity merge base picks the last state both file histories shared — the tail of their longest common subsequence, where absence counts as a state. Absence is fungible, so when a row had already been deleted and re-added (three times in LenSA's T-500053), the LCS aligned absences that were unrelated to each other and ended on one — the merge then saw the deleted row as a one-sided addition and kept it. An absent LCS tail is ambiguous (a stale copy vs a deletion vs a genuine re-add after a shared deletion — indistinguishable in row history), so the row's base now comes from the file at the real merge-base: present there makes the deletion newer knowledge and it stands; absent — or no merge-base — makes the addition newer and the row survives. Reported via handoff from the LenSA client.
- **A current-branch sync no longer publishes the user's own unpushed commits (T-000256).** The "only our sync commits get pushed" guard covered every non-current recipient branch, but the checked-out branch was pushed as a whole — a helper working straight on `dev` watched their unfinished code ride `origin/dev` on the sync commit's tail (LenSA's `2d6ac92`, before the local test run ended). A current branch holding foreign local-only commits is now never pushed: the shared state goes out as a sync commit built plumbing-side on the `origin/<branch>` tip — parented on it, carrying only the shared-path diffs of the local tip — and pushed by sha (`<sha>:refs/heads/<b>`). The local branch keeps everything and converges through the next sync's merge pass; a moved remote defers the whole attempt, and nothing is committed when the shared paths already match. Flow: `docs/flows/contributor-mode.md`.

### Tests
- 957 Rust (`cargo test --lib`) on Windows — one timing-sensitive test in the untouched `skills` module flaked once under load and passes isolated; the change's git-spawning e2e (remote-tip publish over foreign commits, ~17 min) ran by hand, the rest of the ignored suite runs on the Linux CI. No frontend diff; `cargo fmt --check` clean.

## [1.24.3] — 2026-11-16

### Fixed
- **An approved join request publishes itself (T-000254).** Approving a helper's request wrote `.sdh/project.json` and deleted the request file, then waited for the owner's next sync to commit and push it — while the request itself had travelled to the dev branch the moment it was filed. With auto-sync off (the default), an approval could sit local indefinitely: DmLab2026's did, until a manual pull+commit+push. The approval now commits the structure and the request deletion to the dev branch and pushes right away, through the same fast-forward/plumbing path the share switch-off uses; a diverged branch, a moved ref or a refused push is reported as "approved, it rides the next sync" and flagged `push_failed` instead of pretending. Flow: `docs/flows/contributor-mode.md`.

## [1.24.2] — 2026-11-15

### Changed
- **The `tool` role pairs horizontally; `landing` counts as `client` (T-000250).** Peer-channel equality used to demand the same role AND the same project kind, so a utility repository — horizontal by nature — could only ever link to another tool in the same kind of project. A `tool` on either side of the pair now skips both comparisons, a `landing` is normalized to `client` (landing↔client and landing↔landing pair, still within one project kind), and `other` keeps refusing everything — including a tool. Peer links stay explicit owner-declared connections; the guard only decides which candidates the dialog offers. Flow: `docs/flows/peer-channels.md`.

### Fixed
- **A contributor's `.approved` marker actually becomes a proposal (T-000253).** Since v1.23.0 the marker collection ran over the render list, which excludes contributor- and pending-role checkouts — so on the one install where the whole feature matters, `.approved` never reached `propose_up` and no proposal ever rode the transport. The collection now scans every repository with a local checkout, a contributor's or pending helper's marker opens a `rule_proposals` row (a pending helper's waits for the approval before it travels), proposal sides count when a conflict decides whether all sides were read and whether it is still live, and the conflict-resolution screen finds contributor sides again. Live case: DmLab2026's two-day-old markers on `sdh-release-closure` and `sdh-debugging`.

### Tests
- 956 Rust (`cargo test --lib`) locally on Windows, plus the change's git-spawning tests run by hand (new e2e marker→proposal→owner list, contributor-checkout sweep); the rest of the ignored suite runs on the Linux CI. 223 vitest, svelte-check clean, `cargo fmt` applied.

## [1.24.1] — 2026-11-13

### Fixed
- **Linux memory footprint is roughly halved (T-000249).** The WebKitGTK DMABUF renderer idled at ~600 MB RSS on its own — the whole app ~1 GB against ~160 MB on Windows — worst on virtualized GL. On Linux the app now sets `WEBKIT_DISABLE_DMABUF_RENDERER=1` before the webview starts, measured ~963 → ~497 MB on the helper's VM. A user-provided value wins; setting `=0` restores the renderer (the variable is removed entirely, since WebKit checks presence, not value).
- **A `.deb` install now says how it updates (T-000252).** The in-app updater only replaces AppImage launches, so a package-installed app silently never found updates — and offered no hint why. The About card detects a non-AppImage install and honestly reports "installed as a system package — update via apt/dpkg" with a link to the releases page.
- **The release pipeline can no longer ship a half-empty updater manifest (T-000251).** v1.24.0's `latest.json` went out without the Linux key after the ubuntu leg died — valid JSON, a silent "no update" for every Linux install. A final `verify-updater-manifest` job now asserts every platform key (signature + URL) once the whole matrix lands; a missing leg fails the run loudly, and `docs/RELEASING.md` documents the catch-up path through `linux-build.yml`.

### Tests
- 950 Rust (`cargo test --lib`) locally on Windows — the linux-gated env-var test joins the suite on the Linux CI run. 223 vitest, svelte-check clean, `cargo fmt --check` clean.

## [1.24.0] — 2026-11-11

### Added
- **A diverged shared branch merges itself when the merge is clean (T-000248).** Two installs writing to the same dev branch legitimately diverge, and every divergence used to stop at `needs_manual_merge` — one manual Merge click per repository, every time. The sync now merges a truly diverged **current** branch itself: `git merge` runs through the registered id-driver with an explicit flag contract (`--ff --no-squash --commit --no-autostash`) that user git config cannot rewrite, lands the merge commit on the branch and pushes it in the same pass. A contributor's auto-merge carries the `SDH-Participant:` trailer so the owner's "Last send" sees it. The manual gate stays exactly where it belongs: a real textual conflict aborts the attempt, verifies the checkout restored (HEAD, index, bytes) and reports the conflicting files; a git refusal reports its reason; an unrestorable attempt halts the whole repo pass rather than mutating a tree it cannot trust. Dirty shared files still defer the attempt to the next sync, non-current branches are never auto-merged, and a two-parent merge is never mistaken for the app's own linear commit. Flow: `docs/flows/contributor-mode.md`.
- **The codex mirror reaches the contributor (T-000247).** `docs/codex/` stayed gitignored even in a shared repository, so a participant install — which knows no codex connections and can never mirror a svod locally — never received it (the billing report). The folder now rides the same `share_specs` flag as `docs/superpowers/`: on, the managed `.gitignore` drops the codex line and the owner publishes the mirror on the shared dev branch (main-role pathspec only — a contributor receives but never commits it); off, the line is restored and nothing new travels, while already published content keeps its history. Before every publish the inbox root is prepared: entries outside the full set of connected codex names are swept, and any preparation failure excludes the codex from the commit with a diagnostic instead of letting stray files into the shared tree. A contributor install never sweeps — with no connections of its own the set cannot resolve, and the delivered mirror is left alone. Flow: `docs/flows/codex-broadcast.md`.

### Tests
- 950 Rust (`cargo test --lib`) plus this change's git-spawning tests run locally on Windows — 6 shared-mode e2e (auto-merge, real-conflict gate, non-current merge protection, dirty-defer, driver merge-by-id, codex transport) and 9 `merge_or_abort` unit tests; the rest of the ignored suite runs on the Linux CI. 223 vitest, svelte-check clean.

## [1.23.0] — 2026-11-10

### Added
- **A contributor's rule edit becomes a proposal the owner decides on (T-000241).** Until now an `.approved` hand-back in a shared repository either silently lost to the owner's canon or replaced it outright. A contributor's edit is now applied locally at once and carried to the owner as a proposal file on the shared dev branch; the owner's accept or reject travels back as an immutable receipt the contributor's app lays over its proposal. The Rules screen gains a **Proposals** tab: the owner sees the queue with diffs against the canon and decides (CAS-checked against the exact version seen — a newer version never inherits an older decision), and the contributor sees sent/unsent state, the owner's resolution and a withdraw action. A canon that moved between the decision and its application lands the acceptance in an explicit conflict the owner resolves by hand, receipts publish idempotently and confirm from origin rather than the local push, and every unfinished step resumes after a crash or an app restart. New Tauri commands: `list_rule_proposals`, `list_rule_acceptances`, `decide_rule_proposal`, `withdraw_rule_proposal`, `resolve_rule_acceptance_conflict`. Flow: `docs/flows/rule-proposals.md`.
- **Shared mode can carry `docs/superpowers/` per repository (T-000243).** Specs, plans and mockups lived outside the shared path set, so a contributor never received them. A `share_specs` flag on the repository (on by default, settable before shared mode is switched on) puts the whole folder into the shared pathspec for both roles; the owner publishes it in the trusted structure file and a contributor takes it from there. Only the owner may toggle it — the same trust check as the shared-mode switch.
- **A repo without a local folder can be cloned on demand (F-000045).** The repository screen's sync button offers to clone the repo into a user-picked folder (new Tauri command `clone_repo_to`), binds the folder to the repo and then runs the usual sync.
- **The Participants tab shows each install's app version (T-000190).** Every install publishes `.sdh/app-versions/<login>.json` on the shared dev branch next to its sync commits, so the owner can tell at a glance who runs an old build. "unknown" marks an old binary or a missing/malformed file — never a guess.

### Changed
- **Announcements ride the InOutBox transport with per-reader acknowledgements (T-000245).** An announcement is no longer written straight into the recipient's repository and acknowledged by deleting the file — that model could never say WHICH reader of a shared branch had seen it. The author's agent now drops `ANNOUNCE-NNN_<slug>.md` into its own `docs/InOutBox/outbox/<recipient>/`, the sync mirrors it into `docs/InOutBox/inbox/<sender>/`, and a reader acknowledges with an empty `….ack/<key>` marker — its login in a shared repo, the repo's canonical name otherwise. The app carries markers back (union, per key), resets them when the body's bytes change, judges a shared marker by commit ancestry so a late merge cannot turn an old read into an ack of a new revision, and — once every expected reader from the live roster has acknowledged — removes the body and the whole `.ack/` group on both copies. For shared recipients the legacy `server-announcements/` and `microservice-announcements/` folders keep working as a projection and a migration source under a compile-time dual-write gate; leftover files migrate byte-identically into the new layout and a closed pair's projection retires instead of resurrecting. Flow: `docs/flows/cross-repo-announcements.md`.
- **Cross-repo REQs move to the unified InOutBox layout (T-000190).** The hierarchical requirement folders (`docs/backend-requirements/`, `client-requirements/<client>/`, `microservice-requirements/<ms>/`, `server-requirements/<server>/`) migrate into `docs/InOutBox/outbox/<peer>/` on the sender and `docs/InOutBox/inbox/<peer>/` on the recipient — the same lanes the peer channels already use. The sync migrates a legacy pair as one logical step: identical files deduplicate, divergent same-name files stay in place under a `MigrationDiverged` issue, a failed move rolls back and the legacy pair keeps syncing until it is clear. Close markers are now kind-aware — a `.done.md` can never tear down a REQ and a `.impl.md` never closes a NOTE — and receipts still flow from the recipient's inbox back to the sender's outbox. Auto-commit covers `docs/InOutBox` and stages tracked deletions of emptied legacy folders.

### Fixed
- **Hand-back markers no longer leak into git tracking (T-000244).** The `.approved` markers and `.conflict` reason files sat beside the rule copies under `docs/sdh_skills/`, so a sync could commit them into the shared tree. The shared pathspec now excludes them, and a contributor's checkout removes rule copies a previous version rendered without tracking before a fast-forward could trip on them.

### Tests
- 1188 Rust on the Linux CI run of `4891f61` (`cargo test --lib -- --include-ignored` — the 127 git-spawning tests run there); macOS runs the fast subset. 223 vitest, svelte-check clean.

## [1.22.1] — 2026-11-08

Contributor-mode dogfood patch: the owner's Participants tab sees a new join request without a repo switch, macOS gets its native traffic lights, and a Linux clone whose folder case differs from the GitHub name is found again.

### Changed
- **`sdh-phase-workflow`: a conditionally visible element is counted on live data.** A UI element shown by role, permission or state gets a Verification item saying how many items on the owner's data show it and how many hide it. Retro of v1.22.0: the shared-mode switch showed on every foreign repository, and nobody counted before the owner looked.

### Fixed
- **The Participants tab stayed stale until a repository switch (T-000239).** A join request or a structure update arriving on sync did not reach the screen, because the details loader keyed on a role/status/mode signature that such updates never touch. It now follows every shared-state refresh.
- **macOS window chrome (T-000240).** On macOS the window uses the native overlay title bar — traffic-light buttons on the left, our own min/max/close buttons hidden, content shifted clear of the buttons. Windows and Linux are unchanged.
- **A Linux clone is found when its folder case differs from the GitHub name (T-000242).** The workspace scan matched the remote URL in `.git/config` case-sensitively, so `server_airouter` never matched `Server_Airouter` and the repo stayed without a local path. GitHub owner/repo paths are case-insensitive; the match now ignores case.

### Tests
- 956 Rust (+4 over v1.22.0's 952: case-insensitive remote-URL scan ×2, contributor approves own-but-not-followed rules; 127 spawn `git` and run in CI only). 206 vitest (+1 in 21 files: shared-state refresh identity), svelte-check clean. Numbers from `067c5c7`.

## [1.22.0] — 2026-10-25

macOS builds, and contributor mode after its first days of real use: a sync button on the repository screen, a visible sign that a participant stopped syncing, organization repositories, and a mark on rules whose canon moved.

### Added
- **macOS builds (T-000125).** Releases now ship `.dmg` for Apple Silicon and Intel, and both update themselves like the Windows and Linux builds. The token is kept in the macOS Keychain. An app opened from Finder finds Homebrew's git before the system one, so a Mac without the Command Line Tools no longer gets the "install developer tools" dialog on start. The build is ad-hoc signed, not notarized: the first launch goes through System Settings → Privacy & Security → "Open Anyway" (README). A "macOS build" workflow tests and builds an Intel `.dmg` on every push to `dev`.
- **Sync button on the repository screen (T-000235).** A repository in a project syncs its project; a repository without one is checked for shared mode, as the sidebar does, which may link it to a project. Before, a helper who opened a shared repository had no way to sync it from there.
- **See whether a participant still syncs (T-000237).** The owner's **Participants** tab shows each participant's last push — the newest sync commit of that install on their branch or on the owner's dev branch. On the helper's side a shared repository says so when auto-sync will not run for it (the global switch or the project's flag is off, or the repository has no project), with an **Enable** button. Found dogfooding: a helper went three days without syncing and nobody saw it.
- **Shared mode in an organization's repository (T-000227).** The structure file is trusted when its main is the repository owner or, now, an administrator of the repository by the GitHub API. The app checks the rights from the JavaScript side on every sync of such a repository, so a revoked admin stops being trusted on the next sync. The shared-mode switch shows to the owner and to administrators only.
- **"Canon updated" mark on the Rules screen (T-000213).** A rule you edited keeps your text when a new build brings a new canon; the rule now says so and leads to the diff against the new canon. Saving the rule again clears the mark. Edits made before this version count from its first launch.

### Changed
- **Repository folder row (T-000236).** The path fills the free space up to the action buttons instead of stopping at 40 characters, and the folder button is a highlighted "…" attached to the path field.
- **`sdh-phase-workflow`: an end-to-end test starts from the user's real state.** A test of a user flow begins where the user is at that step (an existing checkout, a branch already switched, an empty list), taken from the Verification steps. Retro of v1.20.0 + v1.21.0: two defects of contributor mode slipped past end-to-end tests that started from the state the code expected.

### Fixed
- **The window froze for seconds when switching repositories.** Opening a repository asked whether git is available, and that check spawned git on the UI thread; on Windows one spawn measured 0.7–7.8 s. The check and the two untrack commands now run off the UI thread and reuse the git found at start. Found at this release's smoke.

### Notes
- The macOS and new Linux builds are checked after the release, by the owner's decision: the Intel `.dmg` in a macOS VM and the Linux update on the helper's install (O-000006). CI builds both and runs the fast test set on macOS. Organization repositories are covered by an end-to-end test on a local remote; no real organization was tried.

### Tests
- 952 Rust (+41 over the 911 of v1.21.0: participants' last push, admin trust, canon records, git candidates per OS); 127 of them spawn `git` and run in CI only. CI runs 951 on Linux in 33 s (one test is Windows-only) and the fast 825 on macOS in 19 s. 205 vitest (+18 in 21 files: sync target, auto-sync hint, admin re-run, switch visibility), svelte-check clean. Numbers from `7d9918d`; the later freeze fix adds no tests.

## [1.21.0] — 2026-10-20

Tail of contributor mode: a helper's install can drop the owner's repositories it no longer sees, shared merges pick a better base, and the Linux window keeps its close button.

### Added
- **Remove repositories the current token cannot see (T-000233).** An install that once used another person's token kept all of that person's repositories, and they could only be deleted one by one, typing each name. After the sidebar **Sync** the app now lists the repositories the current token does not see and offers to remove them. Repositories without a local folder are pre-selected; those with a folder show the path and are not. Removal deletes only the app's record: files on disk and the repository on GitHub are not touched. "Not now" remembers the list, and the dialog comes back only when a new repository joins it. An empty list from GitHub offers nothing.

### Changed
- **A contributor is not told about the owner's repositories it never cloned (T-000231).** The project a helper's install builds from the owner's structure lists every repository of the project, and each sync warned "no local path" for the ones the helper does not work in. Those warnings are gone; the owner's own repositories and ordinary projects still get them.

### Fixed
- **The close button stays in a narrow window (T-000215).** On a window narrower than 1240 px the titlebar buttons show icons only, with their tooltips, and the window controls never shrink. On Linux, with its wider fonts, the close and minimize buttons fell off the edge at about 1100 px.
- **Repositories without a project are listed when there is no project yet (T-000215).** A fresh install with repositories and no projects showed only "No projects yet": the no-project group was drawn only next to a project. It is now always drawn, open while there is no project.
- **Shared task files merge against the right base (T-000226).** A commit into another participant's branch merged `todo.md`, `done.md` and `bug-reports.md` against one guessed version of the whole file. When the same file content recurred three times in both histories, a deleted row could come back or a re-added row could be lost. Each differing row now gets its own base, the last state of that row both histories held.
- **A hand-back from a checkout that was away does not overwrite a later owner edit (T-000214).** A rule edit handed back from a repository folder that could not be read while the owner saved or reset the rule was taken up later and replaced the owner's newer text. A hand-back marker older than the owner's last save or reset is now set aside, like any superseded hand-back.

### Notes
- Checked live on Linux: the token survives a restart, and a `.deb` updates itself (a candidate install updated to the published 1.20.0). The repository-removal dialog has not yet been seen on a real install with another person's repositories (O-000005).

### Tests
- 911 Rust (+10 over the 901 of v1.20.0: per-row merge base, stale hand-back, quiet foreign repositories). 125 of them spawn `git` and are now ignored by default (T-000234): a git process costs about 0.2 s on the owner's Windows machine and one end-to-end test starts about 650, so the full set took 20–40 minutes there. `cargo test --lib` runs the other 786 in about 45 s; CI runs all of them on every push to `dev` (910 on Linux in 38 s, one test is Windows-only). 187 vitest (+10 in 19 files: the removal candidates), svelte-check clean. Numbers from `fc15d29`.

## [1.20.0] — 2026-10-20

A helper can now work in your repositories with their own copy of Solo Dev Hub on their own machine. Tasks, done items and bugs travel through git and merge by id. The helper takes your rules as they are.

### Added
- **Contributor mode (F-000044).** The owner switches a repository to shared mode in the repo card. The app then commits `docs/todo.md`, `docs/done.md`, `docs/bug-reports.md`, REQs, announcements and `docs/InOutBox/` into the repository, and writes the project structure to `.sdh/project.json`.
  - **Joining.** A helper adds the repository and picks their own branch. Their sync sends a join request. The owner approves it on the new **Participants** tab, and the helper's install becomes a contributor. It creates the project locally from the structure, so the helper does not set anything up by hand. A helper with no project yet starts the join with the sidebar **Sync** button (T-000230).
  - **Sync.** Each sync fetches, fast-forwards and imports what arrived as the truth, with its author. Then it commits the shared files to every recipient branch and pushes without force: the owner commits to their dev branch and each participant's branch, a contributor to their own branch and the owner's. `master` and `main` are refused at every layer.
  - **Merge by id.** A git merge driver (`merge=sdh`) merges the three task files by id. The status further along wins, fix attempts take the maximum, a deletion beats a status-only change. Branches that diverged in code show "manual merge needed", and a **Merge** button runs `git merge origin/<branch>`.
  - **Numbers.** Each install issues ids from its own band for every prefix: the owner below 500000, participants from 500000 in steps of 100000. The bug button explains why it refused when the band is not available.
  - **Trust.** The structure is trusted only when its owner is the repository's owner on GitHub. The owner's dev branch is pinned on first accept, and a changed one waits for the helper's confirmation. The copy on the owner's dev branch at origin wins over a stale copy in the helper's work tree (T-000229).
  - **Rules.** A contributor takes the owner's `docs/sdh_skills/` as their canon. The Rules screen marks those rules "owner's canon" and locks them.
  - **Switching off** removes `.sdh/` from every branch, and the helper's repository becomes ordinary again.

  Migration v34 adds the shared-mode columns to `repositories`; `docs/schema/` regenerated. The sidebar marks shared repositories, the Timeline gets an author filter, and Settings explains that a helper needs a classic token with the `repo` scope. Flow: `docs/flows/contributor-mode.md`.
- **Global rules for shared repositories.** The global section tells agents to take new ids only from their install's band and to merge shared files through the app. A shared repository's `CLAUDE.md` names the owner, the dev branch and the band. `sdh-project-start` notes that the app commits the task files there.

### Fixed
- **Auto-commit no longer fails on an ignored folder that holds tracked files (T-000228).** The ignore check said "not ignored" for such a folder, but `git add` refused it, and the whole commit failed. The folder is now skipped and the rest commits.
- **Task descriptions follow `todo.md`.** An edited description, effort or priority in `todo.md` was not mirrored to the app.
- **Bug rows inside HTML comments are ignored.** The example row of the `bug-reports.md` template sits in an HTML comment but was parsed as bug B-001, so every fresh repository started with a phantom bug.

### Notes
- Live check on two machines (Windows owner, Ubuntu helper, one private server repository): switching shared mode on, the join request, the approval and the helper becoming a contributor with band 500000 all passed. It found three defects, fixed in this release (T-000228–T-000230). The rest of the live list is checked in real work (O-000004): tasks and bugs travelling both ways, concurrent edits, manual merge, branch protection, a pull request, contracts, switching off, the rules canon, an AppImage update.
- Known limit: the merge base for a branch commit is chosen per file, not per entity. Rare histories that repeat the same file content three times can resurrect or drop a line (T-000226, v1.20.1).
- On Linux, `apt install` does not reinstall a candidate `.deb` that carries the same version number; use `dpkg -i`.

### Tests
- 901 Rust (+279 over the 622 of v1.19.0: the git layer and its master/main guards, the merge driver, the structure's trust rules and pin, bands, plumbing and import, an end-to-end suite of two installs over one bare remote including the stale-work-tree join; 1 ignored: the schema-export generator), 177 vitest (+53 in 18 files: shared-mode helpers, bug refusals, the followed-rule lock), svelte-check clean. Numbers from `53adb9c`.

## [1.19.0] — 2026-10-19

The rules get a screen of their own: which rule was changed, where an edit came from, how to settle two repos disagreeing. And the app now builds for Linux.

### Added
- **A Rules screen (T-000174).** The skills sat in the raw template list under App defaults, with no sign that they are special: nothing showed which ones had been changed, how they differed from the canon, or that an edit there rewrites every repo's copy. Settings → AI rules now opens a screen of its own. The card's summary line reads "Rules: 20 · changed: 4 · conflicts: 0 · copies in 47 repos". The screen lists the 19 skills and the global section and marks the ones that differ from the canon. Each rule has:
  - a diff against the bundled text;
  - an in-place reset;
  - a history of what happened to it: taken up from a repo, saved, reset, superseded, lost, conflict, conflict resolved;
  - its origin, e.g. "taken up from repo X on such a date".

  Migration v33 adds `rule_events` and `rule_conflicts`; `docs/schema/` regenerated. The skills left the App defaults list, and the global section is edited on this screen too.
- **Linux build (T-000210).** CI builds an AppImage and a `.deb` for every release tag, next to the Windows installer, and the same bundles for every push to `dev` as workflow artifacts. On Linux the PAT and the data key live in the Secret Service (GNOME Keyring and compatibles). Before this the keyring library silently fell back to an in-memory store there, so a token would not have survived a restart. The `.deb` was installed on a live Ubuntu 26 and picked up its repositories.

### Changed
- **A hand-back conflict is reported once and can be settled in the app (T-000206).** Two repos handing one skill back with different text used to be refused on every sync, in a toast that lived a few seconds and left no trace. Now the conflict opens once:
  - sync reports it in one line that says where to resolve it, and the repeat passes stay quiet;
  - a `<skill>.md.conflict` file beside each marker tells the agent in that repo why its edit was not taken, so it does not retry;
  - on the Rules screen the owner accepts one side's text or rejects all, and the decision goes into the rule's history;
  - a conflict closes only after every side has been read again, so a repo that is offline for a while cannot be resolved by mistake.
- **Rule toasts stay until closed (T-000211).** "Rules taken up" and "edit deferred" faded after five seconds like any info toast, although a taken-up rule rewrites copies across the portfolio. They now stay until closed. Every toast also got copy and close buttons.
- **Three approved hand-backs joined the canon.** Agents in other repositories handed back one line each, approved by the owner:
  - `sdh-debugging`: an intermittent, order-dependent failure is diagnosed by measuring the shared state at the failure point, not by exclusion bisection;
  - `sdh-release-closure`: closure also closes any open REQ pair with a final receipt that no task depends on any more;
  - `sdh-visual-mockups`: a donor the owner points to is copied in every visible property, and any property not taken is named.

  The bundle now carries these texts, so the forked rows heal.
- **A project without a server is not a sync problem.** A project with no repository in the server role, or none in the client role, is a valid shape. Sync no longer warns about it.

### Fixed
- **Reset re-renders the copies (T-000212).** Resetting a skill in App defaults changed only the database row. The 47 repo copies and `~/.claude/skills` kept the old text until the next sync. A reset now renders everywhere, as a save does. A pending hand-back of the same skill is superseded first, so the same pass cannot bring the agent's text straight back.
- **A done event is dated by its `done.md` day (T-000202).** A task created and closed between two syncs got its done event dated by the sync that first saw it. Over 30 days that was 1527 of 2266 done events, and 1369 of them landed 1 to 30+ days late. A row under a past `## YYYY-MM-DD` heading is now dated by that day. Existing events are not rewritten.
- **Unit tests no longer touch the real data key.** The secret-encryption tests read, and on a fresh machine created, the owner's data key in the OS keyring. They now use a key generated in the test process.

### Notes
- Linux has not yet been probed on a live machine for:
  - the token and secret values surviving a restart;
  - a `.deb` updating itself: v1.19.0 is the first release whose `latest.json` carries a Linux entry.

  The same check found two window defects on Linux: the close button disappears when the window is narrowed, and repositories without a project sit at the very bottom of the sidebar. Both go to v1.20.0 (T-000215).

### Tests
- 622 Rust (+48 over the 574 of v1.18.0: rule events and conflicts, quiet repeat passes, closing a conflict only after every side is read, accept / reject, the rule lock, reset with supersede, the done-event date; 1 ignored: the schema-export generator), 124 vitest (+25 in 14 files: the rule diff, the Rules screen helpers, persistent toasts), svelte-check clean. Linux CI runs the same Rust suite. Numbers from `9b5a9fc`.

## [1.18.0] — 2026-10-17

Rules and sync tell the truth: an approved rule edit is never lost without a word, a sync problem is reported in the interface language, and the rules themselves got less than half as long.

### Added
- **The `sdh-project-start` skill (T-000209).** The new-project checklist and the `README.md` / `CLAUDE.md` / `benchmarks.md` skeletons, together with the tbls setup, sat in the always-on global rules and loaded into every session of every repo. They now surface only when a project or repo is being started. The skill count is now 19.

### Changed
- **Sync problems are reported in the interface language (T-000198).** Sync built its warnings as free English strings in Rust, so a Russian interface showed English toasts, and the same problem could repeat several times in one toast. Each problem is now a code with a subject and an optional target, carried from Rust to the toast and translated in the interface (ru/en), one line per problem, duplicates dropped. A compile-time check and a test keep every code translated. An auto-commit branch that differs from the checkout is no longer a portfolio-wide warning on every sync: it is a state of the repository's settings, and the repository card now says "Auto-commit paused: the repo is on `dev`, configured for `master`".
- **The rules are less than half as long (T-000208).** The rendered text had grown to 203 KB of skills and a 28.6 KB global section, much of it case stories and "paid for by" paragraphs that explain a rule's history instead of stating it. Approved hand-backs were first absorbed into the bundle so the forked rows heal. The texts were then compressed to a dry instruction: 78 KB for 19 skills, 10.1 KB for the global section. Each skill was approved by the owner from a before → after page. Skill descriptions are unchanged, so skills trigger as before.
- **Conditional rules read as conditional (T-000209).** A new "How the rules apply" section in the global rules covers four points:
  - a repo's own `CLAUDE.md` wins over a skill;
  - a step that has a skill starts by invoking it fresh, not from a compaction summary, memory or the previous release's artifact;
  - a procedure the owner can choose — who fixes review findings, who closes, how much ceremony — is a default;
  - an agent stops the processes it started.

  Approving a skill's wording takes a separate reply to the shown block. A retro lesson's default home is the repo or nowhere. Closure lists stray processes left from earlier sessions.

### Fixed
- **An approved rule edit is no longer lost between projects (T-000207).** Hand-backs were collected only from the syncing project's repositories, while the render rewrote rule copies further afield. That included a connected microservice's server repo in another project, the startup, a Settings save, the global-rules button, init docs and auto-sync. A text approved in project B could be overwritten by a sync of project A before anyone collected it. Every path that renders rule copies now goes through one entry point that first collects across the whole portfolio, one pass at a time. Startup collects before the bundle seed. A marker beside a copy that already equals the canon is reported as lost and cleared, with the rule unchanged. A Settings save of a skill supersedes a pending hand-back of the same skill, and both outcomes are named in a toast. A hand-back that stays unresolved (conflict, failed store) keeps its copy through the same pass. Auto-sync reports what it took up.

### Tests
- 574 Rust (+23 over the 551 of v1.17.0, among them portfolio-wide collection before every render, startup ordering against the seed, lost and superseded hand-backs, the rule lock, and sync issue codes; 1 ignored: the schema-export generator), 99 vitest (+13: issue formatting and the translation guard), svelte-check clean. Numbers from `d4efd39`.

## [1.17.0] — 2026-09-02

Rules stop depending on someone remembering to press a button: an applied rule reaches every agent by itself, and an agent's edit travels back the same way.

### Added
- **A rule edit travels back out of the repo that wrote it (T-000205).** Until now delivery ran one way only. An agent that wanted a rule changed had to put its proposal into memory bound to its own project path and wait for the owner to carry the text over by hand — which is how five approved nominations sat for two days in another repository while its implementer went on working from the old rule. An agent now edits the skill **where it already reads it**, in its own `docs/sdh_skills/<name>.md`, and drops an empty `<name>.md.approved` beside it. The next sync takes that text as the new rule, stores it, clears the marker and pushes it everywhere. The marker stands for an approval the owner gave in chat before the file was written; nothing verifies it, so every uptake is reported by name. A copy without a marker stays an output and is overwritten as before, a name the bundle does not know is refused so a stray file cannot become canon, and two repositories handing the same skill back with different text are refused as a conflict rather than resolved by silently keeping the last one. Collection runs **before** anything renders over those files — the other order would destroy the edit at the exact moment it was about to be collected.

### Changed
- **Peers can only be linked to peers (T-000201).** The link dialog listed the whole portfolio unfiltered, so a client could be paired with a server — an exchange that means nothing, since the channel exists precisely where neither side owes the other an answer. Equality is now an exact role match plus a matching project type: role families are not collapsed (an admin client is not the equal of a plain client), and a server inside a microservice project is not the equal of one heading an ordinary product even though both are spelled `server`. Non-equals are no longer listed at all. The check lives in the store as well as the dialog, because a UI filter can be bypassed, and it runs on linking only — revalidating stored pairs would one day sever a live exchange nobody asked it to touch. Nothing is inferred or auto-linked.

### Fixed
- **An applied rule now actually reaches the agents (T-000203).** Saving a skill template wrote a database row and stopped there. The two render targets had unrelated triggers — `~/.claude/skills/` moved only on the global-rules button, each repository's copy only inside a project sync, which runs by itself solely where auto-sync is opted into — so an agreed rule could sit undelivered for days. Saving a skill now renders both, and so does startup when new rule text arrives with a build, which was the same hole for edits that come by upgrade. An unchanged bundle renders nothing and identical files are not rewritten, so a normal launch does no filesystem work.
- **A release header without the `v` prefix is recognised (T-000204).** The grouping parser accepted only `v` followed by a digit, so `## v2026.09.01` grouped its tasks and `## 2026.09.01` silently did not, although both forms are in use. A bare token is now accepted when it carries at least one dot or dash — the separator is what distinguishes a version from prose, so `## 3 things this week` still is not one.

### Tests
- 551 Rust (+18 over the 533 of v1.16.0: rule delivery across the portfolio and the skip-identical-content guard, the hand-back collector with its conflict / unknown-name / no-marker cases, the end-to-end ordering proof through the orchestrator, and the peer-equality rules including a microservice server against an ordinary one; 1 ignored: the schema-export generator), 86 vitest, svelte-check clean.

## [1.16.0] — 2026-09-01

A revision of the working rules and the second half of the in-app help; along the way, a leak of task events that had been accumulating since sync first existed.

### Added
- **Operating-contract sections in the help screen (T-000160).** The second slice on top of the v1.13.0 frame — three groups, thirteen subsections, ru/en. **Cross-repo links**: how the app carries files between repositories, requirements down the hierarchy with their message/receipt pair, channels between equals with pacts, handoffs and notes, one-way broadcast for announcements and codex svods, and why the number registry exists. **Deploy**: environments, the `build` / `deploy` / `runtime` secret roles, reusable encrypted bundles, the portfolio report. **The AI agent contract**: which files the agent reads and which of them are the source of truth, what it may touch in bugs and what the app silently restores, where the rules come from and why editing them in place does nothing — and the honest part, that the contract is opt-in and only the checkable half is checked.
- **The `sdh-debugging` skill (T-000195).** Seven diagnostic lessons that had no home in any skill: reproduce before theorising, narrow the axes for what won't reproduce, a symptom→first-move table for five classes, the operation-order oracle for partial state with no repro, and a reverting own write as the bug surfacing. The skill count is now 18.
- **An always-on rule: an unproven "can't" never narrows the product.** Switching off, deleting or trimming functionality — working or merely planned — on the strength of an unsourced claim is prohibited. An external service's capabilities are checked against its documentation rather than a general impression, and a correction from the owner generalises to the other claims made in the same pass instead of closing just one.

### Changed
- **Retro lessons got four homes instead of one (T-000196).** The "lessons → memory" point in `sdh-retro` named exactly two destinations, both memory, so by the letter of the rule everything went there: a portfolio measurement found 3039 files across 56 per-project silos, none older than five months. The destination is now chosen by reach — the Codex svod, a skill, the repository's `CLAUDE.md`, or memory — and a retro nominates a skill edit rather than making it. All 60 accumulated memories of this repository were sorted: 15 deleted as verbatim duplicates, 11 promoted into a "stack traps" section, 28 moved into skills, 6 deliberately left as memory.
- **37 revisions to the existing skills (T-000188).** `sdh-phase-workflow` gained a "Grounding the spec" section; `sdh-agent-collaboration` gained a broader grounding requirement, the rule that a spec disagreeing with the code is a factual error rather than a fork, parallel per-domain reviewers, and verification of a cited location before reporting a critical finding; `sdh-release-lifecycle` gained four checks in the Analysis stage; `sdh-release-closure` four points of quiet drift; `sdh-visual-mockups` a self-check of the rendered mockup and a terminology check against the app's own i18n. Plus an "Editing a skill" section in the global rules: the owner acks the wording, it is never delegated to a subagent, and only the canonical template counts.

### Fixed
- **A task listed in both files no longer flaps between sources (T-000183).** A row occupying the id slot of both `todo.md` and `done.md` flapped on every sync: the TODO loop saw it in the database as done and wrote "reopened", the next pass the DONE loop saw it as a task and wrote "done" — one phantom event per refresh, forever. The split-state resolution at the end of the function ran only after the events had been written and never stopped the leak. Ids present in `done.md` are now subtracted on the todo side **before** the loops. **Migration v32** collapses what accumulated: on the author's live database 2616 rows were removed — a fifth of the events table, 76 tasks across 16 repositories, one of them holding 90 "done" and 89 "reopened".
- **Editing a template from the UI no longer forks a skill from the canon forever (T-000200).** Saving marked the row as user-owned, and the seeder never touched such a row again — even once its content had become byte-equal to the bundled one. Matching the bundle now clears the mark: an urgent rule change reaches every repository on the next sync, and the following build returns the row to the canon without the owner doing anything.

### Tests
- 533 Rust (+5 over the 528 of v1.15.0: template fork healing and preservation of a real fork, three consecutive syncs with no phantom events, duplicate-id collapse inside `done.md`, migration v32; 1 ignored: the schema-export generator), 86 vitest, svelte-check clean.

## [1.15.0] — 2026-09-01

Channels between equals: two repos at the same level can now exchange with each other, and the app carries the files.

### Added
- **Peer channels — `docs/InOutBox/` (T-000191…194, T-000184…187).** Until now every cross-repo channel encoded a hierarchy in its folder name: a client asks its server, a server asks its microservice. Two repos at the *same* level — client ↔ client, server ↔ server, or two servers in different products — had no channel at all, because REQ only works where there is a **direction of debt** obliging the recipient to answer. The new channel names a direction instead of a role: `outbox/<peer>/` for what you sent, `inbox/<peer>/` for what arrived, `pact/<peer>/` for two-sided agreements. Three kinds of exchange, all proven in the field before being canonised: **PACT** (an agreement, answered with an `.ack.md`, where `declined` is a legitimate answer), **HANDOFF** (an area handed over), **NOTE** (an observation or question). Two new skills — `sdh-peer-channel-send` and `sdh-peer-channel-answer` — carry the rules, including the mandatory per-subject authority line and the hard two-rounds-then-escalate limit. Full contract: `docs/flows/peer-channels.md`.
- **Peers are connected deliberately, in the project's Links tab.** A shared role opens nothing — a channel exists only where you linked the pair, exactly as a microservice is connected. Linking is done in a dialog (pick your repo, search the whole portfolio, already-linked entries marked); unlinking stops the sync and deletes nothing. The **sync screen** gains a "Peer channels" section with per-folder counts and a synced/pending badge, and the generated `docs/project.md` gains a **`## Peer channels`** table — that table is what tells an AI agent whom it may exchange with.
- **Number registries in every outgoing channel (T-000194).** An exchange number lived only in a filename, so closing a pair erased it and `max + 1` would eventually reissue a number the counterpart already had. Each outgoing channel now keeps an append-only `registry.md` — `docs/backend-requirements/`, `docs/microservice-requirements/`, `docs/InOutBox/`. The app never writes or deletes it, which is the entire guarantee: tearing an exchange down removes its files and never its number. Announcements are excluded on purpose — one-way and terminal, nothing refers back to their number.

### Changed
- **Schema migration v31** adds `peer_links`, storing each symmetric pair once (`CHECK repo_a_id < repo_b_id` + `UNIQUE`) so a channel cannot be synced twice per pass.
- **Two live rules corrected under the new channel (T-000186).** `sdh-cross-repo-req-send` no longer claims "a client is never a recipient of requirements" and drops its `microservice → microservice` clause, which the engine never routed; `sdh-cross-repo-announce-send` now marks its cross-repo-write carve-out as a rule of the **vertical** channels, since between equals the model is the opposite — you write only in your own repo and the app carries it.
- **Three working rules from owner-named pain (T-000197).** *Agreed decisions are not reopened* — a decision discussed with the owner and recorded is closed, including when the agent proposed it and the owner accepted; every record names its author, and the consequences of an agreed decision are not anomalies to investigate. *The gate has no authority over the owner* — "ship it" closes any unmet acceptance criterion on the spot, with the risk named in one line and the remainder filed as a task. *The retro records indignation* — a fifth mandatory point captures what irritated the owner, in their own words, and it sets the queue for the process fixes.

### Fixed
- **Auto-commit no longer switches itself on (B-000028, reopened).** The earlier fix persisted `dev` as the auto-commit branch whenever a repo card was opened and the repo had such a branch — so a repo whose working tree sits on `main` reported "expected dev" on every sync, for a setting nobody had chosen. Auto-commit writes commits; it is opt-in, always.
- **Schema documentation could not be regenerated** on a machine where `tbls` was installed via `go install` without a C compiler — its SQLite driver is a stub there. The script header now points at the official release binary.

### Tests
- 528 Rust (+19 over v1.14.0's 509: migration v31 constraints, peer-link CRUD and resolution, the channel engine's mirror / union / teardown / idempotency, two end-to-end sync round-trips, the `project.md` peer section; 1 ignored: the schema-export generator), 86 vitest, svelte-check clean.

## [1.14.0] — 2026-08-12

Operations tasks — a class of non-code work items that never block a code release.

### Added
- **Operations task classes `O-` / `M-` (T-000178…181).** Two new task id-classes capture *операционка* — work to be **done**, not **coded**: `O-NNNNNN` (technical — infra, accounts, access, hand-run config) and `M-NNNNNN` (marketing — announcements, copy, publications). They carry execution context for the AI but are **never release blockers**: they never join `## vX.Y.Z` release grouping and their version is always empty. The **Tasks** and **Done** grids gain a first **Type** column — an icon per row (code `‹/›` / ⚙ technical / 📣 marketing) with a hover tooltip and a select filter. Fully localized (ru/en). The format rules are canonized in the global AI rules that sync to every managed repo, so the AI stops mistaking no-code tasks for release blockers.

### Changed
- **Schema migration v30** rebuilds the `tasks` table so `prefix` accepts `O`/`M` alongside `T`/`F`/`D` (foreign-key-safe rebuild — `task_events` preserved).
- **`sdh-agent-collaboration` — the Implementer now leads closure (T-000182).** The **Test** and **Closure** stages move from the Architect to the Implementer, who holds the full build context (test counts, what actually shipped). The Architect keeps scope/spec and the **next-release plan**, and its result review becomes **optional** (the shared-contract integrity pass stays recommended whenever a shared contract is touched). The tag / master-merge remain user-only. Synced to every managed repo.

### Tests
- 509 Rust (+6 over v1.13.0's 503: migration v30 O/M CHECK + `task_events` FK preservation, O/M parser acceptance + forced-empty version, O/M sync prefix detection; 1 ignored: the schema-export generator), 86 vitest, svelte-check clean.

## [1.13.0] — 2026-08-12

The first slice of the in-app help: a navigable onboarding guide reachable from the titlebar.

### Added
- **In-app help screen — onboarding core (T-000087).** A new `❓ Help` titlebar screen with a two-pane docs layout — a left section tree plus search, and a scrollable content pane with anchored sections. It covers the single-user onboarding path: **Quick start** (what the app is, first run in three steps), **Project setup** (projects, repository roles, workspace root, PAT), and **Bug workflow** (the status lifecycle, what the AI agent may edit vs. what only you do, the ✓-confirmation). Fully localized (ru/en). The frame is built for the full section set — the cross-repo / deploy / LLM-contract sections follow in a later release (content-only, no shell changes).

### Tests
- 503 Rust (unchanged vs v1.12.0 — this release is frontend-only, no Rust touched; 1 ignored: the schema-export generator), 86 vitest, svelte-check clean.

## [1.12.0] — 2026-07-27

A workflow-tooling release: the multi-agent development loop gets its own skill, and several recurring release-process frictions — caught across retros — are fixed at the source.

### Added
- **`sdh-agent-collaboration` skill.** Codifies development split across two or more AI agents by role — Architect (drafts the spec), Implementer (builds to it), Reviewer (verifies the result) — with a recommended default mapping, a spec-plus-an-optional-note handoff contract, a three-pass review loop (spec compliance → shared-contract integrity → code quality), and how retro ownership works across agents. Ships to every managed repo's `docs/sdh_skills/` and surfaces on-demand in Claude Code.

### Changed
- **`sdh-release-lifecycle` — the implementation plan is the AI's own artifact, not a user gate.** The single user-approval gate is spec acceptance; the task breakdown no longer asks for sign-off. Added an **autonomy stop rule** (stop only at a fork the spec doesn't cover — no self-directed pauses), a **stage-10 gate** (the next-release re-estimation must precede the retro), a **bump-class re-check** when scope grows mid-release, and an **anti-loop safeguard** (repeating a step without progress or hitting an unsatisfiable gate → stop and escalate, don't circle).
- **`sdh-retro` reshaped** from six scored points to four actionable-first ones (what worked/didn't, readiness, **what to change in the process**, lessons → memory). The per-user assessment is removed from the formal retro; the retro now saves immediately without a "save?" prompt.
- **`sdh-release-closure` — quiet background dev/build servers before the git block** (their writes dirty the tree and trip the clean-tree guard), plus an anti-loop cross-reference.

### Fixed
- **Rename-replay no longer stalls on an empty destination folder (T-000161).** When a cross-repo rename is replayed and the destination folder already exists but is **empty**, it is now removed and the rename completes (a real merge) instead of reporting a false "collision — manual intervention needed". A genuinely non-empty collision still surfaces the error.

### Tests
- 503 Rust (+1 over v1.11.1's 502: empty-dir rename-replay merge; the skills-bundle guard now asserts 15 sdh-* skills; 1 ignored: the schema-export generator), 86 vitest, svelte-check clean.

## [1.11.1] — 2026-07-27

Dogfood patch on the v1.11.0 Codex release: an admin-audience codex is no longer server-blind, the sync screen surfaces codex broadcast, the managed root files auto-commit, and a mis-encoded Markdown file no longer blanks the dashboard.

### Added
- **Codex broadcast visibility in the sync screen (T-000173).** The Requirements Sync screen gains a 📚 codex section alongside the REQ groups: per-codex rows show `source-repo → consumer-repo`, the audience lane, the `docs/codex/<name>/` inbox and the svod file count, split into incoming (codices this project consumes) and outgoing (this codex's consumers). Each edge carries a synced/pending badge — synced when the consumer inbox already mirrors the source byte-for-byte, pending when the svod changed or hasn't been delivered yet.

### Changed
- **Managed `.gitignore` / `.gitattributes` auto-committed on sync (T-000176).** The sync writes a managed block into each repo's `.gitignore` and `.gitattributes`; a template change (e.g. v1.11.0's `docs/codex/` line) previously left them as foreign uncommitted diffs. Auto-commit now includes both managed root files, skip-if-gitignored exactly like the cross-repo folders.

### Fixed
- **An admin-audience Codex is no longer server-blind (T-000175).** v1.11.0 delivered the svod lane-matched (server↔server, admin_client↔admin_client) but reused the server-anchored microservice plumbing for the REQ / announce / project.md side — so a codex whose audience lane was `admin_client` (no server repo) had a silent contribution channel and its `project.md` pointed at consumers' server repos. The REQ now runs per lane-edge (a dedicated `sync_req_pair` / `run_codex_req_channels` path; the shared microservice functions stay untouched), and a codex's `project.md` resolves each consumer by the codex's own lanes. A two-lane codex gets one independent channel per lane.
- **A non-UTF-8 Markdown file no longer blanks the dashboard (T-000177).** A repo whose `todo.md` / `done.md` wasn't valid UTF-8 (UTF-16 / BOM / a stray byte) made the read fail with "stream did not contain valid UTF-8", and the dashboard aggregation propagated it, leaving the whole board empty. All nine user-editable-Markdown read sites (todo / done / bug-reports / CLAUDE) now decode lossily, and the dashboard skips a repo it can't parse instead of aborting.

### Tests
- 502 Rust (+14 over v1.11.0's 488: per-lane REQ round-trips, project.md lane resolution, auto-commit managed root files, `list_codex_edges` + synced/pending status, `dirs_in_sync`, lossy Markdown read; 1 ignored: the schema-export generator), 86 vitest, svelte-check clean.

## [1.11.0] — 2026-07-25

Codex — a new "publishing" project type. Its product is not endpoints but a curated svod of engineering practices, broadcast read-only to the projects that consume it. This is the api-contract sync mechanism with a different payload: the same producer→consumer edges, but the consumer-LLM reads the delivered files as "lessons I apply" rather than "a surface I call".

### Added
- **Codex project type (T-000162…171).** A Codex publishes a practices folder (`practices/` by default, per-lane configurable via migration v29's `codex_source_path`) that is mirrored read-only into every connected consumer. Delivery is **role-matched by audience lane**: a codex repo of role `server` broadcasts to each consumer's `server` repo, `admin_client` to their `admin_client` repo — reusing the existing roles, no new ones. The svod lands in the consumer's `docs/codex/<name>/`, a gitignored inbox kept as a full mirror (files removed from the svod are pruned at the consumer). Missing a consumer's role-repo surfaces as an error; a lane the codex doesn't publish is silently skipped.
- **Codex in the UI.** The create dialog and header type-select gain a **📚 Codex** option; a Codex switches freely to/from Microservice even while it has consumers (only "→ Standard" stays blocked). The Microservices tab is now **Connections**, holding two sections — Microservices and **Codices** — plus, for a codex, a **Consumers** view of who it broadcasts to. A codex project's repo role-picker is narrowed to `server`/`admin_client` (the composition gate — ≤1 of each — is also enforced server-side). The project graph shows a consumed codex as a filled-purple 📚 node, distinct from microservices, in **any** consumer's graph (standard or microservice).
- **Contribution REQ channel over codex edges (T-000172).** A consumer proposes a practice change back to the codex through the normal REQ mechanism — the consumer↔codex pair is the same shape as parent↔microservice, anchored on each side's server repo (`docs/microservice-requirements/<codex>/` ⇄ the codex's `docs/server-requirements/<consumer>/`), with responses and rename-replay handled by the existing machinery. Only the api-contract propagation is skipped (a svod carries no api.md). Both sync directions are wired, so either side can drive the round-trip.
- **Two role-split skills.** `sdh-codex-consume` (a consumer applies the svod, never edits the read-only inbox, proposes changes back via a REQ) and `sdh-codex-maintain` (a publisher curates the case→lesson→rule structure, keeps the CLAUDE.md↔svod boundary, and pushes a critical lesson via an announcement). Both are added to the global trigger table and mirrored into every managed repo's `docs/sdh_skills/`.
- **Flow doc `docs/flows/codex-broadcast.md`** — the model, lanes, role-matched delivery, gitignored inbox, `(type, role)` branching, composition gate, and the microservice↔codex retype.

### Changed
- **Cross-repo channels branch on `(project_type, role)`, not role alone.** The api-contract sync skips codices (they have no `docs/my_api/`), and `project.md` renders a codex distinctly (`📚 Codex` label, a dedicated "Connected Codices" section, codices excluded from "Connected microservices"). The addressing resolver `server_repo_of_microservice` was generalized to `repo_of_project_with_role(pid, role)`, with the server variant kept as a thin wrapper.
- **`docs/schema/` regenerated** for migration v29 (adds `repositories.codex_source_path`).

### Tests
- 488 Rust (+29 over v1.10.0's baseline: mirror-with-prune, broadcast role-matching, the composition gate, the microservice↔codex switch, project.md rendering, connection commands, graph role/forward-edge, the codex REQ round-trip; 1 ignored: the schema-export generator), 86 vitest, svelte-check clean.

## [1.10.0] — 2026-07-19

Contributor documentation: an architecture overview, a generated SQLite schema reference, and a pass over the public docs that had drifted.

### Added
- **`docs/ARCHITECTURE.md` (T-000082)** — a contributor-facing map: the layer diagram, what each Rust and frontend module owns, the load-bearing decisions *with their rationale* (Tauri over Electron, SQLite over JSON, the asymmetric Markdown↔DB sync, file-copy cross-repo sync instead of git remotes, secrets encrypted at rest, git via the system CLI), the cross-repo requirement flow as a sequence diagram, and an index of every flow doc. `CLAUDE.md` covers the same ground for AI assistants; this one is for people.
- **`docs/schema/` — generated SQLite reference (T-000083)** — ER diagram plus a page per table (18 tables, no views, schema v28), produced by [tbls](https://github.com/k1LoW/tbls) via `npm run schema:docs`. The script builds a throwaway database by running every migration against an empty file, so the docs describe the code rather than any developer's app data; re-running is byte-for-byte deterministic. Table and column descriptions live in `.tbls.yml` (SQLite has no `COMMENT ON`) and are injected into the generated pages.

### Changed
- **`CLAUDE.md` resynced with reality (T-000158)** — the AI-facing project map had drifted far enough to be actively misleading: it described schema v22 (actual: v28), listed a `bug_stats` VIEW dropped back in v23, called `project_microservices` a project↔repository link (it has been project↔project since v12), claimed `DeployScreen` was deleted (it is alive as the Deploy tab body), and stopped its evolution log at v0.27.0. Also refreshed the module map after the v1.4.x/v1.5.0 splits and the test baseline.
- **Public docs de-drifted (T-000159)** — both READMEs advertised a *~11 MB* binary (actual: ~19 MB) and *~790* i18n keys (actual: ~850), and their Roadmap sections still presented **v1.4.1 as current** with future version numbers that reality had long overtaken. Rewritten against the shipped history, with `docs/roadmap.md` replanned around the three remaining milestones. Both READMEs gained a Contributing section pointing at the new docs.
- **Release-closure rule fixed at the source (T-000159)** — the `sdh-release-closure` skill scoped its schema-regen step to *"server-side projects with a DB only"* and explicitly excluded desktop/CLI apps. That wording is why this repo — a desktop tool with 28 migrations — never regenerated schema docs. The trigger is now the presence of a database, not the project type.

### Tests
- 459 Rust (1 ignored: the schema-export generator), 86 vitest, svelte-check clean.

## [1.9.6] — 2026-07-19

Dogfood patch: a duplicated task id in `todo.md` no longer aborts a repo's task sync.

### Fixed
- **Duplicate task id in one MD file no longer breaks the portfolio refresh (T-000157).** Listing the same task under two `## vX.Y.Z` headers — what a re-plan leaves behind when the old row isn't deleted — made task sync try to INSERT the id twice and hit `UNIQUE(repository_id, task_id, source)`. The repo's sync aborted before `tasks_migrated_at` was set, so Dashboard ↻ surfaced `Tasks <repo>: UNIQUE constraint failed…` on every press and that repo's tasks never reached the DB. Repeated ids are now collapsed before the DB diff, keeping the **last** occurrence (the later version header is the more recent intent) and logging a warning; done.md gets the same treatment.

### Tests
- 459 Rust (+1: duplicate-id sync), 86 vitest, svelte-check clean.

## [1.9.5] — 2026-07-07

Dogfood patch: a closed cross-repo REQ no longer resurrects on the recipient, plus workflow-skill refinements (task filing, next-release stage, todo hygiene).

### Fixed
- **A closed REQ no longer reappears as "open" on the recipient (T-000155).** Closing a pair means dropping `.impl.md` and letting one sync tear the triple down — but if the files were deleted by hand (impl/response removed, base `REQ-NNN.md` left behind), the sender's base is the source of truth and every later sync re-copied it to the recipient with no receipt, so a done requirement looked open. The app can't produce this state itself (it deletes base first), so the fix is behavioral: the REQ skills now forbid manual deletion explicitly and document the resurrection failure mode. Code safety net: `scan_requirements` now excludes `*.impl.md`, so a stray impl file (left if a teardown ever fails midway, e.g. a Windows file lock) is never mistaken for a requirement and re-synced as a phantom pair.

### Changed
- **REQ skills spell out "drop `.impl.md`, then STOP" (T-000155).** `sdh-cross-repo-req-send` §5 now states dropping `.impl.md` is the entire close action — do not also delete base / response / impl by hand; let one sync run. Adds `.impl.md` to the no-manual-delete list plus a "base-REQ resurrection" failure-mode box. `sdh-cross-repo-req-answer` gains "do not delete your own `.response.md` to tidy up".
- **Tasks always land on the roadmap, never a backlog (T-000156).** `sdh-release-lifecycle` gains a "Task filing" rule: every `docs/todo.md` task goes under a `## vX.Y.Z` header; the only allowed uncertainty is timing relative to the next MAJOR (place it pre- or post-major, still on the timeline) — no flat unsorted bucket. Referenced from the Plan stage and `sdh-phase-workflow`.
- **Next-release-plan stage reframed as re-estimation, not design (T-000156).** Stage 10 is now a short re-estimate/re-slice of the next release's already-filed tasks — re-check effort/priority, split overgrown tasks, drop moot ones — explicitly not a spec/brainstorm/"phase 2". Cheap, expected every closure, but bounded.
- **Closure deletes shipped tasks from todo.md outright (T-000156).** `sdh-release-closure` step 4 now forbids leaving `done`/`✓` annotations, struck rows, or what-and-how prose in todo.md — completion lives only in done.md.
- **Requirements-sync flow doc rewritten.** `docs/flows/requirements-sync.md` was stuck at v0.14.0 (monolithic `sync.rs`/`lib.rs`, manual-✓ only). Now documents the split modules, the `.impl.md` auto-close, v1.7.0 auto-sync/auto-commit, and the resurrection failure mode.

### Tests
- 458 Rust (`cargo test --lib`; +1 scan_requirements-excludes-impl guard) / 86 vitest / 0 svelte-check errors. No DB migration. Skill/doc changes are text, verified by review.

## [1.9.4] — 2026-07-04

Dogfood patch: the background auto-sync no longer freezes the window.

### Fixed
- **Auto-sync no longer freezes the UI (T-000154).** `sync_project` was a synchronous Tauri command, so its heavy work — per-repo skeleton writes plus the portfolio-wide auto-commit that spawns many `git` subprocesses — ran on the main/UI thread and froze the WebView2 window for the whole run. With the background auto-sync timer firing it, this showed up as short hangs every few seconds. The command now runs off the main thread (`#[tauri::command(async)]`), keeping the window responsive during sync; manual Sync benefits too. The body is unchanged (`AppDb` is `Send + Sync`, its DB lock is taken per-method, not held across the run). The freeze became noticeable right after v1.9.3 — that release fixed the auto-commit crash, so auto-commit now does its full git work instead of aborting early, which made the main-thread block long enough to feel.

### Tests
- 457 Rust / 86 vitest / 0 svelte-check. Off-main-thread offloading is runtime behavior, not unit-testable — verified by smoke (auto-sync enabled with a short interval; the window stays responsive during sync). No new tests, no DB migration.

## [1.9.3] — 2026-07-04

Dogfood patch: auto-commit no longer crashes on gitignored cross-repo folders, plus two rule/skill clarifications for cleaner LLM behavior.

### Fixed
- **Auto-commit skips gitignored cross-repo folders instead of crashing (T-000152).** When a recipient repo `.gitignore`s its incoming cross-repo inbox (`docs/*-requirements/`, `docs/*-announcements/`), `git add` refused the ignored paths and aborted the whole sync auto-commit (`git add exit 1: paths are ignored`). Auto-commit now detects gitignored folders (`git check-ignore`) and skips them — committing only the cross-repo folders you actually track (e.g. a synced API contract), and treating "all folders ignored" as a clean no-op. Gitignored folders are a deliberate local inbox and are never force-added.

### Changed
- **Auto-commit rule clarifies gitignore is a valid alternative (T-000153).** The always-on rules now state that committing synced files and `.gitignore`-ing them are two equally valid ways to stop them reading as "foreign" — auto-commit respects the split (commits tracked folders, leaves ignored ones alone), and the two mechanisms are complementary, not a conflict.
- **Visual-approval gate in the release lifecycle (T-000153).** For a client / landing / any visual release, the Test-stage smoke is the user eyeballing the built/running UI: closure and the git tag/merge block are not shown until the user explicitly approves the visual — even in autonomous mode — and the block is emitted once, not re-posted each turn. Server / tool / microservice releases self-verify via automated smoke (no visual gate). Stops premature tag blocks and repeated command runs.

### Tests
- 457 Rust (`cargo test --lib`; +3 gitignore-skip guards), 86 vitest, 0 svelte-check errors. No DB migration.

## [1.9.2] — 2026-07-03

Docs/rules patch: the API-contract skills now require partitioning the contract by consumer audience and by volume, instead of one monolithic `api.md`. No app behavior change.

### Changed
- **API contract partitioned by audience + volume (T-000151).** The `sdh-api-contract-maintain` skill now makes splitting the contract a requirement, not an option: one file per consumer audience under `docs/my_api/` (`client-api.md` / `admin-api.md` / `public-api.md` / `<name>-api.md`, never mixed), plus a hard volume trigger — split a file past ~12 endpoints / ~400 lines into `<audience>-api-<topic>.md`. After a split the old monolithic `api.md` must be deleted (no drift, no duplicate delivery). Flat sync-to-all-consumers is documented as intentional (it enables preprod diagnostics from the client side). The `sdh-api-contract-consume` skill greps the whole `docs/server-api/*.md` set accordingly. Fixes agents defaulting to a single `api.md`.

### Tests
- 454 Rust / 86 vitest / 0 svelte-check (skill-template text only; no code or schema change).

## [1.9.1] — 2026-07-03

Dogfood patch: two bugs from daily use plus a skills-sync cleanup and a release-skill refinement. The error/warning toast now spans the full width at the bottom so long messages are readable; the repo-header auto-commit field became a real branch picker; obsolete on-demand skills are pruned on rules sync; and the preprod-smoke access practice is written into the release skill.

### Fixed
- **Error/warning toast spans the full bottom width (B-000027).** Persistent error/warning toasts stretch across the whole bottom of the window instead of wrapping inside a narrow 460px column, so long messages have horizontal room (scroll + copy + dismiss unchanged). Transient success/info toasts stay compact, bottom-right.
- **Auto-commit branch is a real branch picker (B-000028).** The repo-header auto-commit field gained a GitHub-branches datalist (mirrors the deploy `DEPLOY_BRANCH` picker) instead of being a blind free-text box; without a PAT / offline it degrades to plain text. Empty auto-commit branches now default to `dev` when the repo has one — applied portfolio-wide right after repos load (idempotent, self-limiting), not only when the repo's detail screen is opened.
- **Stale on-demand skills pruned on rules sync (T-000149).** "Sync AI rules" now removes `sdh-*` skill folders (and `docs/sdh_skills/*.md` copies) no longer in the bundle, so the pre-split combined skills stop lingering after the 6→12 split. Only the `sdh-` namespace is touched — user-authored skills are left alone.

### Changed
- **Preprod-smoke access practice documented (T-000150).** The `sdh-release-lifecycle` Test stage now spells out that a `.env.preprod` holds credentials to *log in* to preprod for the smoke (admin key, project/user keys; OTP: smoke email + cached refresh token) — access for smoking, not the secret set that *launches* preprod — to stop the recurring mix-up.

### Tests
- 454 Rust (`cargo test --lib`; +2 skill-prune guards), 86 vitest, 0 svelte-check errors. No DB migration.

## [1.9.0] — 2026-07-03

Global AI rules → on-demand skills, split by role and refined. The workflow-heavy rules move out of the always-on CLAUDE.md block (~750 → ~215 lines) into **twelve** focused on-demand skills. Rather than a faithful relocation, each rule cluster was split along its real role boundary (sender vs recipient, producer vs consumer) and the release workflow itself was reworked — every rule stays available the moment it's relevant, and each surfaces only for the side actually doing that work.

### Added
- **Workflow rules as twelve on-demand skills (T-000138 / T-000143 / T-000144 / T-000145).** "Sync AI rules" installs the `sdh-*` skills into `~/.claude/skills/` — Claude Code surfaces each by its `description` only when relevant — and mirrors the same content into every repo's `docs/sdh_skills/*.md` for any AI agent. One bundled source renders to both targets, so they never drift. The cross-repo clusters split by role so a client, server, or microservice loads only its side: REQ → `req-send` / `req-answer`; announcements → `announce-send` / `announce-read`; api.md contract → `api-contract-maintain` / `api-contract-consume`. The release cluster split by trigger: `release-lifecycle` (stages) / `release-closure` (checklist + git block) / `retro`.
- **New `sdh-visual-mockups` skill.** A dedicated design-gate skill for non-server visual work (screen / landing / component): show-don't-describe via any preview the agent has (artifacts / HTML / renders), variants side by side, pixel-precise iteration; the accepted mockup carries the design decisions.
- **Release workflow reworked (folded into the skills).** Light vs full track (small releases collapse Plan / Plan-review by default); an autonomous-mode overlay (a single front-loaded gate at design acceptance, then Implementation → Test → the doc part of Closure run without per-stage approvals; the git block stays user-only); bump class decided at Analysis, not closure; a late-catch rule (a small confident fix found during closure folds into the current release); a canonical, terminal-safe PowerShell git block (clean-tree guard, `$MAIN` master/main, `switch`, annotated tag) so closure commands stop being improvised; a build-artifact closure step ("never tag a release whose artifact hasn't been shown to build").
- **Trigger index + non-Claude pointer (T-000145 / T-000146).** The thin core keeps the format / versioning / commit contracts and a compact "when you… → skill" index (12 rows). Each repo's `CLAUDE.md` section points non-Claude agents at `docs/sdh_skills/`; the folder is gitignored (local, app-synced).

### Changed
- **Always-on rules trimmed (~750 → ~215 lines).** The workflow clusters no longer load every session — they load on demand. "Sync AI rules" seeds the skills alongside the thin core (T-000147); README documents the new delivery (T-000148). The project git-flow doc adopts `switch` + the canonical closure block for parity with the skill.

### Tests
- 452 Rust (`cargo test --lib`; the real-bundle guard now asserts all twelve skills seed with valid frontmatter and render to `docs/sdh_skills/`), ~86 vitest, 0 svelte-check errors. No DB migration.

## [1.8.0] — 2026-07-02

Reports hub + deploy-report CSV export + secret-push audit. The deploy report moves under a new 📋 Reports section (room for future reports without titlebar creep), gains a CSV export, and is joined by a Secrets audit that reconciles what SDH logged pushing against what actually lives in GitHub right now.

### Added
- **Reports hub (T-000142).** The standalone deploy-report titlebar button is replaced by a 📋 "Reports" entry that opens a hub with drill-in cards — Deployments and Secrets audit — so future reports don't add more titlebar buttons (kept at 6).
- **Deploy report CSV export (T-000140).** A 📥 "Export CSV" button on the deploy report writes the currently-filtered rows (WYSIWYG: repo, environment, domain, branch, image tag, DB name, secrets count, updated) to a user-chosen path via the OS save dialog. Semicolon-delimited (so RU/EU-locale Excel opens it into columns directly) with RFC4180 quoting, stable English headers, no new dependency; sensitive values stay masked exactly as in the UI. The frontend flattens the displayed rows and the backend only formats + writes (single-source display logic, cargo-tested escaping).
- **Secrets audit (T-000135).** A new Secrets audit report: a portfolio-wide journal of logged secret pushes (secret name + target repo/environment + set/delete + time — never values) plus a per-repo reconcile that compares what SDH logged pushing against the secrets actually present in GitHub right now (repo-level and per deploy environment), bucketed into in-both / logged-missing / unlogged. Reconcile needs a GitHub token; the journal works without one. Reuses the existing sync/deploy event log — no new table, no migration.

### Tests
- 446 cargo / 86 vitest / 0 svelte issues. No schema migration (secret audit reads the existing `sync_events`/`deploy_events` tables).

## [1.7.0] — 2026-07-02

Workflow automation for cross-repo sync (pains №2b/2c/3). Sync can now run on a background timer, auto-commit the files it copies into recipient repos so a local AI stops treating them as foreign, and auto-close REQ pairs the sender acknowledges — plus a multi-file API-contract folder and a copyable error-toast fix. All app-side; the global cross-repo rules template documents the three new contracts.

### Added
- **Background auto-sync on a timer (T-000136).** A per-project "Auto-sync" toggle (project header) plus a global master switch + interval (5–120 min, default 15) in Settings run the sync for opted-in projects on a fixed 60-second check cadence, gated on the configured interval elapsing and debounced against manual syncs. The last auto-sync time is shown in Settings. Runs only while the app window is open.
- **Auto-commit of synced cross-repo files (T-000137).** A per-repo "Auto-commit" branch field (empty = off) in the repo detail header. After a sync, repos with a configured branch get a marker commit — author `Solo Dev Hub <noreply@solodevhub.app>`, `chore(sdh-sync):` subject — of changes within the cross-repo doc folders only, pathspec-scoped so other working-tree changes are untouched, and only when the repo is on the configured branch (otherwise skipped and reported). Stops recipient assistants from treating synced files as foreign uncommitted changes.
- **REQ auto-close via `.impl.md` acknowledgement (F-000039).** The sender drops an (optionally empty) `REQ-NNN_<slug>.impl.md` in its outgoing folder to signal integration is done; the next sync tears down the whole triple (`.md`/`.response.md`/`.impl.md`) on both sides automatically. A "⏳ impl" badge marks pending-auto-close pairs in the sync screen and the run reports how many pairs closed; the manual ✓ button stays for repos not using the file.
- **Multi-file API contracts via `docs/my_api/` (T-000139).** A sender may split its contract across multiple markdown files placed in a `docs/my_api/` folder; sync blindly copies every `*.md` into the recipient's existing inbox (`docs/server-api/` or `docs/microservice-api/<name>/`). The legacy single-file `docs/api.md` / `docs/handlers.md` copy still works (backward-compatible).

### Fixed
- **Error and warning toasts are readable and copyable (B-000027).** They no longer auto-dismiss after 5 seconds, render as a selectable, scrollable panel (max-height 40vh) with a copy button and an explicit × dismiss, and the container is wider (460px). Success/info toasts keep the 5-second click-to-dismiss behavior.

### Tests
- 433 cargo / 86 vitest / 0 svelte issues. Schema migration v28 (`repositories.autocommit_branch`, `projects.auto_sync_enabled`).

## [1.6.0] — 2026-07-01

Deploy value persistence (pain №1). Selected deploy secret values can now be kept locally (encrypted at rest) so they pre-fill instead of being retyped every session, and the deploy report gained a database-name line per environment. Originally scoped as a standalone typed secrets vault; corrected during design to a deploy-integrated feature — the DB belongs to deploy.

### Added
- **Opt-in local persistence of deploy secret values.** A per-secret 💾 "save" toggle (placed before the Include column) in the deploy secrets table keeps the value in a new encrypted-at-rest store (`deploy_secret_values`, AES-256-GCM, key in the OS keyring — reuses the secret-bundles crypto, no master password). Persisted values pre-fill the textarea on load instead of being blank; toggling off deletes the stored value. Available only for included + override secrets. Migration v27.
- **Database name in the deploy report.** Each deploy environment row can carry a sub-row showing its database name, drawn from persisted values and plaintext placeholders, with a 💾 (stored locally) / ☁ (only in GitHub) marker. Sensitive values (passwords, keys, tokens) are never displayed; `DATABASE_URL` is redacted to host/db. Host/user and SSH fields are captured by the query but hidden in the UI for now (future filters).

### Tests
- 413 cargo / 86 vitest / 0 svelte issues.

## [1.5.0] — 2026-07-01

Internal refactor milestone. Decomposes the two largest Svelte components into focused sub-components ahead of the typed-secrets-vault work (v1.6.0). No user-facing behavior change; the MINOR bump marks the refactor milestone per the roadmap.

### Changed
- **ProjectDetail and SecretsPanel split into focused components (no behavior change).** `ProjectDetail.svelte` (980 lines) extracts `ProjectHeader.svelte` (title, inline name/description edit, project-type select, edit/delete actions + confirm dialogs) and `ProjectMicroservicesTab.svelte` (connect/disconnect other microservice-projects + connected-parents list, owning its connection state and lazy-loading on mount); `parentsOfMicroservice` stays in the parent and flows to both children as props. `SecretsPanel.svelte` (920 lines) extracts `SecretsList.svelte` (existing-secrets list: checkboxes, per-row autosave, bulk delete) with an exported `reload()` the parent calls after a push for one-fetch refresh-and-verify. The flat flex-shrink cascade (T-000129) is preserved via a self-owned rule on the new list root.

### Removed
- **Dead project-mode in SecretsPanel.** The `mode='project'` project-wide secrets-push flow (prop, state, functions, confirm dialog) had no call site — SecretsPanel was only ever used in repo mode by RepoDetail. Removed along with 4 orphaned i18n keys. Recoverable from git if a project-wide push feature is ever planned.

### Tests
- 400 cargo / 86 vitest / 0 svelte issues (unchanged — pure code movement).

## [1.4.1] — 2026-06-15

Patch release. Continues the v1.4.0 internal-refactor work by decomposing the largest remaining command handler, and adds a developer-workflow self-heal for the local dev server. No user-facing behavior change.

### Changed
- **`sync_project` decomposed out of the command layer (no behavior change).** The ~712-line `sync_project` handler is extracted from `commands/sync.rs` into a new `sync/project_sync.rs` domain module (`run_project_sync`), leaving the Tauri command a 3-line wrapper. The body is split into focused helpers — a `SyncCounters` accumulator, `load_skeleton_templates`, `write_repo_skeletons` (collapsing the two duplicated Phase-0 skeleton loops), and `sync_client_to_server` / `sync_server_to_microservice` / `sync_microservice_to_parents` — preserving every load-bearing edge (B-001 early bail on a moved server folder, rename-replay idempotency, the standard-project "no server / no clients" warning gating, single up-front `project_type` read).
- **dev: auto-free port 1420 before `tauri dev`.** An aborted `tauri dev` orphans its vite child, which keeps listening on port 1420; because vite's `strictPort` is intentional (the Tauri `devUrl` is pinned to that port), the next launch hard-failed with "Port 1420 already in use". A new `predev` step (`scripts/free-port.mjs` — dependency-free, cross-platform, IPv6-aware) clears any stale listener so `npm run dev` / `tauri dev` starts clean every time.

### Tests
- 400 cargo / 86 vitest / 0 svelte issues (unchanged — the decomposition moved code without altering behavior).

## [1.4.0] — 2026-06-14

Internal refactor milestone. The monolithic command layer is split into domain modules on both sides — Rust `lib.rs` (103 Tauri commands, 3346 lines) into `commands/*.rs`, and the TypeScript binding file `tauri-commands.ts` into a `tauri-commands/` directory — and the sidebar resize handle is extracted into its own component. No new user-facing capability; the MINOR bump marks the refactor milestone per the roadmap (v1.4–v1.6). Ships alongside a polish pass on the secret-bundles screen and a broken-theme fix surfaced during dogfooding.

### Changed
- **Internal module refactor (no behavior change).** `lib.rs` split into `commands/{project,repo,bug,dashboard,sync,templates,deploy,timeline,misc}.rs` (handlers registered by defining-module path, `lib.rs` down to 223 lines); `tauri-commands.ts` split into a `tauri-commands/` directory re-exported through an index — the `$lib/api/tauri-commands` specifier resolves to the directory, so no consumer imports changed; the sidebar drag-resize handle extracted into `SidebarResizer.svelte` with a bindable `width` / `collapsed` / `isResizing` / `previewWidth` interface plus an `onCommit` callback.
- **Secret-bundles screen polish (dogfood).** Secret value fields are now masked textareas (mirroring the repo-secrets panel): collapsed to one line, growing on focus, with a reveal toggle and a resizable corner — multi-line keys like `SSH_KEY` are finally readable and editable, where the old single-line input mangled them. The bundle list now puts the name on the left and the secret count on the right of the same row, with per-row dividers and an accent on the active bundle. "New bundle" collapsed into a single button that discloses the create-form inline (Create enabled only with a name, plus Cancel), dropping the duplicate label. The "Add secrets" button is right-aligned.

### Fixed
- **Broken theme on the Secrets and Deploy screens.** `SecretBundles`, `DeploySecretsTable` and `DeployScreen` referenced CSS variables (`--hover-bg`, `--border-light`) that are not defined in the theme and have no fallback, so panel backgrounds, row hovers and borders rendered transparent/invalid. Remapped to the real tokens (`--surface` / `--surface-hover` / `--border`).

### Tests
- 400 cargo / 86 vitest / 0 svelte issues (unchanged — the refactor moved code without altering behavior; `cargo check` clean after gating the test-only event-log read helpers behind `#[cfg(test)]`).

## [1.3.0] — 2026-06-14

Adds reusable, locally-encrypted secret bundles — input the same SSH / DB / npm values once and apply them to any repo's or deploy environment's GitHub secrets, instead of re-typing them per repo. Folds in a deploy repo-config leak fix surfaced during dogfooding. The MINOR bump is driven by the new 🔐 Secrets screen — a new user-facing capability.

### Added
- **Secret bundles — new 🔐 "Secrets" titlebar screen** (ru locale: «Наборы секретов»). Reusable named bundles of GitHub secret values, **encrypted at rest** (AES-256-GCM, 32-byte data-key in the OS keyring — no master password; same trust model as the PAT). Master-detail editor: create / rename / delete bundles, add secrets via a **bulk `KEY=VALUE` textarea** (same dotenv format + per-line validation as the repo-secrets panel), masked values with per-row reveal toggle, per-secret delete. **Apply a bundle from two surfaces** — SecretsPanel (→ repo-level secrets) and DeploySecretsTable (→ a deploy environment's secrets) — merging decrypted values into the existing push form (bundle wins on name conflict); existing GitHub push paths unchanged. New `secret_bundles` + `secret_bundle_items` tables (migration v26 — values stored only as encrypted BLOB + nonce, never plaintext), `crypto/bundle_cipher` module, keyring data-key helper, 7 Tauri commands, and a pure `bundle-apply` merge helper with round-trip-safe value serialization (triple-quote / escaped-double-quote fallback so a value containing `"""` or newlines survives re-parsing before push).

### Fixed
- **Deploy repo-config leak between repos.** Focusing a "Shared image config" field in repo A and then switching to repo B wrote A's shared config into B — the on-blur save resolved the target repo from the live global selection (`$selectedRepoId`) rather than the repo the edit belonged to. The save now captures the owning repo id at mount (an `untrack` snapshot — the deploy block is keyed by repo, so one repo per instance) and guards the write against the current selection, so a blur firing during the repo-switch teardown is dropped instead of leaked. Normal same-repo saves are unaffected.

### Tests
- 400 cargo (+14: AES-GCM cipher roundtrip / tamper / wrong-key / nonce-length ×7; migration v26 table-presence ×1; bundle db CRUD + CASCADE + UNIQUE + decrypt ×6) / 86 vitest (+14: apply-merge map overlay + dotenv-text merge across 8 round-trip value classes incl. triple-quote-in-multiline and literal-backslash edge cases) / 0 svelte issues.

## [1.2.0] — 2026-06-02

Adds a portfolio-wide deploy report and a `.gitattributes` managed template, alongside two dashboard/secrets fixes from continued dogfooding. The MINOR bump is driven by the new top-level Deploys screen — a new user-facing capability.

### Added
- **Deploy report — new "Деплои" titlebar screen.** Portfolio-wide inventory of every deploy environment across all repos, grouped by project (orphan repos under "Без проекта"). Columns: repository, environment (color badge), domain (click → open in browser), branch, image tag, included-secrets count, config-updated date. Project / environment / free-text filters; columns aligned across sections via a fixed table layout. Clicking a row drills into that repo's Deploy tab with the environment opened in detail, via a one-shot `deployDrillTarget` signal (mirrors the Timeline deep-link). Read-only — live GitHub Actions run status is deferred to a later release. New `list_deploy_report` query (JOIN `deploy_environments` × `repositories` × `projects` + included-secrets count, repo display via `display_name()`) + Tauri command + `DeployReport.svelte`.
- **`.gitattributes` managed template (B-000024).** New `_global/.gitattributes.tmpl` synced into managed repos: `* text=auto eol=lf` line-ending normalization for sources, CRLF for Windows scripts (`*.bat`/`*.cmd`/`*.ps1`), binary markers. Shares the dedup-aware section-merge logic with `.gitignore` — extracted to `sync/managed_block`, with `sync_gitignore_section` now a thin wrapper. Wired into `init_docs_for_repo` + `sync_project`; appears in Settings → default templates automatically (seeder + editor are zero-touch via `include_dir!` + dynamic listing).

### Fixed
- **B-000026 (regression, major).** Dashboard custom date period was unusable — selecting the "Custom" preset only highlighted the button and rendered no date inputs, so no range could be chosen. Added start/end `<input type="date">` (seeded from the current window) wired to the already-present but previously-orphaned `setCustomPeriod` store action, guarding `start ≤ end`.
- **B-000025.** The bulk-paste secrets field now remembers its content per repository and restores it when switching back, instead of wiping on every repo switch. Implemented with a module-level per-repo draft map in `SecretsPanel` (load/save on repo change); the post-push clear is preserved per-repo. (First attempt — a `{#key}` remount that wiped the field — was rejected; this is the rework.)

### Tests
- 386 cargo (+6: deploy-report aggregation query; `.gitattributes` section-merge ×4; bundled-dotfile embed guard) / 72 vitest / 0 svelte issues.

## [1.1.0] — 2026-05-25

First MINOR after the v1.0.0 public launch. Adds a verdict-rollback path for bugs and ships two dogfood-surfaced UX fixes that emerged the same week. The MINOR bump is driven by T-000130 — a new user-facing capability (↩ reopen button) — not by the polish fixes that came along with it.

### Added
- **T-000130 — Reopen bug action (↩ button).** Until now ✓ and ✗ on a `testing` bug were one-way: clicking either by accident or on second thought left the user with no way back. The new ↩ button on `confirmed` and `rejected` rows reopens the bug to `testing` so the verdict can be retaken without losing fix history. Replaces the read-only ✓ mark on `confirmed` rows (the status badge already names the state) and fills the previously-empty action slot on `rejected`. No confirm dialog — the whole point of the button is fast rollback. New Tauri command `reopen_bug(repo_id, display_id)` + DB method `reopen_bug(bug_id)` atomically: `status='testing'`, `confirmed_at = NULL`, `archived_from_md_at = NULL`. `fix_attempts` deliberately preserved — reopen is the undo of a verdict, not a new fix attempt. A `reopened` event is logged to `bug_events` (with `from_status` = original) so the Dashboard activity feed sees the action, but it does NOT contribute to KPI5 (avg attempts per closed in period filters by `event_type='entered_testing'`). The bug_events invariant `COUNT(entered_testing) == bugs.fix_attempts` is preserved through reopen. Amber `#f59e0b` for the button distinguishes "rollback" from finalising ✓ (green) and rejecting ✗ (red).

### Changed
- **`dialog.confirm` i18n key** — `Подтвердить` / `Confirm` → `ОК` / `OK`. Affects every `ConfirmDialog` site (13 usages: bug delete, bug reject, deploy env delete, GlobalClaudeEditor discard, project type change, project delete, repo delete, secrets bulk delete, project secrets push, sidebar project delete, template revert). The header of each dialog already names the action — the button just needs to be a confirmation primitive. Closes B-000022.

### Fixed
- **T-000129 — SecretsPanel bulk-paste textarea now grows vertically** to fill the Секреты tab. Previously pinned at `rows="4"` (~70px) regardless of viewport — on a 1337px-tall window the input occupied 5% of vertical real estate, the rest sat empty. `.secrets-wrapper` in RepoDetail now lays out as `display: flex; flex-direction: column`, and `.secrets-section.flat` cascades `flex: 1 / min-height: 0` through `.secrets-body` → `.new-secrets` → `.secrets-textarea`. `.existing-secrets` carries `flex-shrink: 0` so a long list keeps natural height and the wrapper scrolls instead of compressing it. Minimum height 70px kept as a floor; resize-vertical handle preserved.

### Tests
- 380 cargo (+4 for `reopen_bug`: confirmed → testing clears confirmed_at + keeps attempts; rejected → testing keeps attempts; archived_from_md_at cleared so the bug reappears in MD; bug_events invariant `COUNT(entered_testing) == fix_attempts` holds across reopen) / 72 vitest / 0 svelte issues.

## [1.0.4] — 2026-05-25

Template-only mini-patch — gitignore template for managed repos was missing one folder pattern and had a trailing-slash inconsistency on another. Downstream impact: any managed repo whose `.gitignore` was generated from this template before v1.0.4 may have `docs/microservice-announcements/` untracked-but-visible in git status, plus `docs/server-announcements` matching loose files (not just the folder).

### Fixed
- **`src-tauri/templates/_global/.gitignore.tmpl`** — added `docs/microservice-announcements/` (symmetric to `docs/server-announcements/`; both are recipient-side acknowledgement-by-delete channels per `# Cross-repo announcements` rules — neither belongs in git history). Added trailing `/` to `docs/server-announcements` so the pattern unambiguously matches the folder, not loose files of the same name. Existing managed repos will pick up both patterns on next "Sync global rules" run.

### Tests
- 376 cargo / 72 vitest / 0 svelte issues (unchanged — template-only change).

## [1.0.3] — 2026-05-25

Dogfood patch — five bugs surfaced in daily use of v1.0.2, plus brand-identity unification and a Tauri-runtime bump that fell out of the B-000017 investigation.

### Added
- **T-000127** — Windows-bundle icon PNGs (`32x32.png`, `64x64.png`, `128x128.png`, `128x128@2x.png`) regenerated from the new hex+Y-tree design to match `icon.ico` from B-000017 v8. In-app branding (titlebar `logo.png`, About-hero `logo-large.png` in `src/lib/assets/`) intentionally kept on the older detailed full-logo per user preference. macOS/iOS/Android sets deferred (not built locally; see T-000125).
- **Dashboard refresh** now reconciles MD→DB portfolio-wide before reload — both the manual `↻` button and the initial `onMount` pass call a new `reconcile_all_projects` backend command that walks every repo and runs `reconcile_bugs_for_repo` + `sync_tasks_for_repo`. Previously refresh was DB-read only, so LLM-side MD edits stayed invisible until the user manually synced each project.
- **`scripts/cleanup-target.sh`** — disk-recovery helper for cargo `target/`. Safe default drops `target/debug/incremental/` only (typically frees 5-10GB while preserving compiled deps); `--full` mode runs `cargo clean` for a complete debug+release wipe. Smoke on local repo: 19G → 12G in safe mode.
- **`sync::confirm_pair(source_repo, target_repo, filename)`** — new helper that handles bilateral REQ-pair deletion from sender+recipient repo records directly, without depending on "server in current project". Replaces ~90 lines of branching path-resolution in `confirm_requirement`.

### Changed
- **Tauri 2.10.3 → 2.11.2** (tao 0.34.8 → 0.35.3, wry 0.54.4 → 0.55.1). Originally an investigation step for B-000017; left in place after the icon fix because no regressions surfaced.
- **`icon.ico` regenerated** via Python/PIL to mirror the structure of a known-working sibling Tauri app on the same Windows 11 / high-DPI display setup. New file: 6 frames (16/24/32/48/64/256) all 32bpp PNG-compressed, 22KB. Old file: 10 frames mixed 8/24/32-bpp with uncompressed-BMP large frames, 419KB.

### Fixed
- **B-000016** — Dashboard `↻` refresh button was DB-read only; it didn't catch MD-side LLM edits to bugs / tasks. Added backend command `reconcile_all_projects` that walks every repo and runs `reconcile_bugs_for_repo` + `sync_tasks_for_repo`; both the manual button and the initial Dashboard mount now go through it.
- **B-000017** (after 8 attempts) — Windows-taskbar icon rendered as a blurry smudge on high-DPI displays (3072×1920 with 200% scale → ~32-48 physical px taskbar). The first 4 attempts iterated icon-design choices, the next 3 tried Tauri / Cargo-feature changes (drop `set_icon`, drop `image-png` feature, Tauri version bump) — all dead-ends. **Real fix (v8):** diff against `F:\Development\MySafeSpace` (a working sibling Tauri app on the same machine) revealed `icon.ico` was the structural culprit — our file had mixed bit-depths (16-frame 8-bpp paletted, large frames uncompressed BMP), the sibling's was uniformly 32bpp PNG-compressed. Regenerated via Python/PIL to mirror the sibling. Captured the methodology lesson — "for runtime/render bugs, diff against a known-working sibling FIRST before iterating speculative fixes" — in the assistant's auto-memory for future bug runs.
- **B-000018** — Sidebar `+` button blended with surrounding ASCII text; replaced glyph with ➕ and added chip-style min-width / centred alignment for visual balance with adjacent controls.
- **B-000019 + B-000020** — pressing Sync on a microservice-project was a no-op: `sync_project` iterated `clients` and `microservice_ids` loops which are both empty for a microservice. Added an MS-driven sync block that fans out to each connected parent server via `list_parents_of_microservice` — copies api.md and handlers.md from MS to parent, REQ files from parent to MS, response.md files from MS back to parent. Mirrors the parent-driven block that already existed for server projects.
- **B-000021** — confirm-✓ button on REQ pairs only worked from the server's project SyncScreen. Opening the microservice's own SyncScreen for the same REQ showed it as `is_reverse_lookup` and hid the button entirely, forcing the user to navigate to the parent project just to acknowledge. Root cause: `confirm_requirement` resolved paths via "server in current project", which is the MS itself in reverse-lookup view (not the actual REQ sender). Extracted `sync::confirm_pair(source, target, filename)` that derives paths from sender + recipient repo records directly — confirm now works symmetrically from either project's SyncScreen. UI guard `!req.is_reverse_lookup` dropped along with the now-redundant ↩ hint span; `is_reverse_lookup` field kept on `RequirementInfo` as an informational/audit flag only.
- **T-000128** — pending LLM MD edits on `docs/bug-reports.md` were silently wiped whenever the user clicked any bug-mutation button in the app (`+ Add bug`, ✓ confirm, ✗ reject, edit fields, delete). Root cause: the five Tauri commands `create_bug`, `resolve_bug`, `update_bug_fields`, `delete_bug`, `reject_bug` in `lib.rs` each did `mutate DB → regenerate_bugs_md` with no `reconcile_bugs_for_repo` call first — so the regen wrote the stale DB state, overwriting whatever the LLM had just edited in MD. Surfaced live during the v1.0.3 closure pass for B-000021 (the bug's `testing` status + fix comment kept reverting to `created` / empty after each app interaction). Fix: prepend `let _ = sync::reconcile_bugs_for_repo(&db, repo_id);` to each of the five commands so LLM edits ingest into DB first, then the mutation lands on top, then regen reflects both. Pattern documented + asserted in new regression test `test_t000128_reconcile_before_mutate_preserves_llm_edits` in `sync/bugs.rs`.

### Tests
- 376 cargo (+5 new for `sync::confirm_pair` covering client→server / server→MS happy paths, sibling-NNN disambig invariant from v0.27.1 preserved, unknown source role errors out, missing local_path silent no-op; +1 new T-000128 regression `test_t000128_reconcile_before_mutate_preserves_llm_edits`) / 72 vitest / 0 svelte issues on 495 files.

## [1.0.2] — 2026-05-18

Release-signing infrastructure fix. The first actual end-to-end autoupdate cycle on the public repo (v1.0.0 → v1.0.1) surfaced a long-standing latent mismatch: `tauri.conf.json` carried a pubkey (`7135A97A3C3F89EF`) that did not correspond to the private key in the CI `TAURI_SIGNING_PRIVATE_KEY` secret (`4D58133D6147291E`). The two had drifted apart at a past keypair rotation where the new private key was written into the GH Secret but the matching pubkey was never propagated to `tauri.conf.json`. Every release from that point onward shipped installers whose `.sig` verified against a key the embedded binary did not trust — invisible while the repo was private (autoupdate endpoint required auth), invisible while everyone installed manually from local builds, but it broke the moment a real autoupdate path opened.

### Fixed
- **Autoupdate signature verification end-to-end**. Pubkey in `src-tauri/tauri.conf.json` realigned to `4D58133D6147291E`, matching the actual CI signing key. From v1.0.2 onwards new installs embed the correct pubkey and verify signatures successfully.
- **⚠ One-time manual reinstall required for existing v1.0.0 and v1.0.1 installs.** The bug means those binaries embed the stale pubkey and will continue rejecting v1.0.2 (and any future) signed updates from autoupdate. Workaround: download `Solo.Dev.Hub_1.0.2_x64-setup.exe` from this release page and run it once. After that, autoupdate works automatically for all future releases. New installs from v1.0.2 onwards have no impact.

### Tests
- 370 cargo / 72 vitest / 0 svelte issues on 495 files (no code change beyond the manifest version bump and the pubkey field in `tauri.conf.json` — baseline carried from v1.0.1).

## [1.0.1] — 2026-05-18

First post-launch patch. Two dogfood-surfaced bugs in v1.0.0 — both regressions introduced by F-000041 (the project's first local `git` CLI shellout, shipped in v0.34.0) and the v0.34.0 path-row layout that landed under it.

### Fixed
- **B-000014** (critical) — on Windows release builds a console window flashed every time the user clicked a repository in the sidebar. Root cause: the `$effect` for `canUntrack` in `RepoDetail.svelte` calls `check_git_available_for_repo` → backend spawns `git --version` via bare `std::process::Command::new`, which on Windows-GUI-host inherits `STARTUPINFO` with no `CREATE_NO_WINDOW` flag → cmd.exe pops up for the subprocess lifetime. Added a `spawn_cmd()` helper that sets `CREATE_NO_WINDOW` (`0x08000000`) via `CommandExt::creation_flags` on Windows; applied to all 5 production callsites in `git_ops.rs` (`check_git_available` × 2, `list_gitignored_tracked`, `untrack_files`, `count_other_staged_changes`). `#[cfg(windows)]` — no-op on macOS/Linux. Test callsites left on bare `Command::new` — `cargo test` on Windows runs in a console host where the flag is moot.
- **B-000015** (major) — two-part issue surfaced during smoke. Part 1: a deeply nested `.local-path` (e.g. `📁 F:\Development\some\long\subdir\to\repo`) pushed the `📚 Init docs` and `🧹 Untrack` row-action buttons onto the next line of `meta-row`. Capped `.local-path` with `max-width: 40ch` + `overflow: hidden` + `text-overflow: ellipsis` + `white-space: nowrap` + `min-width: 0` (last required so the flex child actually shrinks); full path available on hover via the `title` attribute. Part 2 (retest finding): on every repo switch, the two row-action buttons flickered. Root cause: the `canUntrack` `$effect` reset to `false` synchronously before kicking off the async backend check, so the `{#if canUntrack}` block tore the untrack button out of the DOM and re-added it ~ms later, with the init-docs button visibly jittering from the flex-row reflow. Dropped the sync reset and added a stale-response guard (`repo?.id === repoId`) so a slower response for repo A cannot overwrite a faster response for repo B when the user clicks A → B in quick succession.

### Tests
- 370 cargo / 72 vitest / 0 svelte issues on 495 files.

## [1.0.0] — 2026-05-18

**Public launch.** Solo Dev Hub goes public and becomes MIT-licensed open source. No breaking API changes from v0.34.0 — this release marks the transition from `0.x` (unstable contract) to `1.x` (frozen contract starts here). Tauri identifier (`com.solodevhub.app`) and lib name (`solo_dev_hub_lib`) have been stable since v0.25.0, so autoupdate `v0.34.x → v1.0.0` runs as a normal in-place update on existing installations.

### Changed
- **T-000064** — `SgonnovDmGit/solo-dev-hub` repository visibility flipped from private to public. The autoupdate endpoint `https://github.com/SgonnovDmGit/solo-dev-hub/releases/latest/download/latest.json` now resolves without GitHub auth — installations on `v0.25.x..v0.34.x` will pick up `v1.0.0` through the in-app updater.
- **T-000064** — Legacy `SgonnovDmGit/github-repo-manager` repo archived (readonly) with a `moved to solo-dev-hub` redirect note. The full pre-rebrand history stays preserved there for posterity.
- **T-000074** — Version bump to `1.0.0` across `package.json`, `src-tauri/Cargo.toml`, `src-tauri/Cargo.lock`, `src-tauri/tauri.conf.json`.

### Tests
- 370 cargo / 72 vitest / 0 svelte issues on 495 files (baseline carried from v0.34.0 — no code changes in this release beyond the version bump).

## [0.34.0] — 2026-05-17

Final pre-launch patch before v1.0.0 public flip. Two user-visible streams: a one-click "Untrack gitignored files" workflow that removes files from the git index after `.gitignore` rules change post-commit (F-000041 — the project's first local `git` CLI shellout layer), and a project-name pin in the SyncScreen header so cross-repo flows always show context. Plus tightening of the global AI-rules (retro one-block delivery, allow committing / pushing on integration branches, PowerShell `&&` portability rule) and CRLF-normalization via `.gitattributes` to kill phantom Windows diffs.

### Added
- F-000041 / T-000119 — backend `git_ops` module wrapping the local `git` CLI: binary discovery (PATH + Windows fallback), repo-state detection (clean / mid-merge / mid-rebase via marker files), `git ls-files -ci --exclude-standard -z` listing, chunked `git rm --cached` batching, other-staged count for the UI info-warning. First subprocess shellout in the project; 12 new unit tests.
- F-000041 / T-000120 — three Tauri commands (`check_git_available_for_repo`, `list_gitignored_tracked`, `untrack_files`) + TS wrappers + boundary DTOs (`UntrackReport`, `GitignoredListing`).
- F-000041 / T-000121 — `UntrackGitignoredDialog.svelte` (Svelte 5 runes, modeled on MergeChoiceDialog) with select-all / deselect-all / per-row checkboxes, mid-merge / mid-rebase block, other-staged info-warning, partial-error toast aggregation. 🧹 trigger in RepoDetail header next to 📚 Init docs (housekeeping cluster). 11 i18n keys × ru+en + 2 toast keys.
- T-000123 — current project name now appears in SyncScreen header (`Sync — {project}`) so the user sees scope at a glance.

### Changed
- T-000118 — `.gitattributes` added at repo root: `* text=auto eol=lf` baseline + per-extension overrides for source / data / binary file groups. Kills phantom CRLF modifications on Windows hosts with `core.autocrlf=true`.
- T-000124 — global AI-rules template tightened (propagates to `~/.claude/CLAUDE.md` on next global sync): retro delivered as one block instead of conversation-paced six turns; multi-branch flows (dev → master via merge) — assistant may `git commit` and `git push origin <branch>` on the integration branch without per-action approval (tags + release merges + final master push stay user-only); new section "Shell command portability" — avoid `&&` (fails on Windows PowerShell 5.1 default), prefer one command per invocation or `;` for cross-shell compatibility.
- Internal: cargo fmt baseline (27 files reformatted to rustfmt-clean) — pulled out as a separate commit so feature changes don't carry format noise.

### Fixed
- F-000041 / T-000121 smoke finding — Untrack button rendered in the middle of row 2 because two consecutive `.row-action` (margin-left: auto) flex siblings split the available space. Moved to row 1 next to Init docs with a margin override so Init Docs anchors the pair to the right edge.

### Tests
- 370 cargo / 72 vitest / 0 svelte issues on 495 files.

## [0.33.0] — 2026-05-17

Pre-launch polish before v1.0.0 public flip. Four streams: `docs/project.md` format consistency fix surfaced during dogfood, global AI-rules tightening (`docs/handlers.md` scope + Release lifecycle section), Top-3 hot formula broadening, and README hero/feature screenshots.

### Added
- **T-000112** new `## docs/handlers.md` subsection in `# API contract sync` of the global template — defines optional server-side internal handler notes file (transaction boundaries, side-effect chains, cross-cutting concerns), syncs symmetrically with `api.md` to `docs/server-api/handlers.md` (server → client) and `docs/microservice-api/<ms>/handlers.md` (microservice → parent server). Includes a hard rule forbidding handler-level documentation in `README.md` (cross-repo sync only propagates `api.md` + `handlers.md`; README stays sender-side, invisible downstream).
- **T-000113** new `# Release lifecycle` section in the global template, between `# Phase work workflow` (per-task) and `# Manual-smoke verification`. 11 stages (Request → Analysis → Spec → Spec review → Plan → Plan review → Implementation → Test → Release closure → Next-release plan → Retro) with soft permission-gated transitions and optional loop-backs on user request or forced circumstances. Each review stage is a 3-step procedure (assistant self-review for ambiguities/contradictions/gaps → clarification questions if real → user OK). Mandatory 6-point retro checklist (what worked / what didn't / release + project readiness / LLM session retrospective / user session retrospective / process lessons) stored as `project`-type memory file in auto-memory dir (`retro_v<X_Y_Z>.md`), not committed to docs/.
- **T-000115 + T-000116** Top-3 hot projects formula broadening. New weighted heat-score `critical × 50 + major × 15 + active × 1 + closed_in_period × 2 + tasks_done_in_period × 1` replaces the previous "active bugs only" filter — task-active projects now surface in top-3 when no severity bugs anywhere. Threshold: any non-zero signal qualifies. `top_hot_projects` SQL takes `Option<(period_start, period_end)>` — `Some` for dashboard window, `None` for Stats tab lifetime mode (sentinel `0001-01-01` / `9999-12-31` dates). Frontend chips extend to `N crit / N maj / N act / N closed · N tasks` (slash for bug-domain, middle-dot before task chip); native `title=""` tooltip on section header shows the full formula. Same fix mirrored in `top_hot_repos_in_project` for StatsSummary consistency.
- **T-000073** 8 hero/feature screenshots integrated into `README.md` + `README.ru.md` replacing TODO-placeholder comments: dashboard hero (Quarter period, KPI + top-3 hot + daily flow), repo bugs (severity/status/attempts variety), repo tasks (DataGrid with version column from T-000109), project graph (server centered, dashed cross-project edges), deploy master + deploy drill-down (Flutter, BUILD/DEPLOY/RUNTIME role variety), requirements sync (cross-repo REQ flow across 4 directions), settings (PAT/Appearance/Workspace/Templates/Global AI rules cards).

### Changed
- **`docs/project.md` template gitignored.** Contains user-specific local filesystem paths and regenerates on every sync — same regenerated-view family as `docs/todo.md` / `docs/done.md` / `docs/bug-reports.md`. Added to `.gitignore.tmpl`.

### Fixed
- **B-000013** `docs/project.md` section format consistency. Connected microservices and Parent projects sections were bullet-lists while Repositories was a markdown table — three sections now render as parallel tables with `| Microservice/Parent project | Server repo | Path | GitHub |` columns. Marker strings `_no local path configured_` and `⚠ server repo not resolvable` migrated into table cells; announcement-LLM grep behavior unchanged (matches docstring text inside cells). Global template `claude.md.global.tmpl` and `docs/formats/project-md.md` spec updated to reflect new table format.

### Tests
- 358 cargo (354 → +4 from T-000115: tasks-only-qualifies / closed-in-period-contributes / one-critical-dominates-50-tasks / lifetime-mode), 72 vitest (unchanged from v0.32.0), svelte-check 0/0/0 on 493 files. T-000114 subagent behavioral verification (3 parallel general-purpose agents simulating user prompts → checking template rule routing) — all PASSed, no rule-text refinement needed.

## [0.32.0] — 2026-05-15

Three small targeted tasks closing UX gaps from the v0.31.0 dogfood + a documentation-driven feature for the Tasks view. All from a single afternoon session.

### Added
- **T-000109** SemVer-aware version column in TasksTab + symmetric upgrade in DoneTab. The Rust todo-parser now tracks `## vX.Y.Z — <description>` section headers as a release-grouping signal and applies the inherited version to every task below until the next such header. Non-version `##` headers (`## Format`, `## Backlog`, etc.) are ignored — only `v<digit>...` activates the signal. Tasks above the first version header carry an empty version. `parse_todo_tasks` and `TodoTask` gain a `version: String` field; sync wires it into `tasks.version` on insert AND updates existing rows when a task moves between version sections (no event in `task_events` — metadata shift, not a workflow transition). DataGrid grows a `sortCompare?: (a, b) => number` column hook for custom comparators. New `src/lib/utils/semver.ts` exports `compareSemVer` (parses `MAJOR.MINOR.PATCH`, sorts pre-release tags before the matching release, falls back to `localeCompare` for non-semver values; null/empty sorts to the end). TasksTab gets a new "Version" column (sortable, text-filter, SemVer-aware sort); DoneTab's existing version column upgraded to the same comparator. Convention documented in `_global/claude.md.global.tmpl` line 50 — plain markdown readers still see headers as comments; Solo Dev Hub-style tools can opt into the release-grouping interpretation.
- **T-000110** `auto_detect` runner + `value_if_match` predicate mode. Previously the `auto_detect` block in `meta.json` was dead-spec — declared on `NODE_VERSION` / `GO_VERSION` but never executed, so users always got the static `default`. New pure-function runner `src/lib/api/auto-detect.ts` reads files via injected `readFile` callback (backed by the existing `readRepoFile` Tauri command) and applies the regex. Two modes: capture (existing — group `[1]` becomes the value; example: `NODE_VERSION` from `.nvmrc`) and predicate (new — `value_if_match` static string when regex hits; example: `PRE_BUILD_COMMAND = "npm run paraglide:compile"` when `package.json` contains `"@inlang/paraglide-js"`). `path` may be a single string or an ordered array — runner tries each in turn, stops on the first match. `DeployScreen.loadRepoConfig` calls the runner for every repo-scope placeholder with `auto_detect` AND empty stored value, persists results on first detect via `setRepoDeployConfig`. User overrides preserved (non-empty values are skipped); re-detection only fires when the field is cleared. `vite_static/meta.json` updated: `PRE_BUILD_COMMAND` gets predicate-mode auto-detect for Paraglide; `BUILD_OUTPUT_DIR` gets capture-mode auto-detect from `vite.config.{js,ts}` or `svelte.config.js`.

### Fixed
- **T-000111** Secrets-parser bare-multiline hint. When `parseEnvText` hits `missing '='` and a secret has already been parsed on this run, the error now reads `Line N: looks like a multi-line value for 'SSH_KEY'. Wrap it in triple quotes: SSH_KEY="""<newline>...<newline>"""` instead of the generic message. Generic message preserved when no secret has been parsed yet (orphan-line-first case). Hint fires once per run-on — `prevSecretName` resets after emit. Pattern dogfooded 2026-05-14 from T-000107 deploy where a bare-multiline SSH key paste failed silently with the generic error.

### Tests
- 354 cargo (350 → +4 from T-000109 parser + sync logic), 72 vitest (50 → +3 T-000111, +10 T-000110, +9 T-000109 semver), svelte-check 0/0/0 on 493 files (was 489 — added `auto-detect.ts` + `semver.ts` + the two new test files).

## [0.31.0] — 2026-05-14

Deploy config rework + third built-in template. The Go multi-env dogfood in v0.29.2 surfaced that repo-wide placeholders (`GO_VERSION`, `BINARY_NAME`, `ENTRY_POINT`, `APP_PORT`) lived per-env in `extras{}` — every env duplicated them, and divergent values produced "last Generate wins" surprises since they all render into a single shared `Dockerfile`. v0.31.0 fixes the storage model (T-000103) and ships a third deploy target (T-000107) on top of that fix.

### Added
- **T-000103** Repo-wide vs env-specific placeholder split. `repositories.deploy_repo_config TEXT NOT NULL DEFAULT '{}'` (migration v25) stores repo-scope values once per repo; per-env `extras{}` stays for env-scope only. Migration v25 reads each template's `meta.json` from the `templates` table, identifies placeholders with `"scope": "repo"`, lifts their value from the first env (ordered by `sort_order ASC`), strips them from all envs. First-env-wins on divergence with a `sync_events` row carrying JSON conflict detail (`{"conflicts":[{"key":"GO_VERSION","kept_env":"prod","kept_value":"1.26-alpine","discarded":[{"env":"test","value":"alpine"}]}]}`). Idempotent: skips the data-loop if `deploy_repo_config != '{}'`. DeployScreen gets a collapsible "Shared image settings" section above the env list; DeployDetail filters repo-scope placeholders out of its loop. Per-key autosave on blur (mirrors DeploySecretsTable to avoid B-000009 focus loss). Sticky DeployDetail header (`position: sticky; top: 0; z-index: 10`). Schema-aware render merger `template_render::build_placeholder_vars` sources `scope: "repo"` keys from `deploy_repo_config`, `scope: "environment"` (default) from `env.extras`. Activity feed (Timeline, RecentActivityFeed, DashboardActivityFeed) recognises `sync_type='migration'` with JSON parsing. +32 tests (314 → 346).
- **T-000107** Third built-in deploy template `vite_static` for Vite-based static SPAs (Svelte/React/Vue/Solid + Vite → `nginx:alpine` via SSH push + NPM upsert). Architectural twin of `flutter_web` (same downstream); differs only in build stage: `node:lts-alpine` + `npm ci` instead of Flutter SDK + dart-define. New derived value `@@DOCKERFILE_ENVS@@` (fifth in the family with `BUILD_ARGS` / `RUNTIME_ENV_ARGS` / `DOCKERFILE_ARGS` / `DART_DEFINES`) emits `ENV NAME=$NAME` per build secret — required for Vite because the npm-spawned process reads `VITE_*` from `process.env`, not from Docker ARG scope. Repo-scope placeholders: `NODE_VERSION` (default `lts-alpine`, auto-detects from `.nvmrc`), `BUILD_OUTPUT_DIR` (default `dist`), `PRE_BUILD_COMMAND` (default `true` = shell no-op; set to `npm run paraglide:compile` for Paraglide projects). `deploy.yml.tmpl` is a byte-copy of `flutter_web/deploy.yml.tmpl` (SSH + NPM machinery is shared). Reference target shape: Digital-mech-lab landing. +4 tests (346 → 350).

### Changed
- **Scope vocabulary split (T-000103 Task 2).** Two scope vocabularies now coexist in `meta.json`: `placeholders.<KEY>.scope ∈ {"repo", "environment"}` (default `"environment"`) and `required_secrets[*].scope ∈ {"deploy_repo", "environment"}` (no default — explicit). The `"deploy_repo"` rename (from the pre-v0.31.0 `"repo"`) disambiguates "this is a GH Actions Repository Secret, not an Environment Secret" from "this placeholder renders into a single repo-wide file". Pre-v1.0.0, no shipped users → no back-compat shim. Custom templates carrying the obsolete value fail to load with a human-readable error pointing at the exact field.
- **Strict-mode `meta.json` validation at seed + parse time.** `template_meta::validate_meta_json` runs on every bundled-template seed (`template_seeder.rs:42`); a bundled template carrying an invalid scope value fails app startup with a clear message. `parse_meta_placeholders` and `parse_meta_secret_hints` are the parser equivalents called from `render_files_for_deploy_env` — both reject unknown scope values rather than silently falling back. Frontend keeps reading freeform `label` / `description` / `default` / `type` / `auto_detect` straight from the raw JSON.
- **Go template (`templates/go/meta.json`)** bumped to `version: 5`. Four placeholders (`GO_VERSION`, `BINARY_NAME`, `ENTRY_POINT`, `APP_PORT`) now carry `"scope": "repo"`. Two NPM secrets renamed `"scope": "repo"` → `"scope": "deploy_repo"`.
- **Flutter_web template (`templates/flutter_web/meta.json`)** bumped to `version: 5`. Two NPM secrets renamed `"scope": "repo"` → `"scope": "deploy_repo"`.

### Tests
- 350 cargo (was 314 in v0.30.x — +32 from T-000103, +4 from T-000107), 50 vitest (unchanged), svelte-check 0/0/0 on 489 files (unchanged file count — vite_static template files are bundle assets, not TS sources).

## [0.30.1] — 2026-05-14

Second mechanical refactor pass on top of v0.30.0. Three more splits — `export.rs` by parser domain, `sync/claude_md.rs` un-bundled into three concerns, and `i18n/translations.ts` split by key prefix. Pure lexical move, no behavior change. All test suites unchanged (314 cargo, 50 vitest, svelte-check clean — file count 454 → 489 due to the new `i18n/strings/` files).

### Changed
- **T-000104** Split `src-tauri/src/export.rs` (1123 lines) into `src-tauri/src/export/` directory: `mod.rs` (barrel) + `util.rs` (shared pipe-parser, escape/unescape) + `bugs.rs` (v2 8-field format generate/parse) + `bugs_legacy.rs` (pre-v2 import path: `parse_header`, `parse_bug_entry`, `parse_markdown_legacy`) + `todo_done.rs` (F-021 todo/done parsers). Commit `4ca36e0`.
- **T-000105** Un-bundled `src-tauri/src/sync/claude_md.rs` (872 lines, three concerns) into focused files: `claude_md.rs` (448 lines — CLAUDE.md section rendering only), `project_md.rs` (238 lines, new — `generate_project_md` for cross-repo announcement Path lookups), `gitignore.rs` (221 lines, new — `sync_gitignore_section`). Commit `0684235`.
- **T-000106** Split `src/lib/i18n/translations.ts` (1594 lines, ~727 keys × ru/en flat objects) by key prefix into `src/lib/i18n/strings/<domain>.ts` (35 files, one per top-level prefix). Each file exports `ru` and `en` slices for its domain. Root `translations.ts` (now 116 lines) merges them at module init via spread. `TranslationKey` type-narrowing preserved via `as const`. Commit `336ec38`.

### Tests
- 314 cargo (unchanged), 50 vitest (unchanged), svelte-check 0/0/0 on 489 files (was 454 — added 35 `i18n/strings/*.ts` files).

## [0.30.0] — 2026-05-14

Pre-v1.0.0 mechanical refactor bundle. Six tasks (T-000093/094/095/096/097/102) split the four largest Rust modules and the TypeScript `types.ts` by domain. Pure lexical move + extraction — no behavioral change. All test suites stay green (314 cargo, 50 vitest, svelte-check clean).

### Changed
- **T-000093** Removed 9 no-op `*_stat` Tauri commands (`increment_bug_stat`, `decrement_bug_stat`, `add_attempts_stat`, `subtract_attempts_stat`, `increment_resolved_stat`, `transfer_bug_stat`, `reset_repo_stats`, `reset_all_stats`, `recalculate_all_stats`) — legacy stubs from the v0.16.0 stats-table→VIEW migration with bodies `Ok(())` and no callers. Frontend `tauri-commands.ts` wrappers removed too. Surviving 3 commands (`get_repo_stats_summary`, `get_project_stats_summary`, `get_project_graph`) kept under tightened section header.
- **T-000094** Split `src-tauri/src/db.rs` (7,314 lines, 261 methods) into `src-tauri/src/db/` directory: `mod.rs` (struct + ctor + free fns + `pub mod`) plus 10 domain sub-modules — `migrations` (967 lines), `projects` (978), `repos` (1,290), `bugs` (1,081), `dashboard` (787), `deploy` (805), `tasks_events` (339), `stats` (427), `timeline` (406), `graph` (194). Multiple `impl AppDb` blocks across files; API surface unchanged.
- **T-000095** Refactored `run_migrations` god-fn (~530 lines, 24 inline schema blobs) into a single dispatcher array of `(target_version, name, fn)` tuples calling per-version free fns (`mig_v1_initial` through `mig_v24_project_renames`). Each migration is now a standalone fn that takes `&Connection` — easier to read, easier to test, easier to add new ones. Per-migration tests live as neighbors of their migration fns.
- **T-000096** Extracted `run_count_with_project_filter(&self, base_sql, fixed_params, project_ids)` helper in `db/dashboard.rs`. Four dashboard counter call-sites (`count_active_bugs`, `count_active_bugs_with_severity`, `count_closed_bugs_in_period`, `count_opened_bugs_in_period`) collapsed from ~10 lines of `params_from_iter` + `extend(ids_refs)` boilerplate each to 5–6 lines. More complex queries (avg-attempts, top-hot, bugs-per-day, category-efficiency) kept their own SQL where the helper shape didn't fit.
- **T-000097** Split `src-tauri/src/sync.rs` (3,054 lines, ~30 free fns) into `src-tauri/src/sync/` directory: `mod.rs` (16-line barrel) plus 5 domain sub-modules — `fs` (path safety + file primitives, 334 lines), `requirements` (rename-replay + nested-folder migration, 489 lines), `claude_md` (CLAUDE.md / project.md section rendering, 872 lines), `bugs` (Bug MD↔DB sync, 900 lines), `tasks` (Task MD↔DB sync, 502 lines). No visibility promotions needed.
- **T-000102** Split `src-tauri/src/models.rs` (715 lines, 48 structs) into `src-tauri/src/models/` directory: `mod.rs` (barrel) + 10 sub-modules (`core`, `bugs`, `dashboard`, `deploy`, `graph`, `stats`, `sync`, `tasks`, `templates`, `timeline`). Frontend `src/lib/types.ts` (405 lines) collapsed to a 14-line barrel re-exporting from new `src/lib/types/*.ts` mirroring the Rust split. All 40 `from '$lib/types'` call-sites compile unchanged via flat `export *`.

### Tests
- 314 cargo (unchanged), 50 vitest (unchanged), svelte-check 0/0/0 on 454 files (was 444 — the new `types/*.ts` files counted).

## [0.29.2] — 2026-05-14

Hotfix collected from the multi-deploy Go dogfood session. Six bug-fixes and one template-rule clarification across the sidebar, deploy screen, dashboard, and Go template.

### Fixed
- **B-000006** DeployScreen drill-down state (env detail) survived repo navigation — switching to another repo in the sidebar kept rendering the first repo's env. Wrapped `<DeployScreen />` in `{#key repo.id}` so the component remounts on repo change and the drill-down resets.
- **B-000007** Reorder ▲/▼ buttons targeted a stale selection right after creating a new project. `handleCreateProject` now clears `selectedRepoId`, focuses the new project, and opens its screen — the reorder buttons become immediately actionable on the just-added project.
- **B-000008** Deploy tab content was clipped below the viewport when the env list or secrets table grew long. `RepoDetail` deploy tab was missing the scroll-container wrapper that Secrets and Stats tabs already had; added `.deploy-wrapper` mirroring that pattern.
- **B-000009** Secret value entry: typing-and-tabbing in DeployTable's per-secret input ran `await load()` after every save, full-reloading the list and stealing focus from the next textarea. Replaced with optimistic local update. SecretsPanel per-existing-secret edit moved to the same per-row autosave pattern so both screens share one mechanic.
- **B-000010** Generated workflow had empty `build-args:` and `docker run -e` lines even after marking secrets for inclusion. Root cause: `ensure_deploy_secrets_populated` defaulted unknown secrets to `role="deploy"` (which neither build nor runtime filters pick up). Changed default to `runtime` since meta hints already cover deploy infrastructure (SSH/NPM) and explicit build (Flutter API_BASE_URL); whatever the user adds outside hints is overwhelmingly app config. Also moved the `"-alpine"` suffix out of the Go Dockerfile template into the `GO_VERSION` value (default `"alpine"` = latest stable Go on alpine via Docker Hub auto-track); the prior `golang:@@GO_VERSION@@-alpine` template was brittle on empty values, `"latest"`, and double-suffix from user-entered full tags. Empty-required validation: meta.json now accepts `"optional": true` per placeholder; DeployDetail highlights empty required fields with a red border and blocks Generate. Go template: `migrations` COPY uncommented by default (Go web servers typically embed them), `@@BUILD_ARGS@@` / `@@DOCKERFILE_ARGS@@` placeholders wired through `docker/build-push-action` and Dockerfile builder stage.
- **B-000011** Top-3 hot projects meta line ("0 crit / 0 maj / 2 act") was hardcoded English. Moved to i18n keys (`крит` / `важн` / `актив` in Russian).
- **B-000012** Same stale-selection root as B-000007 but via `openProject` and `clickProjectInCollapsed` — clicking on a sibling project after moving a repo kept ▲/▼ targeting the moved repo. Both functions now clear `selectedRepoId` before setting `selectedProjectId`.

### Changed
- **Template wording** for the confirmed-bug cleanup rule in the global CLAUDE.md template — cleanup now fires on the user signal ("посмотри баги", "I added bugs", etc.) instead of "next time the LLM edits bug-reports.md for any unrelated reason". Confirmed rows no longer linger across sessions.

### Tests
- 314 cargo (was 311) — +1 each for default-role-runtime, GO_VERSION bare-alpine, GO_VERSION 1.26-alpine regression rename.
- 50 vitest, svelte-check clean.

## [0.29.1] — 2026-05-13

Patch release. Secrets input UX fixes across all three entry points so SSH-key-style multi-line values, inline `# comments`, and quoted values work consistently in the bulk `.env` paste, the per-repo-secret edit box, and the per-deploy-secret override box.

### Added
- `secrets-parser` now accepts dotenv-style single-line values: surrounding `"..."` / `'...'` quotes are stripped, `\n \r \t \\ \"` escape sequences are decoded inside double-quoted values (single quotes stay literal), and inline `# comment` after a value is dropped when preceded by whitespace. Triple-quote `"""..."""` block form unchanged. SSH keys can now be entered as a one-row value via `\n` escapes.

### Fixed
- DeploySecretsTable per-env override-value box was an `<input type="password">` and could not accept multi-line paste at all — making SSH_KEY override impossible without first creating an empty secret elsewhere and editing it in the repo-side box. Swapped to a `<textarea>` with `-webkit-text-security: disc` masking, matching the SecretsPanel per-secret-box pattern. The two boxes are now visually consistent.

### Tests
- +11 vitest cases in `secrets-parser.test.ts` covering inline comments, quote stripping, escape decoding, single-vs-double-quote semantics, unclosed-quote errors, and an SSH-key one-row round-trip. 50 vitest total, svelte-check clean, 311 cargo unchanged.

## [0.29.0] — 2026-05-13

Pre-screenshot polish bundle for the public launch. Two deferred review items (P7, KPI/StatsSummary drift) closed; multi-deploy Go isolation pinned by integration tests.

### Added
- **T-000092** `project_renames` table (migration v24) — symmetric to `repo_renames` but scoped to a project. `update_project` logs name changes; sync-preamble replays them as `microservice-api/<old>/ → <new>/` folder renames on parent server side. `repo_renames` did not cover this because the folder is keyed by project name (`projects.name`), not by repo canonical name. Idempotent via fs checks; collision (both `old/` and `new/` exist) surfaces as a manual-intervention warning. Flow doc `docs/flows/api-handlers-sync.md` updated with the rename-replay section.
- Multi-env Go integration coverage — three new tests in `render_deploy_tests` verifying same-repo prod+test renders produce env-isolated `deploy-{name}.yml` (network, branch, domain, container, runtime secrets) and an env-agnostic shared `Dockerfile` when repo-wide placeholders (`GO_VERSION`, `BINARY_NAME`, `ENTRY_POINT`, `APP_PORT`) match.

### Fixed
- **T-000091** Dashboard KPI5 `avg attempts` (reads `bug_events.entered_testing` count) drifted from per-repo / per-project `StatsSummary` (reads `bugs.fix_attempts`) after running `migrate_bugs_for_repo` on a freshly added repo with existing MD content. Cause: `migrate_bugs_transactional` inserted bugs with `fix_attempts > 0` but did not create synthetic `bug_events`, and `backfill_bug_events_for_existing` had a global one-shot guard that skipped subsequent migrations. Fix: synthesize `created` + N×`entered_testing` + optional `confirmed` events inside the migration transaction, mirroring the backfill logic. Invariant `COUNT(entered_testing) == bugs.fix_attempts` now holds at all entry points.

### Tests
- 311 cargo tests (was 308): +1 for T-000091 migration→events synthesis, +3 for T-000092 project_renames, +3 for multi-env Go isolation, +1 for v24 schema migration.

## [0.28.0] — 2026-05-12

Second code-review pass after v0.27.1 — 32 findings across 4 domains (bug/stats/dashboard, tasks/timeline/datagrid, cross-repo sync, deploy/secrets/settings). All addressed across 4 batches: 3 critical + 8 high + 11 medium + 9 polish + 2 deferred (P7 microservice-api rename-replay needs new schema, P10 COMPOSE_SERVICE copy UX is a design call). No new features, no schema migrations.

### Fixed (critical)
- **C1 | `confirm_requirement` deletes wrong microservice pair when NNN collides** — the server→MS branch iterated all connected microservices and deleted from the first whose filename matched, with no target disambiguation. Each MS's REQ folder has its own NNN counter, so two MSes can independently carry `REQ-001.md` — clicking ✓ on one row erased the sibling. Tauri command now takes `target_repo_id`, frontend `SyncScreen.handleConfirm` resolves both source and target via `getDisplayName`. Includes M8 fix: source role other than `client*`/`server` (e.g. `tool`/`landing`) now returns an explicit error instead of silently no-op'ing through the MS iteration path.
- **C2 | `valid_transition` allowed LLM `testing → confirmed`** — the function whitelisted the transition while comments insisted it was UI-only. An LLM writing `status: confirmed` in `bug-reports.md` bypassed the user-verification gate. Removed `testing → confirmed` and `testing → rejected` from the whitelist; `confirmed_at` is now set exclusively via the UI `resolve_bug` command. Test renamed to `test_reconcile_rejects_testing_to_confirmed_from_md` asserting the new guard.
- **C3 | `DeployDetail.load()` early-exited when `repo` not yet reactive** — `repo` is `$derived` from `$allRepos`, which loads in parallel and may not be ready at mount. The previous `if (!env || !repo) return` silently skipped the GitHub Environment auto-ensure and branches fetch with no retrigger. Split into env-fetch on mount + `$effect`-driven GitHub-side bootstrap that fires once when both are resolved.

### Fixed (high)
- **H1** `refreshBugs` now skips reconcile for remote-only repos (no `local_path` → `bugs_migrated_at IS NULL` → error toast on every bug-tab remount). Store tracks `currentRepoHasLocalPath` alongside `currentRepoId`.
- **H2** Removed legacy `backend` / `network` from `BugItem.defaultCategories` (not in the 9-value DB CHECK enum since v0.13.12 — picking them produced raw SQLite error toasts). Added `auth` instead.
- **H3** Timeline `kind` / `repo_ids` / `project_ids` filters pushed into the SQL `WHERE` clause before `LIMIT/OFFSET`. Previously Rust filtered after fetch — when most rows got filtered out the frontend saw `r.length < PAGE_SIZE` and stopped paginating with matching events still on later pages. `search` substring stays in Rust.
- **H4** DoneTab date column + default sort changed from `created_at` (task-creation date, often months before completion) to `updated_at` (set by `update_task_source` on todo→done transition).
- **H5** Historical done.md entries with empty `dt.date` (no section header context) now fallback to `done.md` mtime instead of `todo.md` mtime — the entry originated in done.md, not todo.md.
- **H6** `sync_tasks_for_repo` now resolves split-state where the same `task_id` exists in both `todo` and `done` sources (post-crash or manual MD edit listing in both files) by dropping the `todo` duplicate. `done` wins because it reflects later intent. +1 unit test.
- **H7** `delete_pat` also wipes the legacy keyring entry (`github-repo-manager`). Without this, `migrate_legacy_pat` resurrected the deleted token on the next cold start.
- **H8** `write_deploy_files` Timeline event records `written.len()` rather than `files.len()` — path-rejects and write failures no longer inflate the metric. Migrated event details emission to `serde_json::json!` for consistency with H4 batch from v0.27.1.

### Fixed (medium UX)
- **M2** BugItem comment row now visible whenever a comment exists, not only when `fix_attempts > 0`. Previously a comment set in `created` / `in-progress` state was invisible until the first testing transition.
- **M3** Timeline removed double `loadFirstPage` on deep-link mount — the `$effect` already fires on initial mount.
- **M4** DataGrid filter dropdown closes on outside-click + Esc via `svelte:window` listeners.
- **M5** Server's `docs/api.md` absent during client sync is no longer pushed to `errors` — silent skip, symmetric with `handlers.md`.
- **M6** `init_docs_for_repo` surfaces `"(project.md + CLAUDE.md skipped — repo has no project assigned)"` in the result list for orphan repos so the user sees what was intentionally omitted.
- **M7** `replay_rename_in_dir` returns `RenameOutcome { Renamed, NoOp, Collision }` enum instead of ambiguous `bool`. Callers now surface collisions as explicit warnings.
- **M9** DeployDetail Generate button reflects workflow-stale state after secret role changes (build/deploy/runtime cycle). Amber tint + "Regenerate workflow files" label + tooltip. `DeploySecretsTable` takes `onRoleChange` callback prop.
- **M10** DeployDetail surfaces a YAML-unsafe-value warning before the Generate button when placeholder values contain chars that break YAML in unquoted scalars (`:`, `#`, quotes, backticks, newlines, leading flow-indicator).
- **M11** Updater silent-mode preserves error category for `network` / `signature` / `unknown` — only `notFound` (expected on private repo pre-public-flip) stays quiet so the About card can surface real errors on next user-initiated check.

### Fixed (polish)
- **P1** `addBug` store default severity aligned 'minor' → 'medium' to match the UI call site.
- **P2** Comment on `active_bugs` KpiCard explaining intentional absence of compare-period delta (point-in-time metric).
- **P3** `DashboardTopHot` meta line shows `major` count alongside `critical` and `active` — backend sort weighs critical → major → active.
- **P4** DataGrid search placeholder migrated to i18n key `grid.searchPlaceholder` (ru + en).
- **P5** `parse_done_entries_in_period` accepts legacy `DD.MM.YYYY` / `DD/MM/YYYY` date headers (matching `parse_done_tasks` tolerance). Normalizes to `YYYY-MM-DD` for range comparison.
- **P6** "No clients found" warning suppressed when server is also missing — server-only build-out phase is a legitimate state, no warning spam.
- **P8** `SyncScreen.loadRequirements` migrated from `onMount` to `$effect(projectId)` — reloads on project change without unmount.
- **P9** `AppDefaultsScreen.excludeFiles` moved to a module-level const so `TemplateEditor.$effect` doesn't re-fire on every parent render.

### Deferred
- **M1** (Dashboard KPI5 vs `StatsSummary` avg attempts drift) — theoretical, only after `migrate_bugs_for_repo` imports without backfilling `entered_testing` events. Requires structural rework to unify data sources. → v0.29.0.
- **P7** (`microservice-api/<project-name>/` rename-replay) — needs a new `project_renames` table (`repo_renames` is repo-scoped only). → v0.29.0.
- **P10** (COMPOSE_SERVICE copy-from-CONTAINER_NAME direction) — design call (CONTAINER_NAME often = COMPOSE_SERVICE + env suffix); a better tooltip is the right fix, future Deploy UX pass.

### Tests
- 303 cargo passing (+1 from H6 split-state test, net after C2 test rename)
- svelte-check 444 / 0 errors / 0 warnings

## [0.27.1] — 2026-05-12

Patch release: code review fixes — 2 critical bugs + 5 important issues + 1 cleanup. No new features, no schema changes.

### Fixed
- **Critical | ✓ Confirm button in SyncScreen silently no-ops for all GitHub-backed repos** (regression since v0.25.0). After B-000001 fix `Repository::display_name()` was changed to return the last segment of `github_name` (`web-app-client`, not `owner/web-app-client`), but `findRepoId` in [SyncScreen.svelte:57](src/lib/components/SyncScreen.svelte#L57) was still matching against the full `r.github_name`. Result: every confirm click on a GitHub repo returned `null` and exited silently — backend was never called. Fix: replace the comparison with `getDisplayName(r) === name` so the TS side mirrors Rust's semantics. Local-only repos accidentally worked through the description fallback.
- **Critical | Path traversal in `write_deploy_files`** — `meta.json` `file_targets` was joined onto repo root without validating against `..`-escapes or absolute paths. A user-edited template via TemplatesScreen could write outside the repo root. New helper [sync::is_safe_subpath](src-tauri/src/sync.rs) rejects absolute paths, drive letters, `..`, and root-component paths. Applied as a guard in [write_deploy_files](src-tauri/src/lib.rs#L2553) (rendering loop) and in [read_repo_files](src-tauri/src/lib.rs#L2532) (symmetric read-side). +4 unit tests (`test_is_safe_subpath_accepts_normal` / `_rejects_parent_dir` / `_rejects_absolute` / `_rejects_windows_absolute`) → 302 total.
- **`NaiveDate::succ_opt().unwrap()` panic risk** on Dashboard daily flow loops — replaced with `match ... break` in [lib.rs:1021](src-tauri/src/lib.rs#L1021) and [db.rs:2951](src-tauri/src/db.rs#L2951). A malformed or far-future date filter (`9999-12-31`) would have eventually overflowed and panicked the IPC thread.
- **JSON injection in event details column** — `record_deploy_secret_event` and `record_secret_event` interpolated `secret_name` / `action` directly into a raw JSON string via `format!`. Replaced with `serde_json::json!({...}).to_string()` so quotes and special chars in input no longer corrupt the stored JSON.
- **`SyncResult.errors` false positives for non-standard projects** — `sync_project` unconditionally pushed "No server found" / "No clients found" even when the project was a microservice (intentionally has neither). Now scoped to `project_type == "standard"`. UI warning toasts on every sync of a microservice project stop firing.
- **`migrate_flat_to_nested` partial-copy rollback** (sync.rs Case C, multi-parent same-content branch) — if `fs::copy` failed mid-loop after earlier copies succeeded, the code early-returned leaving ghost files in some parent subfolders. Now rolls back successful copies and emits a warning, leaving the flat source intact for retry on the next sync.
- **`read_repo_files` accepted raw `local_path` from frontend** — refactored to take `repo_id` and look up the local path from DB (mirrors `read_repo_file`'s shape). Closes a wider-than-necessary read surface; the frontend caller in [DeployDetail.svelte:176](src/lib/components/DeployDetail.svelte#L176) updated to pass `repo.id`.

### Removed
- Dead TypeScript interface `DeployManifest` in [types.ts](src/lib/types.ts) — corresponding Rust type was replaced with `DeployEnvironment` in v0.18.0. Nothing imported it anymore.

## [0.27.0] — 2026-05-12

### Changed
- **T-000090 | Template: explicit reverse-direction disclaimer for REQ** — hardening of the `# Cross-repo requirements` section in the global CLAUDE.md template after a live-session misuse: a server-LLM wrote a "REQ for the admin" and placed it in `docs/client-requirements/<client>/` inversely — what was actually an announcement. Changes: (1) in `## Folders`, after the flat/nested explainer, an explicit note was added: "Reverse directions (server → client, microservice → parent server) do not exist as REQ — sender-initiated changes flow through announcements". Mirrors the disclaimer already present in `## Directions` of the announcement section. (2) In `## LLM policy > LLM must NOT:` a new bullet was added — "author `REQ-*.md` in own recipient-folder (server's `client-requirements/`, microservice's `server-requirements/`)" — those folders are populated by Solo Dev Hub from the sender's outgoing folder, not written by hand; a REQ written there will not propagate and will be mistaken for an incoming request. Server→client and microservice→parent-server initiatives travel via announcements, not REQ.
- **T-000081 | Project CLAUDE.md full refactor** — compressed the inline version-history blob (v0.16→v0.25 inside "Ключевые решения") into a compact "Эволюция" section with one-liners per version (details live in Changelog.md anyway). Stale link cleanup: product display name "GitHub Repo Manager" → "Solo Dev Hub", autoupdate endpoint URL updated to `solo-dev-hub` repo, stale `docs/doc1_global_rules.md` / `doc2` / `doc3` references replaced with current paths (`docs/flows/`, `docs/formats/`, global template). Test count re-baselined to 298. Components table consolidated (Dashboard sub-components grouped into one row). Aligned with global template section taxonomy.
- **T-000089 | Changelog EN + RU split** — renamed `Changelog.md` (Russian) to `Changelog.ru.md`, created English-primary `Changelog.md` as the public-facing changelog. Pre-v0.16 versions condensed to one-liners (historical). The English version will be kept primary going forward; Russian mirror maintained in parallel.

### Added
- **T-000084 | GitHub repo description + topics** — public-launch SEO/discovery preparation. Applied via GitHub web UI on 2026-05-12 (Settings → About). Description: "Solo developer's portfolio cockpit. Bugs, requirements, deploy — all in markdown." (matches README hero, 80 chars, well under the 350-char limit). Topics (12): `tauri`, `svelte`, `sveltekit`, `rust`, `project-management`, `github`, `solo-developer`, `indie-dev`, `bug-tracker`, `deploy-automation`, `developer-tools`, `desktop-app`. Last two added on second-agent review for broader discoverability. Topics work even on a private repo; they become visible only after the public flip (T-000064 in v1.0.0).

## [0.26.1] — 2026-05-12

### Added
- **F-000040 | Cross-repo announcements (proactive push)** — new section in the global CLAUDE.md template for unsolicited information that does not fit the REQ/receipt pattern. Two directions: server→client (sender writes directly to `<client-path>/docs/server-announcements/<sender-canonical>/ANNOUNCE-NNN_<slug>.md`) and microservice→parent-server (mirror, into `docs/microservice-announcements/<ms-project>/`). Recipient reads + deletes = implicit acknowledgement (audit trail in recipient's git history). No app-side sync, no receipts, no confirm-✓. Sender obtains recipient's local path from its own `docs/project.md` — either the `## Repositories` Path column (for clients) or `## Parent projects` (for parent servers, now with path after extending `generate_project_md`). If path is missing ("no local path configured"), the announcement is not deliverable and the sender surfaces a gap in its own todo. Explicit carve-out from the rule "LLM never copies across repo boundaries" — announcements are the one allowed exception; REQ is not. Use cases: server-initiated change affecting client (e.g. new admin endpoint requires client integration); side-effect change affecting other clients; post-internal-review rework affecting client; MS-side change affecting parent. **NOT** for "client asked → server did → integration notes" — those go into the REQ receipt's `## Comment:`.

### Changed
- **`docs/project.md` Parent projects section** now includes the local path of the parent server-repo: `- **<parent-name>** — server repo: <name> (path: <local-path>)` or `(no local path configured)`. Sourced from `db.server_repo_of_microservice(parent_id)` + `.local_path`. Required by F-000040 for MS→server announcement push: the MS-LLM derives the target filesystem path from its own project.md without cross-repo sync infrastructure. +2 unit tests (`test_generate_project_md_microservice_parent_includes_server_path`, `test_generate_project_md_microservice_parent_without_server_path`) → 298 total.
- **T-000086 | F-000040 template clarifications** — two refinements to the `# Cross-repo announcements` section in the global CLAUDE.md template, surfaced during a pilot review by a subagent. (1) **NNN counter behavior** — an explicit rule for non-empty folders: use `max(existing NNN) + 1`; NNN is a monotonic counter, not a slot allocator. Closes the case where some entries were previously acknowledged and removed — new numbers still go after the maximum used, never reusing freed slots. (2) **Threshold: actionable impact required** — a new `### Threshold` subsection after the main "When to use" table. Strict criterion: an announcement is appropriate only when the recipient would need to take action (change code / config / behavior). Mere existence of a sender-side change (e.g. a new admin-only endpoint) is not enough; pure surface additions flow through `docs/api.md` sync. Positive criterion (helper for unsure-senders): if the recipient must change code/config/behavior to keep working — write an announcement; if they can continue and adopt later via api.md — don't. Rationale: excessive announcements devalue the channel.
- **T-000085 | docs/flows/cross-repo-announcements.md** — new flow doc for the F-000040 channel, mirroring the structure of `microservice-server-sync.md`. Contents: model (one-way push, two directions, no app-side sync), "When to use vs REQ receipt" table + threshold/positive criterion summary, lifecycle (server→client example with rate-limit header), microservice→parent-server flow (mentioning project.md path lookup and the v0.26.0 extension), "when appropriate" scenarios (sender-initiated / side-effect / post-review-rework / deprecation) vs "when not" (admin-only surface / silent fix / reactive case / reverse REQ / undefined impact), "Where Solo Dev Hub helps / does not" table (app participates only in `generate_project_md`), carve-out from the no-cross-repo-writes rule with justification via flow asymmetry, cross-reference to the normative H1/H2/H3 in the global CLAUDE.md template and to `microservice-server-sync.md` § Triangular flow for REQ-based flows.
- **T-000088 | RepoDetail header — 2-row chip layout** — header rewritten after iterative design review with the ui-ux-pro-max skill (variant C). Replaces the original 5-row layout with a compact 2-row chip-based version: (1) `[lang] last-pushed · 📁 path [Specify folder]` with `[📚 Update repo docs]` on the right; (2) editable chips `[Project: ▼] [Role: ▼] [Deploy template: ▼]` with `🗑 Delete` on the right. Removed: back button "Back to Dashboard" (Dashboard is available via top-bar + sidebar; the button was redundant and mislabeled — always navigated to Dashboard, not "back"), the header-top cluster with role-badge/project-tag (values duplicated by the chips below), `repo.description` (low signal, noisy), derived `roleLabel`/`roleIcon`/`projectName` (no longer used), `ROLE_ICONS` import. Editable controls styled as pill chips (radius 14px, surface bg, accent border on hover) — native `<select>` styled transparent. Delete button — ghost (transparent border at rest, danger-border on hover, no "repository" word — context is the header). New CSS classes: `.chip`, `.chip-label`, `.chip-select`, `.row-action`, `.meta-dot`. Removed CSS: `.header-top`, `.header-right`, `.back-btn`, `.repo-desc`, `.settings-row`, `.actions-row`, `.meta-pair`, `.meta-label`, `.role-badge`, `.project-tag`, `.inline-select`. HTML preview of iterations at `docs/superpowers/plans/2026-05-12-repo-detail-header-variants.html`. The same approach was applied to **ProjectDetail** in parallel — back button "← Back" removed (hardcoded to Dashboard; redundant with top-bar + sidebar), including the non-found state; `header-top-row` div, `goBack()` function, CSS `.header-top-row` / `.back-btn` removed. Dead i18n keys cleanup: `repoDetail.backToRepos`, `repoDetail.backToReposTooltip`, `project.backToRepos` (ru + en). Adaptive narrow-window behavior: chips got `white-space: nowrap` + `flex-shrink: 0` (the "Deploy template:" label no longer wraps to two lines in a narrow window). Action buttons collapse to icon-only via a container query `@container repo-header (max-width: 760px)` — `.sticky-header` is declared a named size-container, below the threshold `.row-action .btn-label` is hidden and only icon + tooltip remain. The labels "Update repo docs" and "Delete" are wrapped in `<span class="btn-icon">` + `<span class="btn-label">`. The `📚` emoji was removed from the i18n value `repo.initDocsButton` (now lives in the template as an icon-span).
- **Dark theme contrast in native `<select>` dropdowns** — added `color-scheme: dark` on `:root` / `[data-theme="dark"]` and `color-scheme: light` on `[data-theme="light"]` in `app.css`. This is the standard hint asking the browser to use a dark native UI for scrollbars, dropdowns, datepickers. Previously the native `<option>` popup was rendered by WebView2 with OS-default white background → gray text became unreadable. Additional fallback `option { background: var(--bg); color: var(--text); }` for platforms that don't honor color-scheme.
- **T-000080 / T-000079 | Deploy moved from a top-level screen into a RepoDetail tab** — previously Deploy opened as a separate screen route via the 🚀 button in the RepoDetail header (`currentScreen.set({name: 'deploy'})`). Architecturally this is a master-detail inside a single repo (deploy-instance list → drill-down per env), so it logically belongs next to Bugs/Tasks/Done/Changelog/Secrets/Stats. The tab is inserted between Changelog and Secrets. Symmetric with other tabs: state is local (`$state<Tab>`), drill-down (selected env) lives inside DeployScreen rather than ui-store, and resets on tab switch. Closes T-000079 (repo context is obvious from tabs-nav + RepoDetail header). Changes: drop `'deploy'` from the `ScreenName` union in ui-store, drop the route in `+page.svelte`, drop back-button + H2 header in `DeployScreen.svelte`, drop `openDeploy()` + 🚀 button + `.deploy-btn` styles in RepoDetail, drop dead i18n keys (`deploy.back`, `deploy.deploymentsTitle`, `repo.deployButton`), add new i18n keys (`repo.tabDeploy`, `repo.deployBlocked`) × ru/en. Empty-state if the repo has no `github_name` or `deploy_target` (with instructions to set them in the header).

## [0.25.0] — 2026-05-12

### Added
- **T-000078 | Triangular REQ-flow rules in the global CLAUDE.md template** — extends the `# Cross-repo requirements` section for the client → server → microservice case. Two new H2 sections: `## Receipt format` (4 hard-enforced status values: `implemented` / `partially` / `declined` / `clarification-needed` + rewrite workflow on the clarification-loop) and `## Forwarding (triangular flow)` (Server-side responsibility — classify/forward/wait/resume; linkage header `Forwarded-from: <client>/REQ-NNN` for chain-tracing; MS-side responsibility — ignore client identity, audience-via-body). LLM policy extended with a rule to ignore the `Forwarded-from:` header as server-side metadata. Sync flow disambiguation: a final receipt + unhappy sender writes REQ-N+1; a `clarification-needed` receipt → sender updates the original REQ inline. The old H3 `### Receipt content (convention, not enforced)` removed — clashed with the hard-enforce Rule 4. `### Sync state` promoted from H3 to H2 (lost its parent). Behavioral validation via 5 fresh-subagent scenarios on pre-impl drafts (all PASS, coverage: 4/4 rules, 4/4 status values, 4 edge cases — multi-MS, clarification-loop, audience leak, resuming across sessions). The flow doc `docs/flows/microservice-server-sync.md` got a Triangular flow section (lifecycle + Solo Dev Hub vs LLM responsibility table).
- **T-000075 | `CONTRIBUTING.md`** — pre-public-launch artifact: build prerequisites (Node v18+, Rust, MSVC Build Tools, WebView2), getting started, project layout, code style (Rust + TS/Svelte), commits (Conventional Commits), tests, PR rules (target `dev`, not `master`), AI-agent section (link to CLAUDE.md), releases (link to RELEASING.md).
- **T-000076 | `.github/FUNDING.yml`** — `custom: [boosty.to/sgonnovdm/donate]` so the Sponsor button appears in the repo header after the public flip. The TON wallet stays in README + About (FUNDING.yml does not support crypto).
- **T-000062 | README RU+EN drafts (public-launch quality)** — text-only pass: marketing-tone preamble (3 paragraphs: tagline / problem+AI-failure-mode kicker / solution), AI-bug-closure with safety net as feature #1 (4 guarantees: protected fields, auto-attempts counter, explicit user confirm, full event log), Why / Features / Tech Stack / Getting started / Development / Roadmap / Support / License, link to Russian version `README.ru.md` at the top of English. RU tagline — «личный пульт управления» (EN — "cockpit"). Screenshots split out into T-000073 (placeholders with captions in both files).
- `LICENSE` — MIT, previously only in `package.json` without a file.

### Changed
- **T-000063 | Technical identifier rebrand**: Cargo `[package].name` (`github-repo-manager` → `solo-dev-hub`) + `[lib].name` (`github_repo_manager_lib` → `solo_dev_hub_lib`) + `main.rs` call site, `tauri.conf.json` identifier (`com.user2.github-repo-manager` → `com.solodevhub.app`), `package.json` name + regenerated `package-lock.json`. DB path migration `%LOCALAPPDATA%\github-repo-manager\data.db` → `%LOCALAPPDATA%\solo-dev-hub\data.db` via copy-once on first start (idempotent, legacy stays as a recovery breadcrumb). Keyring service rename `github-repo-manager` → `solo-dev-hub` via `migrate_legacy_pat()` (read legacy → write new → delete legacy, idempotent, best-effort). Autoupdate break: v0.24.x → v0.25.x is a fresh install (new identifier = new Windows app entry); v0.25.x → v1.0.0 will work cleanly.
- **T-000061 | Display-name rebrand "GitHub Repo Manager" → "Solo Dev Hub"**: `productName` in `tauri.conf.json` + window title + Cargo description + auto-generated MD footers + i18n strings `appDefaults.syncGlobalConfirm` (ru+en) + About `githubUrl` + README title + RELEASING.md / formats / deploy_template_spec / release.yml releaseName.
- **Autoupdate endpoint** → `https://github.com/SgonnovDmGit/solo-dev-hub/releases/latest/download/latest.json`. The repo stays private until the v1.0.0 public flip — `latest.json` is not served without auth, so autoupdate is paused on v0.25.x. The pubkey is already fresh (regenerated in T-000059).
- **T-000060 | Release flow on master/dev split**: all release-cycle commits land on `dev`, release = fast-forward into `master` + tag. Hotfixes directly on `master`, then `git rebase master` on `dev`. Documented in `docs/RELEASING.md` under "Branches" + suggested git aliases.
- **CI lint**: removed the `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` env line in `.github/workflows/release.yml` (the current solo-dev-hub key has no password). Marked optional in `docs/RELEASING.md`.
- **F-000037 | Deploy: CONTAINER_NAME secret → placeholder** + UI rework. Previously CONTAINER_NAME was stored in GitHub Environment secrets — but that's not secret data, just a per-env container name. Moved to a placeholder (`extras` JSON in SQLite per deploy_env). `${{ secrets.CONTAINER_NAME }}` in `deploy.yml.tmpl` (3 places × 2 templates) → `@@CONTAINER_NAME@@`. After the next "Generate workflow files", the value is baked directly into `.github/workflows/deploy-{env}.yml` (visible in the repo — but the container name is already public via domain/labels, no risk uplift). Logical placeholder reorder in `meta.json`: WORKFLOW → IMAGE_TAG → DOMAIN → DEPLOY_BRANCH → NETWORK_NAME → CONTAINER_NAME → COMPOSE_PROJECT → COMPOSE_SERVICE → (language-specific). UI: copy ↩ button to the right of Service Label (99% of cases = container name). REQUIRED_KEYS gate (Generate button) now includes CONTAINER_NAME. Migration: legacy `CONTAINER_NAME` secret in GitHub Environment remains orphaned (harmless), user fills the placeholder in DeployDetail. Stale `CONTAINER_NAME_PROD` references in `deploy_template_spec.md` + `flows/deploy-flow.md` removed.

### Fixed
- **GitHub Environment auto-ensure on DeployDetail open** — the GH Actions linter complained `Value '<env-name>' is not valid` for a workflow with `environment: <name>` if no matching Environment object existed in `Settings → Environments`. Several cases where the GH-side env was missing: (1) legacy envs from migration v20 (`deploy_manifests` → `deploy_environments`) auto-created with `name='prod'` in DB, but `createEnvironment` PUT was never called; (2) if an env has no override-secret, the implicit chain via `createOrUpdateEnvironmentSecret` also didn't fire, env stayed DB-only. Fix: `createEnvironment(owner, repo, env.name)` is now idempotently called in `DeployDetail.load()` (on mount) — covers all entry paths (open existing / clone / fresh create). PUT is a no-op if it already exists. API errors are surfaced via warning toast (i18n `deploy.envCreateFailed`) so PAT permission issues / fine-grained PAT without "Environments: write" are diagnosable.
- **Deploy YAML build-args indent (10→12 spaces)** — `render_build_args` in `template_render.rs` joined multi-secret lines with `\n          ` (10 spaces). In the template `@@BUILD_ARGS@@` sits at 12 spaces under `build-args: |`. With >1 secret, the second and following landed at 10 spaces — becoming siblings of `build-args` rather than continuations, breaking the YAML: `APP_API_KEY: "${{ secrets.APP_API_KEY }}"` was interpreted as a separate key in the neighboring map. Pre-fix code comment was lying ("Indent = 10 spaces … matches template"). Fix: `\n            ` (12 spaces) + regression test that renders the real flutter_web template with 3 secrets and asserts column 12 for each. 296 cargo tests pass.
- **B-000005 (critical) | Deploy files were not written to the folder** — TS↔Rust API mismatch in `write_deploy_files`. TS in `DeployDetail.svelte:178` mapped `RenderedFile[]` via `(f) => ({rel_path: f.path, content: f.content})`, renaming the field `path` to a non-existent `rel_path`. The Rust struct `RenderedFile` expects `path` without rename — serde failed on missing field, the command returned Err, files were not written. Silent across prior releases (the catch showed a toast, but the user might not have seen it). Fix: pass `toWrite` directly (already a correct `RenderedFile[]`). In parallel, the `writeDeployFiles` type in `tauri-commands.ts:452` was fixed — it was an anonymous `{rel_path; content}[]` + `{written; skipped}` shape; `skipped` also does not exist (Rust returns `errors`). Now references shared `RenderedFile` and `WriteResult` from `types.ts` — guarantees a single contract between the two sides.
- **B-000004 | DeployScreen secrets refresh button** — added ↻ "Refresh from GitHub" in `DeploySecretsTable.svelte` header-row, mirroring the SecretsPanel pattern. Reuses i18n key `secrets.refresh`.
- **Deploy_secrets orphan cleanup on meta.json change**: `ensure_deploy_secrets_populated` now additionally DELETEs rows whose `secret_name` is in NEITHER current GitHub repo secrets NOR `meta.json` required_secrets. Previously the row lived in `deploy_secrets` forever — after F-000037 moved CONTAINER_NAME from secret to placeholder this left an orphan row in DeployDetail. The caller must invoke only with a successfully-fetched `repo_secret_names` (empty-due-to-failure would prune legitimate rows). +1 cargo test → 295 total.
- **B-000003 | Deleted repo secrets did not disappear from the UI until restart**: the GitHub `list secrets` endpoint has eventual consistency — a refetch immediately after DELETE may still return the deleted secret for several seconds, and the old code (`loadSecrets()` after delete) re-showed it. Fix in `SecretsPanel.svelte`: (1) optimistic update — `existingSecrets` is filtered locally immediately by `succeeded` deletes; (2) filtered refetch — after refresh, the fresh response from GitHub is additionally filtered by `deletedSet` (denylist) so stale responses cannot resurrect a deleted entry; (3) ↻ "Refresh from GitHub" button in the "Current secrets" header for manual reload in any staleness scenario.
- **B-000001 | SyncScreen showed `owner/repo` instead of `repo`**: backend `Repository::display_name()` returned the full `github_name`, while frontend `getDisplayName()` already returned the last segment — Rust↔TS asymmetry leaked through `RequirementInfo.source_repo / target_repo` (18 sites) in SyncScreen. Rewrote `display_name()` symmetric to the frontend (`gh.rsplit('/').next()`). All 18 RequirementInfo sites + sync-error logs cleared automatically. `canonical_folder_name()` stays separate — it's the SoT for filesystem folder names with a different fallback (`local-<id>`). +4 unit tests.
- **B-000002 | "Update repo docs" now covers project.md and CLAUDE.md**: the `init_docs_for_repo` command previously only touched user-ownable skeletons (`todo.md`, `bug-reports.md`, `.gitignore`); app-owned files (`project.md`, the `CLAUDE.md` section) were updated only from `sync_project`. Now it idempotently regenerates both — the button mirrors the pre-phase of Sync for one repo. For orphan repos without `project_id` the app-owned part is skipped (nothing to render the project context from).
- **B-000002 (part 2) | Silent skip in `sync_project` now reported in errors[]**: if a repo has no `local_path` or the folder is missing on disk, `sync_project` used to silently skip (project.md/CLAUDE.md/.gitignore not written, no warning in toast). Now an explicit error is pushed — the user sees the reason. Applied to both loops (own repos + microservice server-repos).
- The button "📚 Initialize docs" → "📚 Update repo docs" / "📚 Обновить документацию репозитория". "Init" implied one-time, while the button is idempotent and now overwrites app-owned files every time.

## [0.24.2] — 2026-05-07

Diagnostics + microservice reverse-lookup patch.

### Added
- **B-000018 | Microservice → reverse-lookup to parent servers** (T-000070): when opening an MS project, `list_project_requirements` additionally collects requirements and api/handlers from connected parent servers. From a microservice, you can see all requirements targeting it. New flag `RequirementInfo.is_reverse_lookup` distinguishes rows on the MS side — UI hides the ✓ button (confirm should be done by the sender = parent server from its SyncScreen) and shows ↩ hint.
- `docs/known-issues/B-000017-flicker-multi-monitor.md` — detailed investigation of B-000017: repro, root cause (WebView2 mixed-DPI multi-monitor bug in Chromium's DPI pipeline), 3 attempted fixes with reasons they didn't work, applied side-fixes, workaround, re-evaluation triggers.

### Changed
- **B-000017 | SvelteKit preload-on-hover disabled** (T-000069 side-fix): `data-sveltekit-preload-data="off"` + `data-sveltekit-preload-code="off"` in `src/app.html`. A Tauri SPA with store-based screen switching doesn't use SvelteKit nav — handlers were pure dead overhead, generating noise in the Performance trace on every pointermove (20ms timer install/remove).
- `initUiScale` defensive cleanup: strips inline `style.zoom` on `documentElement` on init in case of a leftover from a dev experiment (CSS zoom stacks on top of WebView setZoom, breaking viewport math).

### Fixed
- **T-000072 | Settings PAT card "Delete token" overflow**: at zoom ≥125% the button overflowed the card's right edge. `flex-wrap: wrap` on `.pat-row-2` + `min-width: 0` on `.pat-row-2-left` — the button gently wraps to the next line when space is tight.

### Known limitations
- **B-000017 | Subpixel flicker on a secondary monitor at zoom ≥125%** (T-000069): Chromium/WebView2 mixed-DPI multi-monitor bug. Not solvable on our side (CSS layer promotion didn't help; CSS zoom instead of setZoom breaks viewport math). **Workaround:** on the affected monitor go to Settings → Appearance → Scale → manual <125% (100/110%) or ≥150%. Full breakdown and re-evaluation triggers in `docs/known-issues/B-000017-flicker-multi-monitor.md`.

## [0.24.1] — 2026-05-07

UX patch — i18n cleanup in Dashboard/Timeline and SyncScreen polish.

### Added
- 22 new i18n keys × ru/en for timeline kinds + Dashboard hardcoded strings: `timeline.kind.{bug_event,task_event,repo_rename,sync_event,deploy_event}`, `dashboard.{deltaToPrev,bugsAbbrev,attemptsAbbrev,outOfFmt,dow.0..6}`, `common.{selectAll,clearAll}`. Previously these were hardcoded in Russian.
- Locale param in `formatRelativeTime(iso, nowMs?, locale?)` — previously ru-only. The default reads the current `$locale` via `get(locale)`; explicit param is used in reactive context (Dashboard activity feed).
- +1 vitest case for en-locale `formatRelativeTime` (40 frontend tests).

### Changed
- **B-000015 | Dashboard + Timeline i18n cleanup** (T-000066): 7 hardcoded Russian sites moved to `$tStore`. Additionally (round 2 after dogfood): finalized KPI hints where English terms (`confirmed`, `fix_attempts`, `closed/created`, `critical`) remained inside Russian phrases — replaced with Russian terminology ("закрытые", "до закрытия", "критичных").
- **Timeline + Dashboard activity event semantics**: `bug.confirmed/rejected` switched from "подтверждён/отклонён" (about the bug) to "решение принято/отклонено" (about the fix). EN side: `'fix accepted/rejected'`. More accurately reflects the workflow.
- **B-000019 | SyncScreen api.md/handlers.md dedupe** (T-000068): direction `server_to_client` created a separate `RequirementInfo` per client for shared files (api.md, handlers.md). 5 clients → 5 "api.md" rows. Frontend now aggregates by `(filename, status)` within each source group: same-status clients collapse into one row with a counter `×N` and a list of targets joined by ", ". Mixed statuses (3 sent / 2 new) remain separate rows.
- **B-000020 | SyncScreen Microservice → Server merged** (T-000071): directions `microservice_to_server_api` and `microservice_to_server_handlers` merged into one "Microservice → Server" section (symmetric with "Server → Client" after B-000019). `aggregateServerToClient` renamed to `aggregateByFilename` — a generic helper reused for both shared-file directions. Removed old i18n keys `sync.microserviceToServer{Api,Handlers}`, added unified `sync.microserviceToServer`.
- `DashboardActivityFeed` migrated from inline-relative-time (which duplicated logic from `time-format.ts` plus `$locale` switches) to shared `formatRelativeTime` + `nowTick` + `$locale` param.

### Fixed
- **B-000016 | SyncScreen scroll-jump after confirm** (T-000067): `handleConfirm` called `loadRequirements()` which recreated the entire `requirements` array → keyed `{#each}` re-keyed the whole DOM → `scrollTop` reset to 0. Now after a successful `confirmRequirement` we locally filter the array (Svelte surgically removes only the confirmed row, surrounding nodes stay stable). Backend `confirm_requirement` physically deletes the file pair, so filtering is the correct reflection of the new state without a round-trip.

### Tests
- 40/40 vitest passing (39 → 40 for the en-locale case)
- 290/290 cargo passing (no new backend tests — fixes were frontend + i18n only)
- svelte-check 444 files, 0 errors / 0 warnings

## [0.24.0] — 2026-05-04

### Added
- **F-000036 | Templates UX rework** — Settings reorganized into a 3-bucket model:
  - Card "Repo templates" with inline buttons `📋 Starter files` (`AppDefaultsScreen` for `_global` files: `.gitignore`, project CLAUDE.md section, `docs/todo.md` / `bug-reports.md` skeletons) and `📤 Deploy templates` (`TemplatesScreen` per-language).
  - New card "AI global rules" with buttons `📝 Open template` (opens GlobalClaudeEditor directly) + `⟳ Sync` (Settings level — previously Sync was hidden inside the editor), plus inline-status `Last: <time>` via the relative-time formatter.
  - New component `GlobalClaudeEditor.svelte` — dedicated editor for `claude.md.global.tmpl` (single-file, no list view), with a Sync button in the header (disabled when the editor is dirty + tooltip "Save first") + last-sync timestamp.
  - Sync timestamp persisted in the settings table key `ai_rules_last_sync_at` (RFC3339), updated only on successful sync.
- `formatRelativeTime(iso, nowMs?)` helper in `src/lib/utils/time-format.ts` with thresholds `<1min` → "just now", `<60min` → "{N} min ago", `<24h` → "{N} h ago", `≥24h` → "{N} d ago". Plus `nowTick` readable store on a 60-second interval — auto-refreshes relative-time displays without user interaction. Russian-only formatting (i18n by locale — next iteration).
- 9 new i18n keys × ru/en for cards 4–5 + AI rules editor (`templatesRepoCard`, `aiRulesCard`, `bucketRepoInit`, `bucketDeploy`, `aiRulesOpenTemplate`, `aiRulesSync`, `aiRulesSyncTooltipDirty`, `aiRulesLastSync`, `aiRulesNeverSynced`).

### Changed
- **Routing refactor** (D12): `currentScreen` Svelte store migrated from `writable<Screen>` (string union) to `writable<ScreenState>` (`{ name: ScreenName; params?: Record<string, unknown> }`). All ~21 `.set('xxx')` callers updated to `.set({ name: 'xxx' })`; all ~18 reactive reads `$currentScreen === 'xxx'` updated to `$currentScreen.name === 'xxx'`. Atomic single-commit, `npm run check` clean. Future-proofs routing for routes with params; immediately unblocks the `'global_claude_editor'` route. Helper `navigateTo(screen)` accepts string-or-ScreenState (backward-compat).
- **AppDefaultsScreen** became bucket-B-only: always excludes `claude.md.global.tmpl` from the displayed `_global` list via the `excludeFiles` prop on `TemplateEditor`. Footer Sync button removed entirely (~38 lines): button + ConfirmDialog block + `handleSyncGlobal` handler + 3 imports + 3 CSS rules. Sync moved to the Settings card and into the editor header.
- `sync_global_claude_md` Tauri command: now returns `SyncGlobalClaudeResult { path, synced_at }` (previously a plain string), writes setting `ai_rules_last_sync_at = NOW()` after a successful `sync::update_claude_md_global`. snake_case at the Tauri boundary (project convention; in TS — `result.synced_at`).
- Settings card 4 renamed "Templates" → "Repo templates", layout changed from two row-label rows to a single row with two inline buttons.

### Removed
- **T-000058 | Migration v23** — `DROP VIEW IF EXISTS bug_stats`. The legacy VIEW had not been used since v0.22.0 (T-000054 stats redesign moved per-repo StatsTable to new queries `get_repo_stats_summary` / `get_project_stats_summary`; Dashboard moved to its own queries in v0.17.0). Two minor versions of dead schema → finally clean. +1 cargo test `test_db_migration_v23_drops_bug_stats_view`, 4 existing tests updated for v23, 1 obsolete `test_bug_stats_view_from_bugs` removed. Companion cleanup of stale references in `README.md`, `docs/flows/dashboard.md`, `docs/flows/bug-tracking.md`, `docs/flows/repository-deletion.md` (the last one also got an updated cascade-list — the doc was 9 cascades behind vs the 3 mentioned).
- Orphan i18n keys `settings.templatesCard` / `templatesRepoLabel` / `templatesGlobalLabel` / `templatesOpenEditor` (replaced by new card-specific keys in Task 4).
- Unused `previousScreen` import in `src/routes/+page.svelte`.

### Fixed
- TemplateEditor `excludeFiles` prop now reactive (`$effect` correctly tracks post-mount changes via an explicit `void excludeFiles` inside the body). Previously read-once-at-mount.
- GlobalClaudeEditor `handleSave` now calls `loadContent()` after a successful `saveTemplateFile` — authoritative refresh from DB instead of optimistic-only local update; mirrors the `TemplateEditor.handleSave` pattern and protects against latent staleness if the `is_custom` flag ever surfaces in this UI.
- Settings cards 4–5 grid layout: `.row-control` without a sibling `.row-label` previously landed in the 130px label column due to grid auto-placement, squeezing the buttons. Inline `grid-column: 1 / -1;` restores full width.

### Tests
- +1 vitest test file (5 cases) for `formatRelativeTime` thresholds.
- +3 cargo tests: `test_sync_global_claude_md_sets_last_sync_at`, `test_sync_global_claude_md_does_not_set_on_failure` (Task 5), `test_db_migration_v23_drops_bug_stats_view` (T-000058).
- Cargo suite: 290 tests passing (288 baseline + 3 new − 1 obsolete = 290).

## [0.23.0] — 2026-05-04

### Added
- **Global CLAUDE.md template** enriched with two new H1 sections: **"Phase work workflow"** (trivial vs non-trivial trigger on three axes: ≥2 non-obvious decisions / cross-boundary / ≥3 sub-tasks; mechanical mass-changes carve-out; user-override clause; 5 steps chat → spec → self-review → OK → impl; project-bindings placeholder) and **"Manual-smoke verification in every spec"** (required content for a `## Verification` section in any spec). Project addendum in our CLAUDE.md (`docs/superpowers/specs/<YYYY-MM-DD>-<phase-name>.md`, subagent-driven implementation).
- **B-000009 / B-000012** Pre-release dogfood patch (see Fixed below).
- **UI scale auto + manual** (B-000009) — Settings → Appearance → "Scale": Auto (default) picks the zoom by the effective logical width of the current monitor (`monitor.size.width / scaleFactor`), recomputes on `window.onMoved` with 300ms debounce when dragging the window between monitors; presets 80% / 90% / 100% / 110% / 125% / 150% for manual override. Heuristic: ≥3500px → 1.5×, ≥2500px → 1.25×, ≥1900px → 1.1×, otherwise 1.0×. Applied via the native `getCurrentWebview().setZoom(scale)` (Tauri v2 webview API), requires permission `core:webview:allow-set-webview-zoom`. Persisted in the `settings` table under keys `ui_scale_mode` (`auto` / `manual`) and `ui_scale_manual` (number). New module `src/lib/ui-scale.ts` encapsulates stores, heuristic, init with `onMoved` listener; settings in `src/lib/stores/settings.ts` via `saveUiScaleMode` / `saveUiScaleManual`. +2 i18n keys (`uiScaleLabel`, `uiScaleAuto`) × ru/en. Round 2: split `uiScaleApplied` (what's applied) and `uiScaleAutoComputed` (what auto would compute for the current monitor regardless of mode) — the dropdown label "Auto (NN%)" now reads the second, so in Manual mode it shows the true auto value rather than the chosen manual. `onMoved` recomputes both; `applyZoom` in manual is a no-op (same manual), `autoComputed` updates for UI consistency when the window moves between monitors.
- **T-000057** About window redesign: hero becomes 2-column (logo + tagline + GitHub link), donate is prominent right after the hero (featured pink-gradient styling), new "What it does" section with 6 features in a 2-col grid (fully localized), update moves down as a minor utility, devs-row becomes a compact one-liner ("Author: Sgonnov D.A. · AI assistant: Claude (Anthropic) · License: MIT").
- **Adaptive About layout** — content stretches to the full window width with adaptive padding `clamp(32px, 4%, 80px)`; hero (logo + title) and features-grid scale via `clamp(180px, 12vw, 280px)` logo, `clamp(26px, 2vw, 36px)` title; features-grid 2-col (≤1100px) → 3-col (≥1100px) → 1-col (≤720px); donate rows aligned via CSS grid + pixel-precise text alignment between the Boosty link and the TON wallet address.
- **Vertical centering** in About via auto-margin trick on `:first-child` / `:last-child` (centers when content fits; scrolls normally without clipping when it doesn't).

### Changed
- About window: GitHub from button to text link; logo 256px → responsive `clamp(180px, 12vw, 280px)`; devs-card vertical → one-liner.
- Update error state in the About card: removed the duplicating "Try again" and "Hide" buttons under the error text — the `↻ Check` button in the card header already performs the same function.

### Removed
- i18n keys `about.developers`, `about.developersValue`, `about.githubRepo` — replaced by the new `about.devs.*` and `about.tagline` structure.
- Unused `dismissUpdateStatus` import from About.svelte (after simplifying the error state).

### Fixed
- **B-000012** Global CLAUDE.md template (`src-tauri/templates/_global/claude.md.global.tmpl`) gained an H1 section **"Feature flow docs (`docs/flows/`)"** with the key disambiguation rule current-vs-planned: present tense describes the current behavior in HEAD; planned is marked explicitly (inline `(planned)` tag, `> 🚧 Not implemented yet` block, or a separate `## Planned changes` section); past tense is forbidden in flow docs (that's changelog material). Also update-policy (the flow is updated in the same commit as the code, not in a follow-up; the `(planned)` marker is removed on implementation; file path references must point to live code), boundaries vs Changelog.md / docs/todo.md / REQ pairs / design-memo folders. As a bonus (separate from B-000012), the H1 **"Release closure checklist"** was added (9-step checklist with conditional steps: REQ receipts only if applicable, schema regen only for server projects with a DB) and the H1 **"Commit messages"** (Conventional Commits format with trailers `Refs T-NNNNNN` / `REF: REQ-NNN` / `B-NNNNNN`). The "Release workflow:" paragraph in the Versioning section is replaced by a forward link to the new checklist.
- **B-000014** When maximizing a window with a custom titlebar (`decorations: false`) on Win11, Windows extends the window ~8px past each screen edge (for the invisible resize border) → content with `height: 100vh` ran 8px below the visible area, the scrollbar and bottom border "went off screen". In `+page.svelte` we added `class:maximized={isMaximized}` to the `.app` div (the state already existed for the maximize/restore icon swap). The CSS rule `.app.maximized { box-sizing: border-box; padding: 0 8px 8px 8px }` compensates for the overhang only in maximize state. Round 2: an additional fix for horizontal scroll — `.comment-btn` in `BugItem.svelte` did not have `white-space: pre-wrap; word-break: break-word` (only `.text-btn` for description did). Long comments overflowed the content area, forcing `<main>` to show a horizontal scrollbar. Wrapping CSS is now uniform across description and comment.
- **B-000013** Stats tabs (RepoDetail / ProjectDetail) did not count `rejected` bugs as active in the "Active" / "Critical active" KPIs. In `stats_summary_for_repo` and `stats_summary_for_project` the whitelist `status IN ('created','in-progress','testing')` was replaced with `status != 'confirmed'` (as in `count_active_bugs`, which Dashboard uses — and which was correct from the start). Logic: rejected is NOT a closed state — the user didn't accept the fix and the bug went back into work. 4 queries changed in `db.rs`. +1 unit test (`test_stats_summary_includes_rejected_in_active`, 288 total). Round 2: the hint `stats.summary.kpiActiveHint` was updated from the stale "open + in-progress + testing" to the localized "all except closed" / "все кроме закрытых" — doesn't enumerate statuses, more flexible, and won't break when new workflow states are added.
- **B-000004** Tasks tab duplicated rows during ID rewrite in todo.md (T-034 and T-000034 simultaneously, or a placeholder F-NNN next to a real F-000035). `sync_tasks_for_repo` now cleans up orphan todo rows: any DB row with `source='todo'` whose task_id is missing from the current todo.md is deleted (task_events cascade via FK). After todo.md normalization and Refresh, the duplicate disappears automatically. Done-rows are append-only and untouched. +1 unit test (`test_sync_tasks_cleans_up_orphan_todo_rows`).
- **B-000011** Tasks/Done tabs stuck with previous-repo data when switching (RepoDetail does not re-mount the tab, only updates the prop — `onMount` fired once). `TasksTab` and `DoneTab` now re-read data via `$effect(() => { void repoId; load(); })` — pattern already used by `RepoChangelogTab`. Also `<DataGrid>` inside both is wrapped in `{#key repoId}` so persisted sort/filters don't leak across repos when `persistKey` changes. Other tabs were checked — all reactive correctly.
- **B-000010** The app icon in the taskbar is no longer blurry and shows the SDH crop. Root cause: Tauri/tao loads ONE icon frame for the running-window (default 256×256 = full logo), and at 200% DPI Windows downscaled 256→64 → blur + not the SDH design. Fix in `lib.rs` — `tauri::Builder::setup` callback explicitly sets the window icon from `64x64.png` (SDH crop, exact 1:1 at 200% DPI taskbar) via `Image::from_bytes(include_bytes!(...))`. Enabled the Tauri Cargo feature `image-png` for PNG decoding. The .exe file icon (RT_GROUP_ICON for Explorer) is not affected — it still has all 10 sharp frames via `embed_resource`. `icon.ico` was rebuilt from the right per-size sources: 16/20/24 — Lanczos from `32x32.png` (previously over-downsampled 4× from 64), 32/64 — exact, 40/48 — Lanczos from `64x64.png`, 96/128/256 — Lanczos from `icon.png` (512×512 full logo). The 64→96 boundary matches the Windows transition to full-size rendering at ≥175% DPI.
- **B-000007** The default WebView2 menu (Inspect / Reload / "Other tools" / "Text direction") no longer appears on right-click in release builds — neither in the main UI nor in input fields. In `+page.svelte` a global contextmenu handler guarded by `import.meta.env.PROD` suppresses the native menu everywhere; for `<input>` / `<textarea>` a new custom `InputContextMenu.svelte` is rendered — a fixed-position 4-item menu (Cut / Copy / Paste / Select All) with position-clamp in the viewport, closing on outside-click / Esc. Cut/Copy disabled when there's no selection; Cut/Paste disabled on readOnly/disabled fields. Clipboard via `navigator.clipboard` (works in WebView2 privileged context). `ctxMenu` is stored via `$state.raw` (Svelte 5's deep-proxy doesn't play well with a DOM element inside — assignment silently failed in builds). In dev the menu stays available for debugging. The Ctrl+C/V/X/A shortcuts are unaffected. New i18n keys `ctx.cut/copy/paste/selectAll`.
- **B-000008** In About, the standalone "AI assistant: Claude (Anthropic)" item was removed from the devs one-liner — it sounded like product placement. AI tooling is now mentioned inline after the author: "Author: Sgonnov D.A., with AI assistants · License: MIT". i18n: removed `about.devs.aiAssistant` + `about.devs.aiValue`, added `about.devs.aiHint`.
- **B-000006** Custom titlebar icons (minimize / maximize / close) replaced from Unicode glyphs (─ □ ✕) to clean 12×12 SVG-stroke icons. The maximize button now swaps to the restore-down icon (two overlapping frames, like the native Windows one) when the window is maximized, with the tooltip toggling between "Maximize" / "Restore". State syncs via `appWindow.onResized()` + `isMaximized()` after toggle — correctly reflects snap-resize, double-click on titlebar, and OS shortcuts. New i18n key `app.restore`.
- **B-000005** Sorting by priority and status in the Tasks tab is now by workflow weight, not alphabetical: priority `critical → high → medium → low`, status `open → in-progress → review`. DataGrid `ColumnDef` got optional `sortWeight: Record<string,number>` (workflow-order weight) and `labelMap: Record<string,string>` (localized cell label + filter dropdown + chips, raw value for match logic unchanged — values outside the format are passed through unchanged and grouped at the end of the sort). Labels translated: critical/high/medium/low, open/in-progress/in-review. `TasksTab.columns` rewritten from `const` to `$derived` — labels rebuild on locale change (previously captured once at mount).

## [0.22.0] — 2026-04-28

### Added
- **T-000054** Stats tab redesign: new `StatsSummary.svelte` with lifetime-only KPI(4: Active / Closed total / Avg attempts / Fix rate) + (project-only) 🔥 Top-3 hot repos within project + Category efficiency bars (sort by % closed DESC). Lifetime banner shows the scope creation date and days_history.
- 2 new Tauri commands: `get_repo_stats_summary`, `get_project_stats_summary`.
- 3 new DB queries: `top_hot_repos_in_project`, `stats_summary_for_repo`, `stats_summary_for_project`.
- 4 new DTOs: `StatsSummary`, `StatsKpi`, `CategoryBar`, `HotRepo`.
- 10 new unit tests (top hot ordering / confirmed excluded / zero-active filter, basic stats / empty / categories sorted / avg+median, project aggregate + top hot / empty / repos no bugs).
- 30 new i18n keys `stats.summary.*` × ru + en.
- **T-000056** Recent Activity Feed: compact 10-event timeline embedded in Stats tabs of both RepoDetail and ProjectDetail. Per-day grouping, deep-link "All events →" navigates to the top-level Timeline screen with pre-filled scope filter. Backend reuses existing `read_timeline` (no new queries / DTOs / migrations).

### Changed
- Stats tab in `RepoDetail` and `ProjectDetail` renders the new `<StatsSummary>` instead of the old `<StatsTable>` pivot (severity × category × date).

### Removed
- `StatsTable.svelte` component.
- Tauri commands: `get_repo_stats`, `get_project_stats`, `get_global_stats`, `get_all_stats`. DB methods and `BugStatRow` DTO/interface — removed alongside.
- 3 legacy db.rs tests, replaced by the new `stats_summary_*` tests.
- VIEW `bug_stats` stays in the schema as dead code (no migration). Cleanup deferred to v0.23.0 if needed.

## [0.21.1] — 2026-04-27

### Fixed
- **B-000002** Timeline filter by repo showed `owner/repo` instead of the short name; now `getDisplayName(r)` (last segment github_name or description), matching Sidebar and the graph.
- **B-000003** Double arrow `← ←` on the "Back" button in AppDefaultsScreen — the template had a hardcoded `← {settings.back}`, while the i18n value `'settings.back'` already contained `← Back`. Removed the hardcoded prefix; the arrow comes from i18n only.
- **BugNotes UX:** after a ✓ click, a confirmed bug disappeared from the list immediately (re-fetch with a non-confirmed filter). Now optimistic local mutation — the row stays visible with confirmed styling (gray background, ✓ marker, disabled controls) until manual Refresh. The user sees "click registered" feedback instead of an instant disappearance.
- **Bug LLM-acknowledgement workflow restored** — confirmed bugs remain in `docs/bug-reports.md` after the ✓ click in the app, so the LLM in the next session sees the confirmation and removes the row as cleanup. Previously (v0.16.0..v0.21.0) `regenerate_bugs_md` filtered confirmed on the write side, and the LLM never saw the confirmation. Now:
  - App sets `status='confirmed'` + `confirmed_at`, MD is regenerated with the row visible
  - LLM on the next session edit removes the confirmed row (per global spec)
  - `reconcile_bugs_for_repo` detects the removal and sets `archived_from_md_at = NOW`
  - Subsequent regens permanently exclude the row (DB row stays for history)

### Added
- **DB schema migration v22** — new column `bugs.archived_from_md_at TEXT` (NULL by default). LLM-acknowledgement marker.
- **`db.list_bugs_for_md(repo_id)`** — returns active rows + non-archived confirmed rows for MD regeneration.
- **`db.mark_bug_archived_from_md(bug_id)`** — idempotent helper (does not overwrite an existing timestamp).
- **2 new Rust tests** (277 → 279):
  - `test_regenerate_bugs_md_excludes_archived_confirmed`
  - `test_reconcile_marks_confirmed_archived_when_llm_removes_from_md`
- Test `test_regenerate_bugs_md_includes_only_non_confirmed` renamed → `_includes_unacknowledged_confirmed` with updated assertions.

### Notes
- Existing confirmed bugs in legacy DBs are treated as `archived_from_md_at = NOW` on import via `migrate_bugs_for_repo` — preserves the UX expectation "confirmed-from-MD-import → drops from MD". Only fresh confirmations via v0.21.1+ go through the new workflow.
- DB-side bug history (the "Show closed" toggle in BugNotes) is unchanged — reads from DB directly via `count_confirmed_bugs` / `read_bugs_from_db`, sees ALL confirmed independently of MD state.

## [0.21.0] — 2026-04-27

### Added
- **F-000013 Project graph** — new "Graph" tab in ProjectDetail with an interactive project map (cytoscape.js): server in the center, clients + microservices around. Pan/zoom (Ctrl+scroll) + click → navigate to RepoDetail / another ProjectDetail. Theme switching via CSS vars + `cy.style().update()`. Concentric layout, role coloring (server=blue, client/landing=green, ms=purple, tool=gray), dashed edges for cross-project ms.
- **T-000055 Settings UX redesign** — Settings reorganized into 4 thematic cards (GitHub PAT / Appearance / Workspace / Templates), compact rows instead of one card per setting. ~50% vertical savings. PAT tooltip "Token needed to sync repositories".
- **T-000050 Local-only repo rename detection** — new function `update_repo_description` + Tauri command, hook on description change logs the event into `repo_renames` (only for local-only repos where canonical = description). UI: click-to-edit name in RepoDetail + inline list "↳ previously: <old> (date)" under the title.
- **ProjectDetail tabs** — reorganized into 4 tabs (Repositories / Microservices / Graph / Stats) following the RepoDetail pattern; the header gained [✏ edit] + [⌫ delete] action buttons in the top-right.
- Tauri command `list_renames_for_repo` (per-repo rename history fetch).

### Changed
- ProjectDetail header: the delete button moved from the bottom of the page to the top-right corner (pattern from RepoDetail).
- StatsTable in the ProjectDetail tab is no longer collapsible — once it's in a tab, it's always expanded.
- In the tab header the textual section label was removed, leaving only the counter badge `(N)` — the title is already reflected in the active tab button.

### Removed
- `SettingsRenameLog.svelte` component — moved to RepoDetail header as an inline list (per-repo).
- Settings "History" card — nothing to configure; history is visible per-repo.
- **Project-level Secrets tab** — secrets are set per-repo in RepoDetail; duplicating at the project level is redundant. The SecretsPanel mode="project" path is no longer used in ProjectDetail.

### Fixed
- ProjectGraph rendered into a 0×0 container (the parent `.project-detail` uses block+overflow-y, not flex). Added explicit `min-height: 600px` + `height: calc(100vh - 280px)` to `.graph-wrapper`.
- Node labels in the graph showed the full github_name (`owner/repo`) instead of the short name. Backend now uses `canonical_folder_name()` (last segment github_name or description) — matches the frontend `getDisplayName`.
- Columns in the repositories table inside ProjectDetail were hardcoded English (`Repo` / `Lang`); now localized via `project.colRepo` / `project.colLang`.

### Notes
- Bundle size impact: cytoscape.js adds ~200KB to the app bundle. Acceptable for a desktop app.
- Test count: 270 → 277 (+3 for T-050 + 4 for F-013).
- No migration required — all changes are SoT/schema-compatible with existing DBs.

## [0.20.2] — 2026-04-26

### Fixed
- DataGrid: long task/done descriptions no longer stretch into one super-wide row — wrapped to 3 lines with ellipsis, variable row height (`white-space: normal` + `-webkit-line-clamp: 3`).
- Grid search now covers not only description but also the task ID (any monospace column). Previously a search for `T-000042` returned nothing.

### Changed
- The filter button in grid column headers is more visible: `▾` instead of `⚙`, a border on hover, accent border + a counter badge when the filter is active. Discoverability improved — previously the 10px icon blended into the text.

## [0.20.1] — 2026-04-26

### Changed
- Task ID format unified: `T-NNN` / `F-NNN` / `D-NNN` → `T-NNNNNN` / `F-NNNNNN` / `D-NNNNNN` (6-digit zero-padded, matching bugs since v0.16.0). The LLM writes new tasks in 6-digit form; the parser reads both (legacy 3-digit + new 6-digit) — backwards-compatible.
- `parse_done_tasks` synthetic counter `D-{:03}` → `D-{:06}` (e.g., for rows with an empty id slot).
- Global CLAUDE.md template (`claude.md.global.tmpl`) updated: the format spec for todo.md / done.md / bug-reports.md now explicitly states the 6-digit format + parser leniency. Users need to click "Sync global CLAUDE.md" in Settings — the updated spec is pushed into `~/.claude/CLAUDE.md`.

### Notes
- Existing legacy IDs in todo.md / done.md of existing repos are NOT rewritten — the parser keeps reading them. On write (a new task via the LLM) the 6-digit form is used. A gradual transition without forced file migration.

## [0.20.0] — 2026-04-26

### Added
- Universal `<DataGrid />` Svelte component for filter/sort/search/persist (text + select filter types).
- Separate **Tasks** and **Done** tabs in RepoDetail (replacing the single Tasks tab) with the new DataGrid.
- New top-level **Timeline** screen (📅 in the titlebar): multi-source timeline with date-range / event-kinds / repos / search filters, per-day grouping, pagination.
- todo.md format: 6th field `created_at` (`YYYY-MM-DD`), legacy 5-field is parsed, mtime-backfill on first sync.
- DB mirror of tasks via migration v21 (4 new tables: `tasks`, `task_events`, `sync_events`, `deploy_events`; mirrors the v0.16.0 bugs SoT pattern).
- Event recording hooks: sync_project, write_deploy_files, secret push/delete (via TS-side `record_*_event` thin commands).
- 14 new Rust tests (251 → 264), new i18n keys.

### Changed
- DashboardActivityFeed picked up sync/deploy/task event types via the extended recent_activity (now delegates to `read_timeline_filtered`).
- `ActivityEvent.repo_id` is now Optional (portfolio-wide `sync_events` don't have a specific repo).
- `write_deploy_files` command accepts `deploy_env_id` + `repo_id` for event recording.
- `delete_repository` now cleans up `tasks_grid_state_<id>` and `done_grid_state_<id>` settings keys.

### Removed
- Component `RepoDocsTab.svelte` — replaced by TasksTab + DoneTab (-306 lines).

### Notes
- After installing v0.20.0 it's recommended to click "Sync global CLAUDE.md" in Settings — it pushes the updated todo.md format spec (6th field) into `~/.claude/CLAUDE.md`. The LLM will read the update on the next session.
- Timeline starts filling with events as work happens; a full historical backfill for the pre-v0.20.0 period is not performed (only rename log + bug events since v0.17.0).

## [0.19.0] — 2026-04-26

### Added
- Mini activity feed in Dashboard: last 10 portfolio events (`bug_events` + `repo_renames` via UNION ALL), click → repo-detail.
- Sidebar collapsible (VS Code-style): 52px initials strip colored by project type (standard gray, microservice blue), click on the icon → expand + select project + scroll.
- Sidebar drag-resize: handle on the right border, width 200..500px, snap to collapsed when dragged past 160px threshold, rAF-throttled live preview.
- Persist sidebar layout (`sidebar_width`, `sidebar_collapsed` in settings, 300ms debounced).
- 5 new Rust tests for `recent_activity` (235 → 240).

### Changed
- App default screen at startup: Dashboard (instead of RepoList with unassigned repos).
- RepoDetail back-button text: "Back to Dashboard" (was "Back to repositories").

### Removed
- Component `RepoList.svelte` (-263 lines) and route `'repo-list'` (duplicated Sidebar drag-drop).
- i18n block `repoList.*` (46 keys in ru+en).

## [0.18.0] — 2026-04-25

### Added
- **Multi-environment deploy (T-044):** a single repo can have multiple parallel deploys (prod/test/staging/any name). New table `deploy_environments`, DeployScreen reworked into master-detail (deploys table + drill-down).
- **Clone deployment:** when creating a new deploy you can pick "Copy from: ..." — placeholders + `deploy_secrets` flags are copied (env-scoped secret values are not copied — the GitHub API doesn't expose values).
- **meta.json v4 (T-046):** `role: build/deploy/runtime` + `scope: repo/environment` per required_secret. The generator routes secrets by role: build → `docker build --build-arg`, runtime → `docker run --env`, deploy → workflow context.
- **GitHub Environments integration:** env-scoped secrets are written into GitHub Environments natively. The workflow uses `environment: @@ENV_NAME@@` on jobs — GitHub resolves `${{ secrets.NAME }}` with env-scoped override if present, otherwise inherits from repo level.
- Placeholders `NETWORK_NAME`, `COMPOSE_PROJECT` in the go + flutter_web templates — remove hardcoded `goapp01_prod_proxy-network` / `goapp01_prod`.
- Sync trigger in SecretsPanel: after a successful PUT of a new repo secret the app registers it in `deploy_secrets` for all of the repo's deploys.
- Cascade cleanup when removing a repo secret: its `deploy_secrets` rows in all deploys are removed too.

### Changed
- `deploy_manifests` table renamed to `deploy_environments` (migration v20). Existing manifests migrate as `name='prod'`.
- `CONTAINER_NAME_PROD` → `CONTAINER_NAME` in templates (container name is now a per-env secret).
- The flutter_web Dockerfile uses `@@DOCKERFILE_ARGS@@` + `@@DART_DEFINES@@` instead of hardcoded `ARG API_BASE_URL`/`ARG APP_API_KEY`. Build-args = UNION of all `role=build` secrets across the repo's deploys.
- Go deploy.yml emits `--env KEY=...` for each runtime secret; `ENV_FILE_PATH` remains as an escape hatch for bulk variables.
- flutter_web meta.json target `dockerfile.tmpl` → `Dockerfile` (was lowercase `dockerfile`, broken on Linux CI).
- Bundled meta.json recommends `role` + `scope` as hints — the user is free to override in the UI.

### Removed
- `DeployManifest` struct + `get_deploy_manifest` / `save_deploy_manifest` / `render_deploy_files` Tauri commands. Replaced by `list_deploy_environments` / `get_deploy_environment` / `create_deploy_environment` / `clone_deploy_environment` / `update_deploy_environment` / `delete_deploy_environment` / `render_deploy_files_for_env`.
- The rename-deployment flow — `name` becomes read-only after creation. To rename: clone with a new name + delete the old one.
- Hardcoded `build-args: API_BASE_URL=...` + pre-build ".env from secrets" step from flutter_web deploy.yml.
- Add/remove secret from the deploy itself: adding new secrets and physically removing them from `deploy_secrets` happens via the **repo Secrets tab** (sync trigger propagates to all deploys). The deploy only toggles Include/Override flags.

### Fixed (post-dogfood polish)
- DeploySecretsTable race condition: the child component owns the entire pipeline (list repo secrets → ensure_populated → list deploy_secrets → list env-scoped). Previously the parent seeded in parallel with the child list → the table was empty on first open.
- Toggling `Include` / `Override` no longer resets scroll — optimistic local update in `dbSecrets` without `await load()`.
- `common.cancel` / `common.loading` i18n keys added — the UI previously showed literal `common.cancel` on the cancel button.

### UI polish (post-dogfood)
- DeployScreen master: ⎘ clone icon in the **first** column (always visible, not on hover). Clicking ⎘ goes straight to the clone flow without a dropdown — source from the selected row.
- New-deployment form simplified: only the name field (branch is chosen on the detail screen via the GitHub branches dropdown).
- DeploySecretsTable single-line layout: name → role-chip → Override → input (flex) → Include. The input field is always visible (disabled until override is enabled).
- Role represented as a clickable colored chip: `BUILD` (indigo) → `DEPLOY` (teal) → `RUNTIME` (amber). Tooltip with explanation. Click cycles.
- Inline label/input layout with tooltip description for placeholders (instead of 3-row label/input/desc).
- GitHub branches dropdown for DEPLOY_BRANCH via `<datalist>` — autocomplete + free-text fallback.
- "Generate workflow files" pinned to the right for visual hierarchy.

## [0.17.0] — 2026-04-24

### Added
- Dashboard redesign: period filter (Week/Month/Quarter/Custom), multi-select projects filter, 5 KPI tiles with partial-same-length period comparison, Top-3 hot projects, per-day charts (bugs opened/closed + tasks done), category efficiency bars with 9 correct categories from DB.
- Migration v19: `bug_events` log table with 3 indexes + `idx_bugs_confirmed_at`. Back-fills synthetic `entered_testing` events for pre-v19 bugs, preserving `COUNT(entered_testing) == fix_attempts` invariant.
- `bug_events` recorded on every status transition (in lib.rs commands + sync.rs reconcile).
- `BugCategory` enum as single source of truth in Rust; TS mirror in `types.ts`.
- Dashboard date math helpers (`resolvePeriod` / `resolveComparePeriod`) with 12 unit tests covering Mon-start week, Q1→Q4-prev-year rollover, end-of-month clamp, d<1 edge.

### Changed
- Dashboard.svelte split into 5 sub-components (DashboardFilters, DashboardKpi, DashboardDailyChart, DashboardCategoryBars, DashboardTopHot).
- `BugCategory` TS type cleaned up — removed stale `backend`/`network`/`unknown`, aligned with 9 DB-valid categories.
- `bug_stats` VIEW stays but is used only by per-repo StatsTable. Dashboard uses its own DB queries (no incremental drift possible).

### Removed
- Three legacy dashboard tables (By Category / By Severity / By Status) with raw `bugs/attempts` cells.

## [0.16.0] — 2026-04-24

### Added
- **Bug architecture rework (T-025 / T-026 / T-027)** — SQLite became the source-of-truth for bugs; the MD file `docs/bug-reports.md` remains an LLM-facing view with 2-way sync. New `bugs` table (12 fields: `id`, `repository_id`, `numeric_id`, `display_id`, `created_at`, `description`, `severity`, `category`, `status`, `fix_attempts`, `comment`, `confirmed_at`) + 3 indexes (`idx_bugs_repo`, `idx_bugs_status`, `idx_bugs_repo_date`). DB migration v18.
- **History of closed bugs** — confirmed rows physically remain in DB, only drop out of the MD view. Available via the "Show closed (N)" toggle in BugNotes (gray background + ✓ prefix + closure date). Previously the LLM swept confirmed rows out of MD on the next edit — history was lost.
- **6-digit ID format `B-NNNNNN`** — switched from 3-digit (`B-001`, cap 999) to 6-digit (`B-000001`, cap 999999). The parser stays lenient to any length (`\d+`) — existing MD with `B-042` migrates seamlessly, numeric-id preserved (42 → display `B-000042`).
- **Lazy MD→DB migration** — on first open of the bug tab of a repo in v0.16.0, the contents of `docs/bug-reports.md` are automatically imported into DB (idempotent, subsequent opens — no-op). Pre-check for duplicate ID, transactional INSERT, marker `repositories.bugs_migrated_at`. Toast "Imported N bugs, M into archive".
- **MD ↔ DB reconciliation** — on bug tab open / Refresh / global Sync `reconcile_bugs_for_repo` is called: LLM edits of `status`/`comment` in MD are ingested into DB; protected fields (description/severity/category/fix_attempts/date) are silently restored via regen; orphan rows and illegally deleted rows are silent-remove/silent-restore.
- **New Tauri commands** — `ensure_bugs_migrated`, `reconcile_bugs_for_repo`, `read_bugs_from_db`, `count_confirmed_bugs`, `create_bug`, `update_bug_fields`, `delete_bug`, `resolve_bug`, `reject_bug`. DTO `BugView` (9 fields with `confirmed_at`) separate from the MD format `FileBugNote` (8 fields).
- **33 new Rust tests** (+18 in `sync::tests`, +15 in `db::tests`): migration idempotency, preserve numeric_id, duplicate-id abort, status transitions increment attempts, protected-field restore, orphan removal, deleted-row restore, invalid transition ignored, VIEW correctness on CRUD, per-repo counter independence. Total 183 cargo tests.

### Changed
- **`bug_stats` table → VIEW** — the incremental table with drift-prone write handlers (~150 lines in `db.rs` + `lib.rs`) is removed. Stats are now live-computed from the `bugs` table (`CREATE VIEW bug_stats AS SELECT ... GROUP BY repo, severity, category, date`). Dashboard/StatsTable SQL queries work unchanged — SQLite treats `SELECT FROM bug_stats` transparently. Drift by construction is impossible.
- **Stats recalculate button removed** from Dashboard — the VIEW is always live, manual recompute lost meaning. The same button removed from RepoDetail stats tab.
- **bug_notes table removed** from SQLite (legacy since v1, unused since bugs moved to MD in v4).
- **Delete bug UI** — now only available for `status='created'` (accidental-creation escape hatch). For actually worked bugs the path is via ✓ confirm in testing state (soft archive preserving history).
- **BugItem confirmed styling** — rows with `status='confirmed'` are visually distinct: semi-transparent background, ✓ marker instead of ✓ button, selects/edit disabled, `confirmed_at` date shown in green on the right.
- **Manual fix_attempts -/+ buttons removed** from BugItem — the counter is now fully app-managed, incremented only on a valid transition to `testing`. Manual edit no longer makes sense (will be overwritten by regen).
- **Status badge in BugItem** — a colored pill (created=gray / in-progress=blue / testing=orange / rejected=red / confirmed=green) after the date. Previously status was visible only indirectly via the presence of ✓/✗ buttons; now it reads at a glance. i18n via the `status.*` keys (already existed).
- **onMount reconcile in BugNotes** — on every remount of the component (opening bug-tab after switching from Tasks/Changelog/Stats) `refreshBugs` is called. Previously reconcile triggered only on selectedRepoId change — LLM edits in MD during work on another tab stayed invisible until an explicit Refresh.
- **LLM shortcut transitions allowed** in `valid_transition`: `created → testing` (quick fix without an in-progress marker) and `rejected → testing` (retry after rejection). Both go to `testing` → `fix_attempts +1`. Makes the natural LLM-session flow (created → taken → straight to testing) work without a mandatory intermediate refresh. Invalid transitions (e.g. `created → confirmed`, `confirmed → *`) remain forbidden.
- **i18n +13 keys** in `bugs.*` and `bugItem.*`: showConfirmed, showConfirmedHint, confirmedAt, migrationToast, migrationError, duplicateIdError, confirmTooltip, rejectTooltip, confirmedBadge, attemptsLabel, attemptsTooltip, rejectConfirmTitle, rejectConfirmMessage, addComment, commentPlaceholder (all ru + en).

### Removed
- **8 incremental bug_stats functions** from `db.rs`: increment_bug_stat, decrement_bug_stat, add_attempts_stat, subtract_attempts_stat, transfer_bug_stat, increment_resolved_stat, reset_repo_stats, reset_all_stats. Their write commands in `lib.rs` left as Ok-stubs for backward-compat (frontend will clean up in subsequent patches).
- **Old MD-centric store functions** from `src/lib/stores/bugs.ts`: `loadBugsFromFile`, `flushBugs`, `reloadBugs`, `setStatus`, `incrementAttempts`, `decrementAttempts`. New API: `loadBugsForRepo`, `refreshBugs`, `toggleShowConfirmed`, `rejectBugWithComment`.

### Fixed
- **Stats drift** — `attempts_count` in Dashboard could be off due to incremental UPDATEs which didn't survive manual MD edits outside the app, LLM edits, migrations, and handler bugs. Now the VIEW is recomputed live from the `bugs` table — the truth, the whole truth, and nothing but the truth.

---

## Pre-v0.16.0 — historical

Compact one-liners. For detailed entries see [Changelog.ru.md](Changelog.ru.md).

## [0.15.4] — 2026-04-23
- Added Donate section in About — Boosty (RUB / Russian cards / SBP) + TON wallet with copy-to-clipboard.
- Removed "Technical details" block from the About error state — cleaner UI; raw plugin err goes to `console.warn`.

## [0.15.3] — 2026-04-23
- Test release to verify the new autoupdate UX from an installed 0.15.2: green CTA button in the titlebar, install button promoted above release notes in About, silent-check without 24h cache.

## [0.15.2] — 2026-04-23
- Update CTA button in the titlebar (green `⬇ Update X.Y.Z`) when an update is available — replaces the inconspicuous red dot.
- About update card: install button right after the heading, release notes below.
- Silent-check on every cold start (no 24h cache).

## [0.15.1] — 2026-04-23
- Updater error UX — raw plugin messages replaced with friendly texts (notFound / network / signature / unknown classifications), technical detail in a collapsible `<details>` block.
- Public-launch (T-037 / T-045) returned to v1.0.0 (creating a new public repo from scratch, not renaming the private one). T-051 Windows code signing stays in v2.0.0 as post-launch polish.

## [0.15.0] — 2026-04-23
- **T-038 / F-018 Autoupdate** — `tauri-plugin-updater` + GitHub Actions release pipeline. App silently checks `latest.json` daily; About section "Updates" with Check / Progress / Install-and-relaunch in one click. Red dot badge on the "About" button in the titlebar when an update is available.
- Ed25519 signing via Tauri updater (private key in GitHub Actions secret, public in `tauri.conf.json`). Windows Authenticode intentionally out of scope — **T-051** in v2.0.0.
- Release workflow (`.github/workflows/release.yml`) — triggered by `v*` tag push → `tauri-apps/tauri-action@v0` builds on `windows-latest`, signs, generates `latest.json`, publishes GitHub Release. Release notes auto-extracted from `## [X.Y.Z]` via `scripts/extract-changelog.mjs`.
- Tags like `v*-rc*` / `v*-beta*` / `v*-alpha*` auto-marked as prerelease.
- Dependencies: +`tauri-plugin-updater 2`, +`tauri-plugin-process 2`, +`@tauri-apps/plugin-updater`, +`@tauri-apps/plugin-process`.
- 17 new i18n keys × ru/en (`about.update.*`).
- Release process — local `npm run tauri build` with manual `.exe` distribution replaced by `git tag vX.Y.Z && git push origin vX.Y.Z` → CI build + publication. Runbook in `docs/RELEASING.md`.
- Migration notes: 0.14.0 → 0.15.0 is a one-time manual install (no updater plugin in 0.14.0). Autoupdate endpoint returns 404 on a private repo until v1.0.0 public flip.

## [0.14.0] — 2026-04-23
- **F-033 Cross-repo sync folder naming + rename-log** — sync directories now named by canonical repo name (last segment of `github_name`), unified for client/microservice. `server-requirements/` on the microservice side now **nested per parent-server-repo** — removes collisions for multi-parent microservices.
- Rename log in DB (table `repo_renames`, migration v16): rename detection in `upsert_repository_with_outcome` via github_id match + different github_name. On the next sync the app renames counterparty-side folders on the filesystem. Idempotent — no "applied" state field, filesystem is state.
- Sync-preamble replay across 3 directions (client→server, server→ms on both sides).
- One-time migration for existing installations (Case A/B/C inside sync, idempotent): A — no-op for already-correct client folders; B — rename `microservice-requirements/<project-name>/` → `<ms-canonical>/` on server side; C — flat `server-requirements/*.md` on MS side → nested `<parent-canonical>/*.md` with content-based attribution.
- UI rename-log viewer — `SettingsRenameLog.svelte`, expandable `<details>` in Settings.
- Tauri command `list_rename_history` + frontend wrapper `listRepoRenames`.
- 14 new tests in sync.rs + db.rs (159/159).
- **T-049 RepoDocsTab refresh + reverse done** — 🔄 button in section header, ontoggle re-read on section expand. Done sorted reverse (newest on top).
- **T-047 Settings UI compaction** — Language + Theme combined into a single `.card-row` (horizontal flex).
- Fixed default `bug_file_path` setting (was stale `'docs/bug_list.md'`); now hardcoded `'docs/bug-reports.md'` (T-048).
- Removed: `bug_file_path` setting (path fixed in template contract, migration v17 clears existing entries), `copy_if_missing` helper + 3 tests, `Repository::github_name_or_empty()` helper.

## [0.13.27] — 2026-04-22
- **Cross-repo sync: edits propagate** — `REQ-*.md` / `*.response.md` now sync via `copy_file_if_changed` (was `copy_if_missing`). Sender/recipient edits propagate to the other side.
- **Reject requirement flow removed** — ✗ button and `reject_requirement` command. If sender is unhappy → create a new `REQ-N+1_<slug>.md` with refined ask. Reject carried no data trail.

## [0.13.26] — 2026-04-22
- **Global CLAUDE.md template**: added section `# Cross-repo requirements (Message/Receipt pattern)` between `# File formats` and `# Versioning`. Formalizes what files, what folders, sync flow 1-6, who can edit/delete what.

## [0.13.25] — 2026-04-22
- **B-006 round 6 (confirmed)** — NPM precheck now calls `GET /api/users/me?expand=permissions` (without expand, `permissions` field is missing → precheck always failed for non-admin users). Confirmed via deploy on swan_info_test_app.

## [0.13.24] — 2026-04-22
- **B-006 round 5 (root cause + preventive check)** — "already in use" issue on nginx step was NPM-account-scope: `visibility='user'` users see only their proxy-hosts via API, but POST validation checks the whole DB. Added fail-fast precheck in nginx-step with clear instructions which NPM UI checkbox to tick.

## [0.13.23] — 2026-04-22
- **Flutter build fail: "No file or variants found for asset: .env"** — restored the `.env from secrets` step in deploy.yml (some projects use `flutter_dotenv` which reads `.env` from assets at runtime). Both patterns (`--dart-define` + `.env` file) now coexist.

## [0.13.22] — 2026-04-21
- **B-006 round 3:** aggressive cleanup fallback now scans all 3 host types (proxy-hosts / redirection-hosts / dead-hosts), not only proxy. Diagnostic dump of all domain_names across all hosts.

## [0.13.21] — 2026-04-21
- **B-006 round 2:** case-insensitive domain match + POST fallback that re-scans and DELETEs conflicting proxy-hosts on `400 "already in use"`, retries POST once.
- Template comments translated to English (Russian → English uniformity).

## [0.13.20] — 2026-04-21
- **B-006:** "needs update" branch now DELETE existing proxy-host + POST fresh instead of PUT (PUT with partial payload didn't reliably regenerate nginx config). Brief downtime (~5-10s) acceptable on first-deploy / broken-state.

## [0.13.19] — 2026-04-21
- **Flutter web template: build-args vs runtime-env collision** — Flutter web is a static build; env vars don't survive into runtime. Now baked in via `--dart-define` at `flutter build`. Dockerfile: `ARG API_BASE_URL` + `ARG APP_API_KEY`, base image `flutter:stable`.

## [0.13.18] — 2026-04-21
- **Template review round 5 (final calibration)** — clarifications on todo per-prefix id counter, D-NNN scope (app UI only), release workflow per-project file list, historical entries imperative voice.
- `docs/api.md` section moved out of global template (kept as opt-in addon).
- Template now 145 lines (was 185) — clean universal contract.

## [0.13.17] — 2026-04-21
- **Template review round 4** — bug-reports LLM policy reworked (3 allowed ops + delete priority over edit-two-fields), confirmed cleanup timing, MAJOR/MINOR bump asks dev, git tag/push by dev, `## [Unreleased]` has no date.
- `docs/benchmarks.md` moved out of global template (Go-specific, opt-in addon).

## [0.13.16] — 2026-04-21
- **N2 redone** — removed contradictory "LLM must write only values from this set" for `category` (clashed with edit-only-status/comment policy).

## [0.13.15] — 2026-04-21
- **Template review round 3 — finish** — Changelog `Deprecated` + `Security` categories added (full Keep-a-Changelog set: 6 types). Bug category clarification on LLM enum + app normalization safety-net.

## [0.13.14] — 2026-04-21
- **Template review round 3** — Todo id mandatory, effort fallback `0`, done empty-id slot example, done ordering rule, bug `created → in-progress` LLM-triggered, fix_attempts bump clarity, confirmed cleanup timing, API admin-matrix footnote, escape rules tightened, SemVer dev/LLM unified, Benchmarks per-project, Benchmarks degradation thresholds.

## [0.13.13] — 2026-04-21
- **Template review round 2** — Bug workflow synced across 2 source-of-truth files, `confirmed` workflow clarified, LLM doesn't create bug rows, `created` app-assigned, todo `review` status added, todo id LLM-assigned, done policy rewritten.
- `parse_done_tasks` rejects 2-field lines + new tests.

## [0.13.12] — 2026-04-21
- **Global CLAUDE.md template review** — severity `trivial` removed (UI had 4 grades), `VB-NNN` removed (not generated), `confirmed` removed from enum-values (terminal state), `fix_attempts` wording corrected ("incremented when status enters `testing`"), done format unified, escape rules clarified, todo/done LLM+user policy unified, api.md `in-progress` status added.
- `priorityClass` updated for new todo priority enum.
- `addBug` default category `unknown` → `other`, file loader normalizes unknown categories to `other`.

## [0.13.11] — 2026-04-21
- **Global CLAUDE.md template extended** with 4 new contracts: Versioning (SemVer), Changelog.md (Keep a Changelog), `docs/api.md` (server only), `docs/benchmarks.md` (Go server only). All English (universal contract).

## [0.13.10] — 2026-04-21
- **CLAUDE.md template split into two**: project-context (`claude.md.section.tmpl`) goes into per-repo `<repo>/CLAUDE.md`; rules (`claude.md.global.tmpl`) go into `~/.claude/CLAUDE.md` via the new "Sync global CLAUDE.md" button.
- Rust function `sync::update_claude_md_global` for writing the global block.

## [0.13.9] — 2026-04-21
- **`docs/done.md` v2 format** — 4 fields → 3 fields (`id | desc | version`) + date from `## YYYY-MM-DD` section header. `[x]` checkbox removed. Parser tolerant to legacy 4-field with `[x]`.
- F-028 Legacy v1 bug parser removed (user finished migration via "⬇ v2" button in 0.13.8).

## [0.13.8] — 2026-04-20
- **F-030 Changelog tab** in RepoDetail — 5th tab between Tasks and Secrets, renders `Changelog.md` as preformatted text.
- **"⬇ v2" button in BugNotes** — force-rewrite `bug-reports.md` in v2 format (migration tool for T-041).
- `docs/formats/REVIEW-2026-04-20.md` — unified source-of-truth review for todo/done/bug-reports formats.

## [0.13.7] — 2026-04-20
- **B-002 root cause: `each_key_duplicate`** — done.md rows under the same version+date had composite `t.id + '|' + t.date` collisions, Svelte 5 in production-build threw, render stuck on previous DOM. Fix: index-based `{#each ... as t, i (i)}`.
- 10s timeout kept as safety-net.

## [0.13.6] — 2026-04-20
- **Diagnostic (B-002 retry#4)** — 10s timeout on `readRepoTodo` / `readRepoDone` + console.log on each stage. Regression tests against real done.md + todo.md (`include_str!`).

## [0.13.5] — 2026-04-20
- **B-002 (3rd retry)** Done still showed "Loading..." — split shared `loading` into `todoLoading` / `doneLoading`, loadTodo/loadDone run independently.
- Section counters simplified (total count instead of English-only `status === 'open'` filter).

## [0.13.4] — 2026-04-20
- **B-002 (2nd retry)** Svelte `$state` + custom button → native `<details>`/`<summary>` (removes Svelte reactivity from click path).
- **B-003** removed tab-in-tab collapse in Stats and Secrets — Stats inline, SecretsPanel got `collapsible: boolean` prop.
- **B-001** scroll in Secrets/Stats tabs of RepoDetail (overflow-y:auto + min-height:0).
- **B-004** `ux_flow` category added to `tool` role in BugItem dropdown.

## [0.13.1] — 2026-04-20
- **F-022 DeployManifest extras persisted** (migration v15) — non-core placeholders saved as JSON in `deploy_manifests.extras`. Debounced 400ms on any field.
- **F-022 Go: `ENV_FILE_PATH` placeholder** (no longer secret) — bash conditional adds `--env-file` only when set.
- **Secrets: normalize line endings before encryption** — strips `\r`, trims, PEM-friendly trailing `\n`. Solves SSH_KEY copy-from-Windows issue.
- **Secrets: post-push verification** — list secrets after push, surface "GitHub confirmed but secret missing" silent-fail (usually PAT scope).
- **F-025 Reorder: per-row ▲▼ removed** — one pair in Sidebar header, targets selected item. Post-reorder highlight + scroll-into-view on wrap.
- **Sidebar-width 280 → 320px**.
- Nginx deploy: cert poll until `expires_on != null` (LE async issue). Go deploy: `--env-file` restored. F-021 done.md parser uses date-anchor. F-022 Go Dockerfile WORKDIR/-o collision fixed.

## [0.13.0] — 2026-04-19
- **F-022 Go deploy template** — new bundled language `go`. 9 placeholders, 7 required_secrets. Reference: `swanqu_server`.
- **meta.json schema v3** — rich-object placeholders with localized labels + auto_detect from repo files.
- **DeployScreen dynamic form** — rendered from meta.json placeholders.
- **F-025 Manual ordering** — migration v14 `sort_order INTEGER` on projects + repositories, ▲▼ buttons + D&D + auto-sort.
- **F-021 Docs viewer** — Tabs layout in RepoDetail (Overview/Bugs/Tasks/Stats). RepoDocsTab reads todo.md/done.md as tables.
- **F-026 Bug format v2** — 10 → 8 fields. Pipe-escape, newline-escape. Legacy v1 parser for transparent migration.
- **docs/formats/** — 5 formal specs (bug-reports v2, todo, done, claude-md-section, project-md).
- Tauri command `read_repo_file`.

## [0.12.0] — 2026-04-19
- **F-024 Sidebar UX**: collapse/expand-all buttons in sidebar header, projects collapsed by default on first launch, state persisted in SQLite settings.

## [0.11.0] — 2026-04-17
- Project graph fast prototype (cytoscape exploration), early micro-events, refinements in sync flow.

## [0.10.0] — 2026-04-17
- **F-019 Cross-repo requirements (REQ/Receipt pattern)** — sender writes `REQ-NNN_<slug>.md`, recipient writes `*.response.md`, sync replicates pairs. SyncScreen UI.

## [0.9.0] — 2026-04-17
- **F-017 Microservice connections** — many-to-many between projects and microservices, project_microservices table.

## [0.8.1] — 2026-04-16
- Hot-fix bundle for deploy template rendering.

## [0.8.0] — 2026-04-16
- **F-016 Deploy templates** — bundled flutter_web + go templates, DeployScreen with placeholders + required_secrets, render workflow files.

## [0.7.0] — 2026-04-16
- **F-015 Project & Repository CRUD overhaul** — assign_repository (cross-project move), role-based UI, role-priority sort.

## [0.6.0] — 2026-04-15
- Secrets management v1 — SecretsPanel with libsodium client-side encryption, PUT via GitHub API.

## [0.5.0] — 2026-04-15
- Stats v1 — incremental `bug_stats` table with handlers (later replaced by VIEW in v0.16.0).

## [0.4.0] — 2026-04-08
- BugNotes initial UI — MD-first storage with parsing on load and write on edit.

## [0.3.0] — 2026-04-02
- Multi-project model — projects table, sidebar tree, role-based repo grouping.

## [0.2.0] — 2026-03-31
- GitHub OAuth → PAT auth, listRepos integration, repo metadata caching.

## [0.1.0] — 2026-03-29
- Initial project scaffold: Tauri v2 + SvelteKit + Svelte 5 + TypeScript + Rust + SQLite.
