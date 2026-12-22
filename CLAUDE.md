# canopy

A live-updating TUI that shows every git worktree of a repo at a glance — the view from above the trees.

## Why it exists

In agentic development many agents work in parallel, each in its own linked worktree. You lose track of
what each tree is doing. Re-running `git log --oneline --graph --all` plus `git status` in every worktree
is tedious, and neither command shows the whole picture.

Existing tools each cover a piece, none covers the whole:
- gwq / lazyworktree / worktrunk: worktree table with dirty + ahead/behind, but no commit graph.
- keifu / gwm-cli: graph with an "uncommitted" row, but single worktree or manual refresh.
- lazygit: worktree panel without dirty state, 10s polling, graph not annotated per worktree.
- herdr (the multiplexer the author uses): sidebar shows only branch + ahead/behind.

**canopy's unique core:** an `--all` commit graph where each worktree's HEAD is labelled and gets a
synthetic "uncommitted changes" node when dirty, kept live automatically, with diffs one keypress away.

This is not another general git client. No staging, committing, rebasing, etc. Read-only monitoring,
with one exception the user confirms each time: cleaning up a worktree whose work is already merged.

## Requirements

- **Self-contained:** single static binary; the only runtime dependency is the `git` executable.
  Shell out to git — no libgit2/gix. (Matches whatever the user's git sees, config included.)
- **Fast:** startup feels instant on repos with thousands of commits and ~10–20 worktrees; refresh never
  blocks input.
- **Overview first, details on demand:** the main screen answers "what is every tree doing, and which are
  dirty?" Drill-down (diff, full commit message) via keyboard and mouse.
- **Never interfere with agents:** every git invocation uses `--no-optional-locks` (or
  `GIT_OPTIONAL_LOCKS=0`) so `status` never grabs `index.lock` while an agent commits. Never write to the repo
  (or a remote), except the cleanup the user picks, each item verified to lose nothing (see Design
  decisions, Cleanup).

## Stack

Rust + ratatui + crossterm. Keep dependencies lean (ratatui, crossterm, notify for fs events, maybe
anyhow). No async runtime unless clearly needed — threads + channels are fine.

Crate name `git-canopy` (crates.io `canopy` is taken); binary `canopy`. Also usable as `git canopy` via a
`git-canopy` symlink/copy on PATH.

## Target layout

```
┌ worktrees ────────────────┬ graph (all branches) ─────────────────────┐
│ ● main         ↓2   clean │ ◌ [feat-auth]  +3 ~2 ?1  uncommitted      │
│ ✎ feat-auth    +3 ~2 ?1   │ * a1b2 (feat-auth) add token refresh      │
│ ✎ fix-parser   ~1         │ │ ◌ [fix-parser]  ~1                      │
│ ● refactor-db  ↑4         │ │ * c3d4 (fix-parser) handle eof          │
│                           │ |/                                        │
│                           │ * 9f8e (main) merge #12                   │
└───────────────────────────┴───────────────────────────────────────────┘
 Enter: diff (commit or worktree)   Tab: switch focus   q: quit
```

- Left: one row per worktree — dirty marker, branch (or detached sha), staged/modified/untracked counts,
  ahead/behind vs upstream and/or vs the main branch. Selecting a worktree jumps the graph to its HEAD.
- Right: graph of all refs, newest first, with lanes drawn in box/unicode characters. Worktree HEADs are
  labelled `[name]`; dirty worktrees get a `◌` pseudo-row above their HEAD.
- Enter on a commit → `git show --stat -p`; on a `◌` row or dirty worktree → working-tree diff
  (`git diff HEAD` + untracked files listed/shown). Scrollable diff view with basic +/- coloring, Esc back.
- Mouse: click to select, wheel to scroll.

## Git facts to build on (git ≥ 2.43 on the dev machine)

- `git worktree list --porcelain -z` → worktree path, HEAD, branch, detached/locked/prunable.
- `git -C <wt> --no-optional-locks status --porcelain=v2 --branch -z` → `# branch.oid/head/upstream/ab`
  headers + entries (`1`/`2` changed, `u` unmerged, `?` untracked).
- `git for-each-ref --format='%(refname) %(objectname) %(worktreepath) %(upstream:track)'`;
  `%(ahead-behind:<ref>)` exists since git 2.41.
- Graph: build lanes yourself from `git log --all --topo-order -z --format=%H%x00%P%x00%D%x00%an%x00%at%x00%s`
  (cap the count, e.g. 1000, lazily load more). lazygit's `pkg/gui/presentation/graph` is a good reference
  for the pipe/lane algorithm.
- Commit diff: `git show --stat -p <sha>`. Worktree diff: `git -C <wt> diff HEAD` plus
  `git -C <wt> ls-files --others --exclude-standard`.

## Refresh strategy

Editing a file does NOT touch `.git`, so watching `.git` alone misses new dirty state. Combine:
1. fs watch (notify crate) on the common git dir (`git rev-parse --git-common-dir`): `refs/`,
   `packed-refs`, `HEAD`, and each linked worktree's admin dir `<common>/worktrees/<name>/` (its `HEAD`,
   `index`). Watch directories, not files (git writes via `*.lock` + rename); ignore `*.lock`; debounce
   ~150ms. On event → reload refs/graph and the affected worktree's status.
2. fs watch on each worktree's directories (one non-recursive watch per dir; skip `.git`, git-ignored
   dirs from `ls-files -o -i --directory`, nested repos; new dirs get watched as they appear). An edit
   runs `git status` for that worktree only, at most once per 2s (`MIN_GAP`). Set up before the first
   status pass so no edit slips in between.
3. Poll as a safety net, spread out: each worktree has its own slot, run one at a time. Unwatched
   worktrees every `--interval` (60s), watched ones every 10 min (`FALLBACK`; network filesystems only
   report this machine's changes). `--no-poll` disables polling (events + `r` only).
4. Pure polling where events can't work: the filesystem type comes from `/proc/self/mountinfo`
   (`fsinfo.rs`); 9p/drvfs (WSL2 `/mnt/c`), virtiofs and FUSE aren't watched at all. Worktrees over
   10k dirs or past the inotify limit are polled too. The dev machine is WSL2.
One shared cache per common dir; don't redo graph work when refs haven't changed (fingerprint refs).
UI thread only renders snapshots received over a channel.

## herdr agent activity

Goal: see at a glance whether an agent is working in each worktree, and above all whether one is
**blocked waiting for the user**. Works when canopy runs standalone in any terminal, not only inside
herdr; when herdr isn't reachable the feature is invisible. `--no-herdr` turns it off.

- **Transport:** talk to the herdr server directly over its Unix socket with newline-delimited JSON
  (one request per line, responses echo `id`). No shelling out to the `herdr` binary. Socket path:
  `HERDR_SOCKET_PATH`, else `HERDR_SESSION=<name>` → `<config>/sessions/<name>/herdr.sock`, else
  `<config>/herdr.sock`, where `<config>` is `$XDG_CONFIG_HOME/herdr` or `~/.config/herdr` (herdr's own
  rule; a node-local `XDG_CONFIG_HOME` is how a shared home runs one herdr per node, see Remote
  machines). No socket / connection refused → hidden, retried with backoff.
- **Reads (protocol 22 / herdr 0.9.3, shapes from `herdr api schema --json`):** `agent.list` →
  `result.agents[]` with `pane_id`, `workspace_id`, `agent`, `name`, `agent_status`
  (`idle|working|blocked|done|unknown`), `cwd`, `foreground_cwd`; `workspace.list` →
  `result.workspaces[]` with optional `worktree.checkout_path`.
- **Mapping agent → worktree:** longest path-prefix match of the agent's `foreground_cwd` (else `cwd`),
  canonicalized, against the canonical worktree paths; if nothing matches, its workspace's
  `checkout_path`. Agents outside this repo are ignored.
- **Live updates:** a second connection does `events.subscribe` for pane/workspace/worktree lifecycle
  events plus `pane.agent_status_changed` per agent pane (that subscription requires a `pane_id`).
  Per herdr's docs: subscribe first, then do authoritative reads; events are only invalidation signals
  that trigger another `agent.list` + `workspace.list` (bursts are coalesced). When the set of agent
  panes changes, resubscribe. On `events_lost` (error on the subscription, which herdr then closes),
  EOF or a broken socket: reconnect with backoff. If subscribing is rejected twice, poll `agent.list`
  every 2s instead.
- **Display:** a marker per worktree by its most urgent agent state — `◆ blocked` (bold red),
  `▶ working`, `✓ done`, `· idle` — with `×N` when several agents share a worktree; the same glyph on
  the worktree's `[name]` label in the graph; footer `herdr: 3 agents, 1 blocked`.
- **The only write-like calls**, both on the user's explicit request: `a` (or a double-click on the
  agent marker) sends `agent.focus` for the worktree's most urgent agent so herdr jumps to that pane;
  `s` (or a double-click on the path) opens a shell pane below canopy's via `pane.split` (see Shells);
  `t` does the same and then types ` exec <git tui>` into that new pane (`pane.send_input` with
  `keys: ["Enter"]`, the exact request `herdr pane run` sends, captured with a logging fake socket),
  since `pane.split` takes no command; Backspace cleanup sends `worktree.remove` for the workspace
  backed by the removed checkout, or `workspace.close` when only the workspace is picked (see
  Cleanup). canopy never prompts, sends keys to, starts or stops
  agents; the only input it sends goes to a pane it just created.
- **JSON:** a small hand-written parser (`herdr/json.rs`), written before serde came in for the remote wire; it could move to `serde_json` now.
- **Learned from the live server:** herdr answers one request per connection and then closes it, so
  every request opens a fresh connection; only the subscription connection stays open. Tests run the
  client against a fake server on a temporary socket (events, `events_lost`, focus, unreachable); the
  live check against the real server used only `agent.list`, `workspace.list` and `events.subscribe`
  (`cargo run --example herdr`).

## Milestones

1. Scaffold: cargo project, module layout (git layer / model / ui / watch), CI-free `cargo test` setup,
   a `scripts/mkfixture.sh` that builds a throwaway repo with several worktrees in various states
   (clean, dirty, ahead, detached, untracked-only) under a temp dir for manual and automated testing.
2. Git layer + model: parse worktree list, status v2, log; unit tests on captured outputs.
3. Worktree panel + live refresh (poll first, then fs watch).
4. Graph with lane rendering, worktree labels, dirty pseudo-rows.
5. Diff view for commits and worktrees.
6. Polish: mouse, resize, help popup (`?`), `canopy [path]` arg, `--interval`, graceful non-repo error.
7. (Later, not now) herdr plugin: `herdr-plugin.toml` with a popup pane running canopy and a startup
   poller that sets a per-workspace `$wt_dirty` sidebar token via `herdr workspace report-metadata`.

## Status (2026-10-30)

Released as 0.4.0 (2026-10-30), which ships both planned milestones below, "0.4 multi-repo" (steps 1–4) and "0.5 remote machines" (steps 1–4: `canopy serve`, `HOST:PATH`, one repo seen from several machines shown once with forwarded file events, `--herdr-repos` per host, `--host`, `canopy remote install`), plus folding repository groups in the worktree list (`n`, `f`), `--host` as "the same repositories on that host too" (see Scope), and the cleanup popup with items to pick, merged into any branch, remote branches and branch labels (see Design decisions, Cleanup; `PROTOCOL` 4). Assets for x86_64 and aarch64 musl. Details in the sections below.

Open, in rough order:
- A serve that finds no herdr says so: report the socket path it tried (in the hello or a herdr-state message) so the header/details can show `gh-b-001: no herdr (looked in …)` instead of looking like a host without agents (the user hit this with `CANOPY_REMOTE_CMD` exported in another shell).
- Remote gaps: a local herdr-found repo matching a remote owner is shown twice; a remote owner that stays down doesn't hand over to a mirror; `cleanup::plan` rechecks only its own host's herdr.
- Maybe herdr's saved machines as hosts (`herdr machine list`).
- `workspace.close` (only the herdr workspace picked) is tested against the fake socket only, not a live herdr; herdr's CLI says only "Close a workspace", so check on a throwaway server that it leaves the checkout.
- The base-branch guess is wrong when the integration branch isn't main/master/trunk/develop (whisker_sensor_repo: `bluerov-whisker-imu`, 119 commits ahead of `main`): ahead/behind, change size, overlaps and `b` compare with `main` there. Cleanup no longer depends on it. Maybe `git config canopy.base` per repo, or a hint when everything is in the main worktree's branch.

## Roadmap after 0.2

Still read-only apart from cleanup. No git operations on work in progress (staging, committing,
rebasing in an agent's worktree races the agent and breaks the "never interfere" guarantee); a key
hands off to a real git TUI instead. Cleanup is different: it only deletes what loses no commits
(work merged into some other branch), with no busy agent, after the user picks it.

- **0.3, reviewing agent work (built):** `t` opens a git TUI (lazygit, …) in the worktree, the same way `s`
  opens a shell; a change-size column (`+412 −38` vs the base branch, uncommitted included); `b` diffs
  a worktree against its merge base with the base branch (everything the agent did); overlap warnings
  between worktrees that touch the same files.
- **Cleanup (built, remodeled 2026-10-29):** `⌫` marks worktrees that are safe to clean up; Backspace
  opens a popup to pick what goes (herdr workspace, checkout, branch, remote branch; or a commit's
  branch labels), a double tap deletes the default. canopy's one write, see Design decisions.
- **Later:** graph search and a per-worktree filter (a path filter is built, see Design decisions); `e` opens `$EDITOR` at the file/line under the
  cursor.
- Not planned: notifications (herdr already notifies on blocked agents).

### Multi-repo (0.4, built)

Agents often work in several projects at once; one canopy should be able to watch all of them.

Built (step 1): every `PATH` argument is a repository (deduplicated by common dir in `main.rs`), each with its own `watch::Worker`; `App::repos` holds per-repo state (`Repo`: snapshot, worker, herdr agent mapping, the parked graph `Panel`, load-more bookkeeping), and `App::snap`/`App::graph` are those of `App::active`. **Invariant: the active repo is the repo of the selected worktree-list row** (`App::follow_wt_selection`, run after every handled message and on moves/clicks), so everything that acts on "the focused worktree" or the graph keeps using `self.snap` and plain worktree indexes. The worktree list's base rows are `App::wt_rows` (`WtRef::Header(r)` / `WtRef::Tree(r, wi)`); only its rendering, per-row markers (`App::cleanup_in`, `agent_activity_in`), the herdr footer and refresh summary span all repos. Header rows (`Key::Repo(common dir)`, never expand) only with several repos; duplicate repo names get their parent directory (`App::repo_label`). Built (step 2, shared resources): one `watch::Hub` (`watch/hub.rs`) holds the only notify watcher; each worker registers (`Hub::register` → `Watches`, dropped = all its watches gone) and the hub routes each event to the owner of the nearest watched directory at or above its path, so a repo nested in another's checkout doesn't wake the outer one; watches are refcounted per directory; `Watches::remaining` is a global budget (`MAX_TOTAL_DIRS` 50k, at most half of `fs.inotify.max_user_watches`) on top of the per-tree `MAX_WATCH_DIRS`, and a tree that doesn't fit is polled. `watch::spawn` still makes its own hub (tests); the UI uses `spawn_with` with one hub. Every `par_map` job takes one of `GLOBAL_PARALLELISM` (8) process-wide slots (`SLOTS`), so N repos at startup don't run N×6 git processes; UI-side diff loads don't take slots (they stay responsive). Built (step 3, `--herdr-repos`): repositories are added and removed at runtime, so each `Repo` has a stable `id` (snapshots arrive as `UiMsg::Snapshot(id, …)`, never by index) and its own `common_dir`; `App::add_repo` / `remove_repo` keep the selection on its row and the active-repo invariant. Discovery (`App::discover_repos`, on every herdr view): `herdr::dirs` (agent cwds + workspace checkouts) not seen before are resolved with `git::discover` off the UI thread (`UiMsg::Discovered`, cached per directory forever, misses included), then `reconcile_repos` adds every repository named and gives each herdr-found one that no longer is a grace (`HERDR_REPO_GRACE`, 2 min: an agent restarted, or the user reviewing its work) before removing it; the event loop wakes for that deadline (`App::next_deadline` / `tick`). Command-line repos are never removed; herdr unreachable removes nothing. Dropping a `watch::Handle` now sends `Msg::Stop` (the hub holds a sender, so the channel alone never closed and a dropped worker kept running). Built (step 4, remote prep): `model::Host` (only `Local` so far) on every `Repo`; repos are identified by (host, common dir), and inset keys are `Key::Worktree(host, path)` / `Key::Repo(host, common dir)`, looked up with `App::find_worktree(host, path)` (`wt_key` for the shown repo). The UI no longer runs git: `watch::Handle` answers `doc`, `patch`, `message`, `cleanup_plan`, `cleanup_run`, each with a `Reply<T>` callback (called on another thread; the UI's callbacks only send a `UiMsg`), so a remote handle can answer the same calls in 0.5. Requests go to the repository they concern: inset docs by key (commits → the shown repo), the diff view to `DiffView::repo` (set when opened), copy to the diff view's repo or the shown one, cleanup to the shown repo (`UiMsg::CleanupPlan(id, …)`, `App::confirm` keeps the id). Local handles run each request on a thread of its own, outside the worker's git slots (as before). The cleanup handle reads this host's herdr socket, worktree dir and `HERDR_WORKSPACE_ID` itself (`Config::herdr`, off with `--no-herdr`). Left on the UI side, both per-host rather than per-repo: `--herdr-repos` resolving directories with `git::discover`, and `App::herdr_dir` for the "herdr made it but can't see it" guard (in 0.5 both come from each host's serve).

- **Boundary:** everything per repository stays per repository. One `watch::Worker` (and one
  `Snapshot`) per common dir, unchanged; `App` holds a list of repos instead of one `snap` + `worker`.
  **Rule until then:** new features compute their data in the worker into `Snapshot`/`WorktreeView`
  and never assume the UI has only one repo (key things by worktree path, which is unique across repos,
  or by common dir, never by index into one global list).
- **Prepare for remote machines (0.5) in 0.4 (built, step 4):** key worktrees and repos by `(host, path)` / `(host, common dir)`, with host = local for now (a path is not unique across machines: `/home/me/proj` exists on the laptop and the server). And the UI stops running git itself: diffs, copy (`y`), overlap docs and cleanup become requests to the Worker that owns the repo (a message API, local-only at first), which is the seam a remote Worker plugs into.
- **Layout:** the worktree panel lists all repos, grouped under a header row per repo (repo name, base
  branch, worktree/dirty counts); the graph shows the repo of the selected worktree (or header). Moving
  the selection into another repo swaps the graph; per-repo graph cursor/expansion state is kept. Tabs
  and stacked graphs were considered: tabs are no better than two canopies in herdr panes, and several
  graphs on one screen get unreadable.
- **Which repos:** every `PATH` argument (`canopy ~/a ~/b`); with `--herdr-repos`, also every repo that
  a herdr agent's cwd or a workspace's `checkout_path` is in (discovered with `git rev-parse
  --git-common-dir`, deduplicated by common dir, added/removed as agents come and go). A single
  repo behaves exactly as today (no header row).
- **Shared resources (built):** one herdr connection for all repos (agents are matched against every repo's worktree paths); a global cap on concurrent git processes across workers; one inotify watcher shared by all workers with a global budget; `--base` applies to every repo, else per-repo detection.
- **Footer/details:** herdr summary across all repos; the details line names the repo when there are
  several.

### Scope: one repository, several machines (decided 2026-10-22)

After using multi-repo canopy daily, the user found many repositories in one view mostly distracting: one repository is usually one project. Multi-repo stays (folding, `n`, `f` are needed by `--herdr-repos`), but no more work goes into its UI: the "solo" key, the three-pane layout and an agents view are dropped. The model is four modes: plain `canopy` = the repository it starts in, local only; `--host HOST` = the same repositories on HOST too; `PATH` arguments = repositories named by hand, to which every `--host` applies as well; `--herdr-repos` = every repository a herdr agent is in, on this machine and each `--host`.

- **`--host` is independent of the paths:** repositories (the cwd's, or each `PATH`) × hosts (this machine + every `--host`). `main.rs` maps each one to its main checkout (`checkout`: the common dir's parent, or the bare repo; a linked worktree is less likely to exist on another machine), then to a path relative to the home directory when under `$HOME` as given or canonicalized (`remote_path`; the serve resolves relative paths in the home there), else the same absolute path. On a shared filesystem that gives the same identity, so it becomes a mirror (shown once, agents merged, events forwarded); with separate clones it is a second forest; a miss is that repo's error on its header. `HOST:PATH` stays for a repository at a different path or on one host only. The cwd's repository is used whenever no `PATH` or `HOST:PATH` is given (`--host` used to suppress it). Matching by origin URL was rejected as fragile.
- **Header rows name machines for one project:** when every repository shown has the same name and each is on a different host (`App::header_label`), its header row is the machine (this one's short host name, `local_machine`, or the ssh host): `▾ tigris · base main · also on gh-b-001 · …`. Otherwise `App::repo_label` (`name @ host`), which the graph title always uses. Live from tigris: `canopy --host gh-b-001` in this repo showed that one header with gh-b-001 as a mirror.

### Remote machines (0.5, steps 1–4 built)

herdr does cross-machine development (saved SSH machines, each with its own herdr server; people pair it with a personal network such as Tailscale). canopy should show every tree in one view, even when the trees are in different forests (clones on different machines). Found on 2026-10-12: an agent orchestrating sub-agents in a herdr on an HPC compute node (gh-b-001) while canopy ran on the login node; the trees were on the shared filesystem, but canopy saw no agents in them (they live in gh-b-001's herdr, whose socket is node-local) and their edits came only with the 10-min fallback (inotify sees only this machine's changes).

- **Shape: `canopy serve` over ssh stdio.** The local canopy runs `ssh <host> canopy serve <repos>`; the remote side runs the normal `watch::Worker`s there and streams snapshots back over stdin/stdout, and answers requests (diffs, copy text, cleanup plan/run). No listening ports: auth, encryption and NAT are ssh's job (Tailscale SSH covers the personal-network case); herdr chose the same model. Not inside herdr panes: canopy needs no terminal there.
- **What that gives for free:** the remote serve talks to *its own machine's* herdr over the local socket (agent markers per machine with the existing client, no dependency on herdr's undocumented `remote-api-bridge`); git and inotify run where the edits happen (~150 ms latency instead of the fallback poll); cleanup is planned, re-verified and run on the owning host.
- **Two separate concerns:** where git runs (one Worker per (host, common dir)) and where agents live (herdr servers). With separate clones they coincide. On a shared filesystem they don't: one repo, agents from several herdr servers, so a serve must be able to contribute *only agents* for a repo another host owns, and running two Workers on the same repo (double git load, trees shown twice) must be avoided. That needs a repo identity across hosts: canonical common-dir path plus a probe (same refs fingerprint, common dir inode), with a config override where that's unsure. Prefer watching from the host where the agent works (its inotify sees the edits).
- **Layout:** the repo header row names the host (`three-ux @ gh-b-001`); clones of one origin on several hosts are separate forests grouped together, each with its own graph (merging graphs across clones would need their objects in one place).
- **Practicalities:** a static musl binary per arch on the remote (installed by the user, or `canopy remote install <host>` copies it, like herdr's `machine add`); a version handshake as the first message; serialization of `Snapshot`, requests and capped/paged diffs (serde, see below); `BatchMode=yes` ssh, never prompting, an unreachable host hidden with backoff like an unreachable herdr. Discovery: `canopy host:path` arguments, optionally herdr's saved machines (`herdr machine list`), and per host the repos its herdr's agents are in (`--herdr-repos`).
- **Built (step 1, the wire and `canopy serve`):** `remote/` (`mod.rs` protocol, `serve.rs`, `client.rs`). `canopy serve [-i|--no-poll|--base|--no-watch|--no-herdr] [--] PATH...` runs one `watch::Worker` per repository (one `Hub`) and herdr's client, and speaks newline-delimited JSON on stdin/stdout: `ToClient::Hello {protocol, version, host}` first (`PROTOCOL` must match exactly, else the client reports both versions), `Repos` (each path argument → `RepoInfo {id, common_dir}` or its error, sent before any snapshot), then `Snapshot {repo, snap, graph}`, `Herdr(view)` and `Reply {id, result}`; the client sends `ToServer::Request {repo, Refresh|LoadMore}` and `Call {id, repo, Doc|Patch|Message|CleanupPlan|CleanupRun}`, answered by the server's own `watch::Handle`. Closing the client's end stops the server. The graph (`Snapshot::graph` is `#[serde(skip)]`) goes only when its `Arc` changed since the last one sent for that repo, ~365 bytes per commit, so up to ~365 KB on ref moves; graph cells are packed as (chars, colors). The serve moves its protocol fds away from 0/1 (fd 0 → `/dev/null`, fd 1 → stderr), so no child process or stray print can touch the stream. The client (`client::connect(Command, emit)` → `Conn`, `Conn::handle(repo)` → `RemoteHandle` with `watch::Handle`'s methods) skips up to 200 lines of login-script noise before the hello, keeps the last graph per repo, fails pending calls when the connection ends, and reports the end as `Event::Closed` with the server's last stderr lines. `client::ssh(host, args)` builds `ssh -T -o BatchMode=yes -o ServerAliveInterval=15 -- host <shell-quoted args>`, `client::serve_args` the remote command line from a `Config`. Tested with the real binary locally (`tests/remote.rs`: snapshots, calls, graph reuse, noise before hello, protocol mismatch, missing canopy) and live over ssh from tigris to gh-b-001: snapshots plus gh-b-001's herdr agents, which the login node can't see otherwise.
- **serde (decided with step 1):** `serde` (derive, rc) + `serde_json` for the wire instead of hand-written serialization. syn/quote/proc-macro2 were already built for ratatui (derive_more, strum), so the derive costs little compile time; the release binary grew 1.71 → 1.91 MB. `WorktreeView::op` became `git::worktree::Operation` (a `&'static str` can't be deserialized). Paths must be UTF-8 to cross the wire.
- **herdr on a shared home (found with step 1):** herdr's socket is `$XDG_CONFIG_HOME/herdr/herdr.sock`, and the user's `~/bin/herdr` wrapper sets `XDG_CONFIG_HOME=/tmp/$USER/xdg/<arch>` (node-local, one server per node). canopy used to ignore `XDG_CONFIG_HOME` (fixed: `herdr::socket_path_from`), but a non-interactive `ssh host canopy serve` still doesn't have it, so its serve sees no herdr: the remote command needs that environment (a per-host remote command or env in step 2, or the user's wrapper).
- **Built (step 2, the UI):** `HOST:PATH` arguments (`main.rs::remote_arg`, scp-like: a colon before any slash, and not an existing local directory; grouped per host, in order). `Host::Ssh(name)`. `App::remotes` holds one `Remote` per host: its paths, `Conn`, state (`Connecting` / `Up(version)` / `Down {reason, retry}`), its herdr view and herdr worktree dir (from the hello). `App::add_remote` lists one placeholder `Repo` per path right away (`Repo::remote` = `RemoteSlot {arg, id}`, `Worker::Remote(None)`); `ToClient::Repos` fills them in (common dir, `Worker::Remote(Some(handle))`), drops a path that is the same repository as an earlier one, and puts a path's error on its repo (`Repo::error`, shown on the header row). Events arrive as `UiMsg::Remote {host, attempt, event}`; events of an older connection attempt are ignored. `Repo::worker` is `Worker::Local(watch::Handle)` or `Worker::Remote(Option<RemoteHandle>)` with the same methods (`None` answers `NOT_CONNECTED`). herdr is per host: `App::herdr_of(host)` (this machine's `App::herdr` or the host's), and `map_agents`, `agent_activity_in`, `herdr_unseen(r, w)` (with `herdr_dir_of(host)`), `repo_agents_in_state` and the footer use the repo's host. A closed connection keeps the repos' last snapshots, drops the host's herdr view (so `⌫` isn't offered while it's down: the unseen-workspace guard), and retries with backoff (`RETRY_MIN` 2 s doubling to `RETRY_MAX` 60 s, through `next_deadline`/`tick`). Header rows show whenever any repo is remote (`App::headers`), labelled `name @ host` (duplicate names disambiguated within a host). `s`/`t` on a remote worktree open `ssh -t host 'cd <path> && exec …'` (a login shell, or `--git-tui`, else the first of lazygit/gitui/tig found there) like a local command, from `$HOME` here; `a` sends `Call::FocusAgent` to the host's serve, whose herdr focuses the pane. `--remote-cmd` / `CANOPY_REMOTE_CMD` (default `canopy`) is one setting for all hosts, passed to the remote shell unquoted so `XDG_CONFIG_HOME=/tmp/$USER/xdg/$(uname -m) ~/bin/canopy` expands per host; truly per-host commands would need a config file (not done). `CANOPY_SSH` replaces the ssh program (tests use a script that runs the command line locally; `App::ssh`). Tests: `ui::tests::remote_hosts` (fake ssh + scripted server: placeholders, duplicate, error, snapshot, herdr mapping, disconnect, retry, `NOT_CONNECTED`). Live, from tigris to gh-b-001 in a private tmux: the remote repo with gh-b-001's herdr agents, graph switching, a commit diff over the wire, `s` and `t` (lazygit) via tmux split, killing the remote serve (disconnected header, `⌫` withdrawn, reconnected after the backoff) and quitting (the serve exits).
- **Built (step 3, one repository seen from several machines):** `git::identity(common dir)` = canonical path | inode | birth time | `statvfs` fsid (the device number differs per node on CephFS: 93 on tigris, 48 on gh-b-001; everything else matched, checked live). `RepoInfo::identity`; local repos compute it in `add_repo`. `PROTOCOL` 2: the serve starts nothing until `ToServer::Watch {repo, mode}` (`Mode::Full` = a worker and snapshots, `Mode::Events` = `watch::spawn_events`, file events only, sent as `ToClient::Touched {repo, paths}`; a new mode stops the old worker first). Calls don't need a worker (`watch::Calls`, which `Handle` wraps), so an events-only repo still answers diffs and cleanup. In the UI a remote path whose identity matches a repository already shown becomes a `Mirror {host, arg, id, handle}` of it (`remote_repos`), watched `Events`; otherwise `Full`. The owner is this machine if the repo is named locally (local repos are added before remotes), else the first host to answer. `Touched` from a mirror goes to the owner's worker as `watch::Request::Touched(paths)`, handled like its own fs events (`on_fs_events(paths, forwarded)`) except that a forwarded path maps to its worktree by the worktree list, not by this machine's watches; events-only workers forward edited worktree roots plus the git dir paths that pass the usual filter, and reload only the worktree list (`list_worktrees`, no refs/ahead-behind). herdr views: `Agent::host` / `Workspace::host` (`#[serde(skip)]`, set by `View::on(host)` when a remote view arrives); `Repo::view` = its host's view merged with its mirrors' hosts' (`View::merged`), which `Repo::agents` indexes; `assign` matches a workspace id only within the same host. `a` focuses through the agent's own host (`mirror_worker`); cleanup is planned and run via the host whose herdr has the checkout's workspace (`herdr_workspace_host`, carried in `UiMsg::CleanupPlan(id, via, …)` and `App::confirm`), and the unseen-workspace guard looks at every contributing host's herdr dir and the merged workspaces. Header: `· also on <host>` (⚠ when that host is down); details name what it contributes. A removed owner (herdr-found, after its grace) promotes its mirrors back to repositories of their own (`promote`). Tests: `refresh::another_machines_events_reach_the_worker` (an owner with no watching or polling sees an edit and a commit through an events-only watcher), `remote::events_only_forwards_file_events`, `ui::tests::shared_filesystem_repo_is_shown_once` (one repo, mirror, the other host's blocked agent on it, `Watch Events` sent). Live on tigris + gh-b-001 with `--no-poll` and a fixture under `target/`: shown once with `also on gh-b-001`; an edit made on gh-b-001 appeared on the login node after 0.8 s and a commit after 1.0 s; without the remote argument the same edit was not seen at all (until a local edit triggered a status).
- **Not handled (step 3):** a local repo added later (`--herdr-repos`) that matches a remote owner is shown twice (owners are only chosen when a host answers); when a remote owner disconnects, its mirrors aren't promoted (its repos keep their last snapshot until it reconnects); a busy agent on another host is checked by the UI (merged view) but not again inside `cleanup::plan`, which only asks its own host's herdr.
- **Built (step 4, discovery per host and install):** `--herdr-repos` applies to every remote host: when a host's herdr view arrives, `App::discover_remote` sends the directories not looked up yet as `ToServer::Discover {id, dirs}`; the serve resolves them there (`serve::resolve`, giving each new repository an unwatched id) and answers `Answer::Found`; `UiMsg::RemoteFound` fills `Remote::found`, and `reconcile_remote` adds each named repository (a mirror when its identity matches one already shown, else a repository with `RemoteSlot { arg: None, .. }`, `from_herdr`), re-links them by common dir after a reconnect (server ids die with the connection: `disconnected` clears `found` and the ids of herdr-found slots and mirrors), and drops those its herdr no longer names after `HERDR_REPO_GRACE` with `ToServer::Unwatch`. The local `reconcile_repos` now only judges `Host::Local` repositories. `next_deadline` counts a herdr-found repo or mirror only while its host's herdr is reachable (else nothing is dropped and the deadline would spin). `--host NAME` connected without paths (since changed, see Scope). The footer shows `⚠ host down` for any disconnected host (a host with nothing found has no header row). `canopy remote install HOST [--dir DIR] [--binary FILE]` (`remote/install.rs`, handled in `main` before the normal parser): one ssh probe (`uname -m`, the directory made and resolved with `pwd -P`, its `stat -c '%i %W'`, whether `canopy` there is a symlink), refuses a symlink (dev setups) and, when the directory is the same one seen here (inode + birth time match a local stat of that path: a shared home) and the architectures differ, refuses that too; copies this executable (same arch) or `--binary` through ssh stdin into a temp name and renames it; then runs `--version` there and checks what `canopy` resolves to for ssh commands, suggesting `--remote-cmd` if that's not it. A protocol mismatch now points to it. Tests: `ui::tests::herdr_repos_on_a_remote_host` (a scripted server that answers `Discover` via sed and logs what it gets: the repo appears, `Watch Full`, then dropped after the grace with `Unwatch`), `install::tests::remote_dirs`. Live: `--herdr-repos --host gh-b-001` from the login node showed the login herdr's five repos, with three-ux and rov-cad (also named by gh-b-001's herdr) shown once as `also on gh-b-001`; install into node-local `/tmp` on gh-b-001 worked, onto the symlinked `~/sw/aarch64/bin` was refused, and to x86 sporcsubmit into a directory of the shared home with the x86 build was refused.
- **Next:** maybe herdr's saved machines as hosts (`herdr machine list`); a local herdr-found repo matching a remote owner (still shown twice); promote a mirror when a remote owner stays down. Smaller: graph messages are full graphs (~365 bytes/commit) on every ref move; send only what changed if that ever matters.
- **Rejected:** reading other machines' agents through herdr's `remote-api-bridge` (`ssh <host> herdr --session default remote-api-bridge` pipes the normal JSON API, events included; verified with herdr 0.9.3): undocumented, and it fixes only agent markers, not the edit latency.

## Conventions

- Commit after each milestone (small, descriptive messages). Remote: `origin` =
  github.com/biao-geng-me/git-canopy (public). Push and publish releases only when the user asks.
- Releases: bump `Cargo.toml`, commit "Release x.y.z", annotated tag `vx.y.z` ("canopy x.y.z"), then a GitHub release with `canopy-x86_64-unknown-linux-musl.tar.gz` and `canopy-aarch64-unknown-linux-musl.tar.gz` (static musl builds: `canopy`, README, LICENSE) and their `.sha256` (`scripts/release.sh`, run once on each arch: x86 on a sporc node, aarch64 on tigris, with separate `CARGO_TARGET_DIR`s). The asset names have no version so `releases/latest/download/...` in the README stays valid. `gh` isn't logged in on tigris.
- Keep `cargo clippy` clean and `cargo test` green.
- README.md for users; this file for design intent — update it when design decisions change.

## Design decisions (made during implementation)

- **Graph sources:** `git log --branches --remotes --tags <worktree HEADs>` instead of `--all`, so stash
  and notes refs don't add noise; detached worktree HEADs are passed explicitly. Labels come from
  `for-each-ref` (not `%D`), so they don't depend on which worktree canopy runs in.
- **One row per commit:** lanes are drawn lazygit-style (`│ ╯ ╮ ┴ ┤ …`, two cells per lane) with no
  connector-only rows — denser overview than `git log --graph`. Lane colors are per column.
- **Crossings:** where a merge/branch pipe passes through an unrelated lane, the pipe stays continuous
  (`─`, in the pipe's color) and the lane is broken for that one cell, instead of an ambiguous `┼`.
  Nerd Fonts' branch-drawing range (U+F5D0–U+F60D, from kitty) has arcs and connected nodes but no
  bridge/hop glyph, so plain box drawing is used and works in any font.
- **Trunk lane:** lane 0 is reserved for the base branch tip from the top of the graph (invisible until
  the tip row), so the base branch is a straight line on the left and agent branches stack to the right.
  A dirty base worktree's `◌` row sits on that lane directly above the tip.
- **Uncommitted rows** are synthetic commits whose only parent is the worktree HEAD, inserted right above
  it, so the normal lane logic connects them (they get their own lane when the HEAD has children).
- **Worktree name** = branch name, or the directory name when detached. In the graph a branch that is
  checked out in a worktree is shown only as `[name]`; other refs as `(branch, remote, tag: x)`.
  A dirty worktree's `[name]` is on its `◌` row only (not repeated on its HEAD). Prunable worktrees
  don't get `[name]` labels.
- **Colors follow lanes:** each lane gets a color when it is allocated (by column), except that an
  uncommitted row's lane inherits the color of the lane it joins, so a worktree keeps its color whether
  dirty or clean. `[name]`, branch and remote labels use their row's lane color (`Row::color`), tags
  stay yellow, and the worktree list colors each name like its graph row.
- **Load on network filesystems (HPC):** each poll is ~1 metadata op per tracked file per worktree,
  which matters for the metadata server, hence worktree watching + 10-min fallback + staggering +
  `--no-poll`. Notify's inotify mask includes OPEN, so our own `git status` produces access events:
  the handler drops all access events (otherwise an endless status loop). Verified with strace: 30
  writes into an ignored `target/` → 0 statuses; 25 edits over 5 s → 4 statuses; `-i 8` with 8
  worktrees → one status per second, evenly spread.
- **Poll interval 60s by default** (user's call; `r` refreshes on demand, `-i` overrides). Measured
  cost of one `git status --no-optional-locks`: ~1 stat per tracked file + a readdir per directory,
  no content reads (e.g. 755 file syscalls for a 500-file tree, ~5 ms). Caveat: canopy never
  writes the index, so "racily clean" entries (files written in the same second as the index, e.g.
  right after `worktree add`) make every status re-read those files' contents until some normal
  git command refreshes the index. fs events still give ~150 ms latency for anything touching `.git`;
  only pure working-tree edits wait for the poll.
- **Remote labels are red** (`C_REMOTE`, not a lane color); local branches and `[name]` use lane colors.
  Gray was tried and dropped: next to the dim age and parentheses the remotes were easy to miss.
  Red is therefore not a lane color (the sixth lane is orange).
- **Pane chrome:** each pane has only a horizontal rule on top carrying its title after a short `──`
  lead-in (cyan when focused), plus a plain rule above the footer; no side lines, those columns stay
  blank (`render::panel`, with `render::content` for hit-testing/paging). Inside tmux/herdr, which draw their own pane borders,
  boxes were visual clutter. Only the `?` popup keeps a full frame, since it floats over content.
  The `?` popup puts the build (version, commit, date, target) on its bottom border so it is never
  clipped, flows the keys into as many columns as the width allows when they don't fit the height
  (`help_layout`), and scrolls (↑↓ j k PgUp PgDn g G, wheel; `↓ n more` on the border) only when
  even that doesn't fit; any other key or a click closes it.
- **Shells:** `s` / double-click on a worktree's path opens a shell there, first that works:
  (1) a herdr pane split below canopy's own (`pane.split` with `target_pane_id` = `HERDR_PANE_ID`,
  `direction: "down"`, the worktree as `cwd`, `focus: true`); herdr runs the user's shell there and
  closes the pane when it exits. Only when canopy runs inside herdr, never with `--no-herdr`.
  A popup came first (herdr 0.9.3 only pops up plugin panes, so it needed a linked plugin manifest),
  but popups can't be resized or moved, so it was dropped for a plain split, which needs no plugin;
  (2) the same inside tmux: `tmux split-window -v -c <path> -t $TMUX_PANE` (a `display-popup` came
  first and was dropped for the same reason); (3) an inset
  terminal in the lower half of the graph's space (`ui/term.rs`): a pty from `openpty` (libc) with
  `$SHELL` as session leader, emulated by the `vt100` crate (which doesn't answer queries, so cursor
  position / device attribute requests are answered from its callbacks), drawn cell by cell. While
  it has focus every key goes to it except `Ctrl-]`; `Tab` cycles worktrees → graph → shell. One inset
  shell at a time (a second request focuses it rather than hanging it up); closing canopy sends the
  shell's session SIGHUP. These two crates are the price of the inset; canopy is Unix-only anyway.
  Tested live: the inset in a private tmux, the herdr split in a fully separate herdr instance
  (relative `HOME` under the scratchpad), agent focus and the split request against a fake socket
  server.
- **Copying (`y` chords):** `y` then a key (`y` obvious thing, `h`/`s` sha, `b` branch, `m`/`M`
  subject/message, `p` path, `f` file, `d` diff) copies from the line under the cursor or the open
  diff (`ui/copy.rs`, `CopyCtx`); the footer lists what's available while `y` is pending. Text is
  produced and handed over off the UI thread (message via `git log -1 --format=%B`, diffs via
  `diff::patch`, which returns raw `git apply`-able text — the view's lines are sanitized, tabs
  expanded — with untracked files as new-file sections). Delivery (`clipboard.rs`, no deps), first
  that works: a local program (`clip.exe` fed UTF-16LE *without* BOM — verified: with one the BOM
  ends up in the clipboard; `pbcopy`, `wl-copy`, `xclip`, `xsel`; skipped over SSH), `tmux
  load-buffer -w -`, else OSC 52, which only the UI thread writes (between frames). Tested live:
  tmux buffer, OSC 52 caught by a private tmux with `set-clipboard on`, and `clip.exe` read back
  with PowerShell's `Get-Clipboard`.
- **Worktree row fields are clickable:** render records each row's agent-marker and path column
  ranges (`App::wt_fields`); a double-click on them focuses the agent / opens a shell, anywhere else
  opens the diff as before.
- **Mouse:** the line under the pointer gets a faint highlight (`HOVER`, fainter than the
  selection; `App::hover` is a screen row, so it follows scrolling, and keys clear it). Motion
  events only redraw when the hovered row changes. Clicking a worktree always jumps the graph to it,
  even if it was already selected (the graph cursor may have been moved away); a second click on it
  toggles its graph row, like Space in the list. The diff view's file list has the same hover
  (`DiffView::hover`); its click already only selects, there is nothing to toggle.
- **Selection highlight** is the same strength in both panels whatever has focus (focus is shown by
  the border color).
- **Ahead/behind:** `↑a ↓b` vs the base branch (`--base`, else first existing of main/master/trunk/
  develop, else the main worktree's branch), computed with `rev-list --left-right --count` and cached
  per (base sha, head sha). `⇡a ⇣b` vs upstream from status. The base worktree shows upstream only.
- **Change size** (`+412 -38`, wide rows): per worktree, merge base with the base branch → working tree,
  tracked files only. Computed in the worker, not with one `diff-index <merge base>` (that stats every
  file, as costly as a status) but as `diff-tree --numstat` merge base → HEAD (cached forever by the
  pair) plus `diff-index --numstat <merge base> -- <paths status reported>` (stats only those; all
  paths when status listed `MAX_PATHS`), merged per path (`Changes::merge`). `--no-renames`
  everywhere so every entry has one path (a rename counts as delete + add). `diff-index` doesn't
  refresh the index, so stat-dirty-but-unchanged files come back 0/0 and are dropped.
- **Overlaps:** for every pair of sides (worktrees with a status, plus the base branch itself when no
  worktree has it checked out), the files both changed in *their own work*, committed or not. A side's
  own work starts at the later of the pair's merge base and its fork from base (`merge-base` of the
  two decides which is later): without that, every branch that merely contains base's newer commits
  "overlapped" (caught by the fixture test), and a branch built on another overlapped all of its
  files. The base side's work starts at the pair's merge base (what base changed since the other
  forked = rebase/merge conflict risk). Uncommitted files are status's paths (untracked dirs as
  `dir/`, matching everything under them, `model::shared_files`). Merge bases and commit diffs are
  cached; O(n²) merge-base calls at startup (190 for 20 worktrees, parallel, after the graph is up),
  then only for moved HEADs. Shown on the row (`⚠ name +n`), in the details footer (files), and in
  the diff file list (`⚠ also in name`). `o` / a double-click on the `⚠` field opens
  `diff::Target::Overlaps`: one entry per shared file, its file list drawn as a table
  (`DiffDoc::columns` = this worktree then each other side, `FileDiff::cells` = each side's
  `+a -d`, `·` when untouched; the path column takes what the side columns leave, min 16, cut from
  the left since the diff pane's title has the full path), and every side's diff of the file
  under `── name, since <sha> ──` headings, this worktree first, each from its own-work start (kept
  in `model::Overlap` as `from`/`other_from`/`other_head`) to its working tree (`diff-index`, plus
  untracked files), or `diff-tree` to the base tip for a base side without a worktree. Two
  `diff-index` calls per pair, not per file. The view reloads when this worktree, any other side
  in it, or the overlaps change. `yd` gives both sides' raw patches with `#` comment lines: for
  pasting to an agent, not for `git apply`.
- **Merged / safe to clean up:** `WorktreeView::landed`, computed in the worker per (base sha, HEAD,
  branch, plus the refs fingerprint when HEAD isn't in base) and cached. **Merged into any branch
  counts (user's rule, 2026-10-29):** HEAD not in base but contained in another branch, local or
  remote (`for-each-ref --contains`), other than its own branch and its own upstream, is `Merged`
  (or `Unused` when the branch never moved) with `WorktreeView::merged_into` = that branch (local
  first, the main worktree's branch first; `watch::other_branch`), shown as `merged into <b>`.
  Found on whisker_sensor_repo, where agents' branches merge into `bluerov-whisker-imu` and `main`
  is far behind, so nothing was ever `⌫`. HEAD in base (`ahead == 0`): `Merged` if the branch's reflog has more than its
  creation entry (fast-forwarded or merged after commits of its own), else `Unused` (a fresh
  branch, a detached checkout of a base commit, or no reflog). `Unused` is removable too (user's
  call: no commits to lose, e.g. read-only test checkouts) but must not read as "done": gray `⌫`,
  no `merged` label, details "nothing to lose". HEAD not in base:
  `Applied` when every file it changed since the fork is identical at the base tip (`diff-tree
  --quiet <head> <base> -- <paths>`, read-only, unlike `merge-tree --write-tree`), which catches
  squash merges, rebases and cherry-picks; conservative when base has changed those files again.
  Merged worktrees show `merged` instead of `↑a ↓b`, no change size, and take no part in overlaps
  (their work being in base isn't a conflict). `WorktreeView::cleanup` adds the rest: not the main
  worktree, not on base, not locked or mid-operation, no staged/modified/unmerged files, no agent
  other than idle/done (`App::cleanup`), and the two guards below → `⌫` green (`Safe`), yellow when only untracked files would
  be lost (`Untracked`). Same glyph after `[name]` in the graph; the details line spells it out.
  `⌫`, not `✓`, which is herdr's "done". The `◌` row's "uncommitted" word is red.
- **Cleanup guards against agents canopy can't see** (an agent in another herdr, e.g. on another machine sharing the filesystem, or one that hasn't changed anything yet). (1) `Unused` worktrees that git used in the last hour (`model::FRESH_SECS`; `WorktreeView::git_used_at` = newest mtime of the admin dir's `HEAD`, `index`, `commondir`, `git::worktree::last_used`) aren't offered: a fresh tree is indistinguishable from a just-started agent's, and holding back something with nothing to lose costs only waiting; merged work isn't held back. (2) A checkout in herdr's worktree directory (`[worktrees] directory` in herdr's `config.toml`, default `~/.herdr/worktrees`, `herdr::worktree_dir`) that no reachable herdr has a workspace for (`App::herdr_unseen`, `model::herdr_unseen`; herdr unreachable or `--no-herdr` counts the same) is refused while git used it in the last hour (any commits), else only a warning (`cleanup::Item::warning`, decided 2026-10-30 after the user hit an orphan, three-ux `opwin`, whose workspace had been closed two weeks before): it can be ticked in the popup but is never in `default_choice`, and goes with a plain `git worktree remove`. Both are checked again in `cleanup::plan`/`run`. Tests backdate the admin dir (`Fixture::age`).
- **Cleanup (Backspace, `cleanup.rs`, remodeled 2026-10-29):** the user wanted to pick what goes after work is merged: worktree, branch, herdr workspace, remote upstream. Backspace on any worktree (its row, or its `[name]`/`◌` graph row; on a commit several worktrees share, the cleanable one) or on a graph commit without a worktree (`cleanup::Target::Worktree` / `Target::Refs {sha, refs}` with its Branch/Remote labels) asks the owning host for a `cleanup::Plan` off the UI thread: a list of `Item`s, each `What` (`Workspace`, `Checkout {path, ignored, stray_agents}`, `Branch(b)`, `Remote(Upstream)`), the `sha` it drops a ref to, its `keepers` (full ref names that keep that commit: `for-each-ref --contains`, plus the base branch, or the base's upstream for a remote, when the content is there squashed, `squashed_into`), a `blocker`, a `warning` (may be ticked, never in the default), and `requires` (a checkout goes with its workspace, a branch with its checkout). Rules: a branch needs a keeper other than itself (any local or remote branch, its own upstream included); a remote branch needs a keeper among the *remote-tracking* refs other than itself (the remote never loses its only copy; not the base's upstream); a checkout needs a clean tree (no untracked files), not main/current/locked/mid-operation, no busy agent, the herdr-unseen and fresh-tree guards, and a keeper (its own branch counts, so a clean unmerged checkout can go alone); a workspace not canopy's own, no busy agent. `Plan::check(chosen)` counts what is chosen together (an item's keepers minus every ref chosen), so two branches at one commit, or a local branch whose only keeper is the upstream being deleted, never both go; `toggle` propagates `requires` both ways and refuses a choice that fails `check`; `blocked(i)` gives the inherited reason for the popup. `default_choice` = greedy over the items in order, all or nothing for a worktree with a branch: only when its branch goes with a keeper other than its own upstream (pushed-only work, or a checkout that can't go, chooses nothing; the user picks). Popup (`ui::Confirm`, `draw_confirm`): `[x]`/`[ ]`/` - ` per item with sha, reason or "its commits are in …" (base, main worktree's branch, local, then remote); `↑↓` move, Space toggles, `a` all that can go, Enter/`y`/Backspace deletes what is chosen, Esc cancels; a second Backspace while the plan is checking deletes the default without the popup (opens it when the default is empty). `cleanup::run(plan, chosen)` builds a fresh plan for the same target, maps the chosen items onto it (same item, same sha, else "moved") and checks again, then: workspace + checkout → herdr's `worktree.remove {workspace_id, force:false}`; workspace alone → `workspace.close`; checkout alone → `git worktree remove` (never `--force`); branches → `git branch -D` only while the branch still points at the checked sha (`-D` because squash-merged branches fail `-d`; safe because of our own check); remote branches last → `ls-remote` confirms a keeper is at the same commit on its remote, then `git push --porcelain --force-with-lease=refs/heads/x:<sha> <remote> :refs/heads/x` (`git::run_net`: `GIT_SSH_COMMAND=ssh -o BatchMode=yes` unless an ssh command is configured, `GIT_TERMINAL_PROMPT=0`, 30 s timeout; a failure keeps that remote branch and is reported in the notice, the local items stay done). Footer: what was removed and `git branch <b> <sha>` to restore. Agents outside the workspace with a cwd inside the checkout (idle/done) are listed as left in a deleted directory; unrelated workspaces are never closed. Wire: `Call::CleanupPlan {target, base}`, `Call::CleanupRun {plan, chosen}`, `PROTOCOL` 4 (3 before item warnings). **herdr 0.9.3 `worktree.remove`, verified on a throwaway server** (relative `HOME`, every `HERDR_*` unset): runs `git worktree remove`, so a dirty checkout fails with `dirty_worktree_requires_force`; a clean one is removed (ignored files included) and the workspace is closed with all its panes; **the branch is left**, hence canopy deletes it; works the same for worktrees made by herdr (`worktree create`) or by git and opened in herdr. The main checkout's workspace also has a `worktree` record (`is_linked_worktree: false`). Tests (`tests/cleanup.rs`): plain git, squash-merged, merged into a non-base branch, two branches at one commit (worktrees and labels), refusals after planning, fresh and detached trees, a remote branch kept as the only copy and deleted once another remote branch has it, the lease keeping a remote branch someone pushed to, branch labels without a worktree, herdr removal, workspace alone, herdr refusals (fake socket); `refresh::merged_worktrees_are_marked_for_cleanup` covers `merged_into` and its loss when the keeping branch is deleted. Live (2026-10-29, private tmux on whisker_sensor_repo, popups only, nothing deleted): eight agent worktrees shown `merged into bluerov-whisker-imu`; their checkouts refused from the login node (herdr unseen), `din-5` + `origin/din-5` offered on its graph row.
- **Graph path filter (prototype, 2026-12-17):** `/` (prompt, whitespace-separated pathspecs from the repository root, empty = all; path candidates in a popup above it, `ui/complete.rs`: the word after the last space completes to the entries of the directory typed so far, then, unless it ends in `/`, paths whose name or whole path contains it, case ignored, then fzf-style paths with its letters in order (smallest window first); a typed name highlights its best match so Enter takes it, `Tab` completes, `↑↓`/Ctrl-n/p pick, Ctrl-w drops a path component. The candidates are the files and `dir/`s of every worktree HEAD's tree, `Calls::paths` (`ls-tree -r`, `Call::Paths` on the wire, still `PROTOCOL` 5), cached per repo by the HEAD set (`Repo::paths`) and asked for when `/` opens), `F` (the file under the cursor: an inset file row or the diff view's selected file; elsewhere clears) and `-p/--path` (relative to the cwd via `rev-parse --show-prefix`, normalized; a starting view only, not a mode: `/` and `F` change it). Per repository (`Repo::filter`, set from `Config::filter` for every repo); the worker gets `watch::Request::Filter` and reloads the log with `--parents --full-history --simplify-merges -- <paths>` (`git::log::FILTER_ARGS`): `--parents` makes `%P` the rewritten parents, without it lanes break. The worker feeds `Graph::build` adjusted worktrees (`Worker::filtered_worktrees`): a HEAD not in the filtered log moves to `git::log::nearest` (`rev-list -1` with the same args, cached per HEAD), recorded in `Graph::shown_head` (use `Graph::head_of` to match worktrees to commit rows); a worktree is dirty for the graph only with status paths under the filter (`model::in_filter`: file or directory prefix; magic/wildcards or `MAX_PATHS` truncation count as matching). `Graph::filter` says what a graph was built for; the UI re-sends `Filter` on any snapshot whose graph doesn't match its `Repo::filter`, which also covers a remote serve that reconnected (`PROTOCOL` 5). The worktree list, statuses, change sizes and overlaps are unfiltered. Not yet: the `◌` row's counts and its diff, and commit insets, are still whole-worktree / whole-commit; no rename following (`--follow` doesn't work with a graph).
- **Long diff lines wrap (2026-12-21):** the diff view used to cut lines and pan (`←`/`→`), never a deliberate choice; markdown prose (a paragraph per line) was unreadable that way. Now `App::wrap` (default on, `Z` in the graph and the diff view, one setting for both) wraps diff lines in graph insets and the diff view with `inset::wrap_ranges`: the first row full width, continuation rows a column narrower behind a blank +/- column, in the line's color (a dim `↪` there was dropped as unnecessary: a row without +/- reads as wrapped); a row breaks after its last space if that keeps at least half of it, else mid-word; spaces never start a row; narrower than `MIN_WRAP` (8) cuts. `z` flips one line against the setting (user's choice over per-file; `App::wrap_flips` by (doc key, path, line) for insets, `DiffView::flipped` by (entry, line)); `Z` forgets the flips. Insets get one `Item::Diff(file, line, k)` per row (`Open::diff_width`, `Open::wraps`); `MAX_INLINE` still counts diff lines. The diff view scrolls by screen rows but keeps its position as (line, `sub` row), so a resize, reload or `z` keeps the line in place; the position indicator counts diff lines. Cut lines pan with `←`/`→`.
- **Diff view line cursor (2026-12-21):** the body has a cursor (`DiffView::cur`, whole line highlighted, all its rows): `j`/`k` move it and scroll just enough to show it, PgUp/PgDn/Ctrl-d/u scroll and take it along (at the top/bottom it goes to the first/last line), the wheel scrolls and keeps it on screen. Enter on an inset diff line opens the view with the cursor on that exact line, placed a third down the page at the first render (`DiffView::place`, it needs the page height). Before, the view opened scrolled 3 lines above it with nothing marking the line.
- **Mouse drag copies text (2026-12-21, character-exact 2026-12-22):** canopy captures the mouse, so terminal selection needs Shift and would copy lanes and broken wrapped rows. A drag in the diff body or the graph selects text like a terminal, from the press point to the pointer, both included (`ui/select.rs`: `Selection` of `Point {key, col}`, key = (graph line, 0) or (diff line, wrapped row); `DiffView::selection`, `App::graph_selection`; scrolls a row when past the edge, `select::END` = to the row's end), and copies exactly that on release (`App::copy_text`). Each row is its text as drawn minus a prefix that is never selected (`RowText::x0`: graph lanes, the inset diff indent, a wrapped row's blank +/- column; `render::graph_row_text`, `DiffView::row_text`), and rows of one wrapped diff line join without a newline, so diff text is raw. Graph lines lose trailing padding (author column alignment). The user first got whole lines (a commit as `sha7 subject` etc.) and asked for just what's selected. The selection stays highlighted (`SELECTION`, color 24) until the next key or click. A click on the selected graph line now toggles it on release (`Drag::toggle`), so a drag starting there doesn't toggle it.
- **Startup focus:** the graph, on its first line (was the worktree list).
- **Diff vs base (`b`):** `diff::Target::Branch { path, base }` resolves `merge-base <base> HEAD` at
  load time (so it never goes stale) and shows `diff-index -p <merge base>` + untracked, like the
  worktree diff. Copy (`yd`) gives the same as a patch.
- **Git TUI (`t`):** `--git-tui` / `CANOPY_GIT_TUI`, else the first of lazygit, gitui, tig on PATH,
  opened exactly like a shell (herdr split, tmux split with the command, or the inset running
  `$SHELL -c 'exec <cmd>'`), so its pane closes when the TUI exits. `t`, not `g` (taken by top/bottom).
- **Refresh:** every poll tick re-runs `worktree list` + `for-each-ref` (cheap) and all statuses; the
  refs fingerprint gates the log/graph reload, so polling alone covers repos where fs events don't fire.
  fs events only reduce latency. Startup publishes three snapshots: worktree list, + statuses, + graph.
  A worktree whose HEAD or branch moved in a refs reload gets a fresh status right away
  (`Worker::moved`): a commit from another machine sharing the filesystem sends no index event
  here, and the stale (pre-commit, dirty) status would otherwise last until the 10-min fallback,
  hiding `⌫` meanwhile.
- **Repo-wide git commands run with `-C <common dir>`**, which works for bare and non-bare repos alike.
- **Worktree diff uses `git diff-index -p --stat -M HEAD`, not `git diff HEAD`.** Verified on git 2.43:
  porcelain `git diff` refreshes and rewrites the index (taking `index.lock`) when it sees stat-dirty
  files, even with `--no-optional-locks`. The plumbing never writes. Untracked files are listed via
  `ls-files --others --exclude-standard` and read from disk directly (first 50, 256 KiB / 500 lines each).
  Unborn HEAD diffs against the empty tree (`hash-object -t tree --stdin`, nothing written).
- **Diff view is per file:** `diff::load` returns a `DiffDoc` (overview = everything before the first
  `diff --git`, i.e. commit header/message/stat or the worktree stat + untracked list; then one
  `FileDiff` per file with path, status letter, +/- counts). Untracked files are appended as `?` entries.
  The view (`ui/diff_view.rs`) has a file-list pane and a body pane; it opens on the first file.
- **Enter on a clean worktree** shows its HEAD commit (there's no worktree diff to show).
- **Layout:** stacked by default (graph on top, worktrees below, both full width), so worktree rows can
  show last-edit time, HEAD commit and path, and the graph gets room for long subjects and an author
  column (≥ 100 cols). `v` / `--layout side` switches to side-by-side; narrow terminals (< 72 cols)
  always stack. The worktree panel takes the height it needs, up to half the screen. Paths are shown
  relative to the worktrees' common parent directory.
- **Insets (expand in place), graph only:** the graph is a flat list of visual lines (`ui/inset.rs`):
  base rows plus, for open rows, the subject's wrapped continuation lines (starting at the message
  body's column; the subject is not truncated while open), the message body wrapped to the panel width, one line per
  file, and for open files their diff
  from the first hunk (max 200 lines, then "… n more"). The cursor moves over every visual line
  (magit-style). Space, or a click on the line already selected in the focused panel, toggles a row
  or file (a first click only focuses/selects); Space/← inside a diff folds the enclosing section;
  Enter/double-click opens the full view at that file/line (a double-click undoes its first click's
  toggle); Esc folds the row under the cursor (or everything). Wrapping is recomputed when the graph
  width changes (`App::set_wrap_width`, called from render). The worktree panel doesn't expand
  (decided after trying it: the graph's `◌` rows cover it with more room); instead Space/→/←/Esc
  in the worktree list move the graph cursor to that worktree's row and act there. Expansion is keyed by row
  identity (commit sha / worktree path); docs are
  cached per target (commit docs forever, capped; worktree docs keyed by status + last-edit stamp,
  reloaded while shown, dropped otherwise). Graph insets keep drawing the lanes passing by
  (`Row::below`). The cursor is relocated by line identity when refreshes change lines above it.
- **Last edited** = newest mtime among the paths `git status` reports as changed (first 256), so an
  agent still writing to an already-modified file shows up, and open worktree diffs reload on it.
- **Worktree rows show HEAD sha + age, not the subject** (the graph has it). HEAD commit times come
  from one `git log --no-walk=unsorted` over the HEAD shas, cached by sha.
- **Arg parsing is hand-rolled** (no clap) to keep dependencies to ratatui, notify, anyhow, unicode-width
  (plus libc and vt100 for the inset shell, serde and serde_json for the remote wire).
  ratatui is used with default features off (`crossterm`, `layout-cache`) and its crossterm re-export.
- **Static binary:** the default glibc build links libc dynamically; `--target x86_64-unknown-linux-musl`
  gives a fully static ~1.2 MB binary (no C deps, works out of the box with rustup's musl target).
- **Perf baseline** (`scripts/mkbigrepo.sh`, 20k commits, 16 worktrees, no commit-graph, WSL2): worktree
  list ~25 ms, all statuses ~35 ms, graph ~100 ms after start, change sizes + overlaps (136 pairs)
  ~350 ms after the graph (`cargo run --release --example startup`).
- **Testing caveat:** each watching test makes its own hub, i.e. one inotify instance; on a node where the user's other processes already hold most of `fs.inotify.max_user_instances` (128 on gh-b-001, ~120 in use) parallel watch tests time out waiting for "watched". Run `cargo test -- --test-threads=2` there. On 2026-10-16 all 128 were taken on gh-b-001 by leftover `dbus-daemon --session` + `gnome-keyring-daemon --components=secrets` pairs (orphans, nothing connected; they appear when the Claude Code agents there start and then every ~30 min, apparently a keyring lookup autolaunching a session bus on a node that has none; the user is fixing it), so the watch tests failed even serially; the full suite passed on the x86 sporc debug node instead (`sbatch --wait -M sporc -p debug -A flowlab -q qos_tier3 --export=NONE` with `~/sw/x86_64` cargo, the working tree copied to node `/tmp` without `target`). Every Slurm job needs `-A flowlab` (or `SLURM_ACCOUNT`/`SBATCH_ACCOUNT`): the user's default account `rc-default` allows no jobs (MaxJobs/MaxSubmit 0), which reads as `AssocMaxSubmitJobLimit`.
- **Many repositories in the list (folding):** header rows fold (`App::folded`, keyed by `Key::Repo`; `▸`/`▾`) and summarize their repo whether folded or not: agents per state in the rows' glyphs/colors (`repo_agents_in_state`), `✎` dirty, `⌫` cleanable. `App::decide_fold` folds a repository once, when its statuses and (with herdr on) its herdr view are in, if nothing is busy (changes, an operation, an agent working or blocked; `done` doesn't count, it shows in the header) and the cursor isn't on one of its worktree rows; after that only the user folds (`fold_decided`), so rows never move by themselves (a later blocked agent shows as `◆1` on the folded header and in the footer's `n` hint). Not saved across runs. `n` (`next_attention`): next worktree in list order whose agent is blocked, else done, unfolding its repo. `f` (`active_only`): only `App::is_active` worktrees (changes, op, agent working/blocked/done, status not loaded), repos with none hidden. Space/Enter/←/→ on a header and a click on a selected header fold (`toggle_at` on the worktree panel only toggles headers). Tabs (all + one per repo) were considered again: a per-repo tab is "fold every other repo", so a solo key on top of folding would give it if needed; the first tabs rejection (no better than two canopies in herdr panes) applied to tabs without an all-repos view.
- **Testing:** integration tests build a fresh fixture under `std::env::temp_dir()` per test
  (`tests/common`), never inside the repo. The TUI was exercised by driving it in a private tmux server
  (`tmux -L <name>`), including injected SGR mouse sequences.
