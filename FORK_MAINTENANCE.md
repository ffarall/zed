# Maintaining the fork

How the fork is kept up to date with upstream, tested, and released. `FORK.md` describes what the fork changes. An agent that syncs the fork each week follows this document, together with `AGENTS.md`.

## Weekly upstream sync

1. Fetch upstream (`https://github.com/zed-industries/zed`, remote `upstream`). If `main` already contains `upstream/main`, stop: there is nothing to sync.
2. Create a branch named `sync-upstream-<YYYY-MM-DD>` from `origin/main` and run `git merge upstream/main`. Always merge, never rebase or squash, so the fork keeps upstream's history.
3. Resolve conflicts. "Upstream files the fork changes" in `FORK.md` lists where they happen and what the fork changed there.
   - When upstream rewrote code the fork changed, port the fork's behaviour onto upstream's new code rather than restoring the old code.
   - When upstream adopted or replaced a fork feature, keep upstream's version, and remove or rewrite the feature's entries in `FORK.md` and `README.md`.
4. Update the upstream commit and date that `FORK.md` says the fork is based on.
5. Run the checks. On macOS, add `--features gpui_platform/runtime_shaders` to the `zed` tests unless Xcode's Metal toolchain is installed.
   - `cargo test -p github_pull_requests -p git_ui -p editor -p settings -p settings_content -p zed`
   - `./script/clippy -p github_pull_requests -p git_ui`
6. Fix what fails. Changes that aren't part of resolving the merge go in separate commits on the same branch.
7. Build the fork with `cargo build --release -p zed` and run the test plan below in it.
8. Open a pull request against `main` of `ffarall/zed`. Don't merge it: the owner reviews and merges it, which publishes a release.
   - Title: `Merge upstream main up to <short upstream hash>`.
   - Body: the number of upstream commits merged, each conflict and how it was resolved, the check results, and the test plan results as a table with a screenshot for each failure.
   - If a conflict or failure couldn't be resolved, open the pull request as a draft and explain what is left.
   - End the body with:

     ```
     Release Notes:

     - Improved the fork with the latest upstream changes
     ```
9. The pull request runs the checks in "Checks on pull requests" below, which take about an hour. If one fails, fix it on the branch and say so in the description. The macOS job's log is the only place that shows errors in code that only builds on macOS.

## Test plan

These tests cover every feature in `FORK.md`. They run in a release build of the fork, against a sandbox repository on GitHub.

### Setup

- **GitHub token.** Export `GITHUB_TOKEN` before starting the fork, and the pull request features sign in with it. It needs read access to pull requests and contents in the sandbox repository, and write access for the tests that comment, resolve threads or mark files as viewed.
- **Sandbox repository.** `GITHUB_SANDBOX_REPO` names a disposable repository (for example `ffarall/zed-fork-sandbox`). If it has no open pull request titled "Fork test plan", create one:
  1. On `main`, commit `src/lib.rs`, `src/util/strings.rs` and `docs/guide.md`, each with about 40 lines.
  2. On a branch `test-plan`, change lines in all three files, add `src/util/numbers.rs`, and open the pull request.
  3. Add review comments on the pull request's lines: an unresolved thread on `src/lib.rs`, a thread on `src/util/strings.rs` with a reply that you then resolve, and a thread on `docs/guide.md`.
  4. Push another commit to `test-plan` that rewrites the lines of the `docs/guide.md` thread, so that GitHub marks it as outdated.
  5. Commit `.github/workflows/check.yml` to `test-plan`, with a job that runs on `pull_request` and succeeds, so that the pull request has a check. If the pull request already exists without checks, add this to it.
- **Project.** Clone the sandbox repository and open it in the fork: `target/release/zed <clone>`.
- **No GPU.** On a machine without a GPU, install Mesa's Vulkan drivers (`mesa-vulkan-drivers` on Ubuntu) and set `ZED_ALLOW_EMULATED_GPU=1`.
- **Cleanup.** Delete comments and replies the tests add, and restore threads and Viewed checkboxes to how they were, so the next run starts from the same state.

The command palette runs actions by name, for example "pull requests: toggle focus".

### Pull requests panel

1. Open the panel with its status bar button. It lists "Local Pull Request Branches" and "All Open", and "All Open" is collapsed.
2. Expand "All Open". It lists "Fork test plan".
3. Expand the pull request. Its files are nested in folders, and `src/util` is shown as one folder.
4. Click the header button that switches layouts. The files become a flat list, and `pull_requests.tree_view` is `false` in the settings file. Switch back.
5. Check the Viewed checkbox of `src/lib.rs`, then run "pull requests: refresh". It stays checked, and GitHub's "Files changed" page shows the file as viewed.
6. Check one file in `src/util`. The folder's checkbox is half-checked. Click the folder's checkbox: both of its files become checked. Uncheck everything.

### Diff tabs

1. Click `src/lib.rs` in the panel. A tab named `lib.rs (#<number>)` opens with an italic title, showing the whole file side by side, with change markers in the scrollbar.
2. Click `docs/guide.md`. It replaces the previous tab. Double-click it: its title is no longer italic, and clicking another file opens a second tab.
3. Click "All Changes" in the toolbar of the active file's diff. One view shows every changed file, scrolled to that file. The panel's "All Changes" entry opens the same view at the top.
4. Toggle Unified/Split. The diff switches between the unified and side-by-side layouts.
5. The unresolved thread is shown at its line on the right side. Reply to it. The reply appears inline and on GitHub.
6. Resolve the thread, then unresolve it. Both are reflected on GitHub.
7. Hover a line inside a hunk. The gutter offers "Add Comment". On a line more than three lines away from any hunk, it doesn't.
8. Start a comment and add it to a pending review. The draft is shown inline as pending. Click "Discard Pending Review".
9. Run "pull requests: go to next thread" and "pull requests: go to next file" repeatedly. They move forward and stop at the last item without wrapping.
10. In `src/lib.rs`'s diff, click the ↓ button in the toolbar repeatedly. The cursor moves to each change in turn and stops at the last one. ↑ moves back.

### Overview tab

1. Open the pull request from the panel. The Overview shows its description, timeline, checks, reviewers, assignees and labels.
2. Click the file and line above the `src/lib.rs` thread in the timeline. The file's diff opens with the cursor on the thread's line.
3. Add a comment from the Overview. It appears in the timeline and on GitHub.
4. Check out the branch from the Overview. The status bar item shows the pull request.
5. In the diff of `src/lib.rs`, type in the right side. The project's file changes and the diff updates. Undo the edit and save.
6. Open `src/lib.rs` in a regular editor. The unresolved thread is shown inline.
7. Run "pull requests: checkout default branch". The project is back on `main`.

### Comments panel

1. Open the comments panel with its status bar button. It is docked at the bottom and lists the threads of the active pull request, grouped by file, with the number of unresolved threads in the header.
2. Each thread shows whether it's resolved, its author, first line, replies and line. The `docs/guide.md` thread is marked outdated.
3. Expand the `src/util/strings.rs` thread. Its reply is listed.
4. Click the `src/lib.rs` thread. Its file's diff opens in a preview tab with the cursor on the thread's line. Double-click it: the tab is kept.
5. Click the outdated thread. `docs/guide.md` opens at the top.
6. Hover the `src/lib.rs` thread and click Reply. The diff opens with a reply editor focused.
7. Use the hover buttons to resolve and unresolve the thread, and to open it on GitHub.
8. In the filter menu, hide resolved threads, then outdated threads. They disappear from the list. Show them again.
9. Type `strings` in the filter box. Only the `src/util/strings.rs` thread is listed.
10. Click the pull request's title in the header. Its Overview opens.
11. Set `pull_requests.comments_panel.dock` to `"right"`. The panel moves to the right dock. Set `pull_requests.comments_panel.button` to `false`. Its status bar button disappears. Restore both settings.

### Git panel

1. Change two files in the project and save them, without committing. Edit them in the fork rather than from a shell, since the next step checks that a file edited before its diff opens still opens as a preview.
2. Click one of them in the git panel. Its file diff opens in a preview tab with an italic title, showing the whole file. Click the other. It replaces the preview.
3. Double-click a file. The tab is kept.
4. Type in a preview file diff. The tab is kept.
5. Open a changed file in a regular editor. The toolbar has an "Open Changes" (±) button that opens its diff in the same pane. Revert the file: the button disappears.
6. Create an untracked file and open it. The "Open Changes" button is shown.
7. Press Enter on a file in the git panel. The project diff opens with every changed file.

### Authentication

1. Run "pull requests: sign out", unset `GITHUB_TOKEN` and `GH_TOKEN`, sign out of the GitHub CLI if it's installed, and restart the fork. The pull requests panel offers to sign in.
2. Run "pull requests: sign in" with the token. The panel lists the pull requests again.

### macOS only

1. The app's Dock icon is the indigo Zed mark with a green pull request badge.
2. With the fork installed as `~/Applications/Zed.app`, "Open in Zed" in T3 Code opens projects in the fork.

## Checks on pull requests

`.github/workflows/fork_checks.yml` runs on every pull request to `main` that changes more than Markdown files:

- `tests_linux` runs the tests from step 5 of the sync, with warnings denied as in upstream's checks.
- `clippy_linux` runs clippy from step 5.
- `build_mac` builds the app and the visual test runner, which only builds on macOS, then runs the `git` and `pull_requests` visual tests. Their screenshots are uploaded as the `visual-tests` artifact of the run, to review the UI without building the fork. It runs on an Intel runner, because GitHub's free Apple silicon runners are often unavailable. Rendering the screenshots depends on the runner supporting Metal, so if that step fails, the check still passes; its log shows why.

Upstream's own checks skip themselves on the fork, so they show as skipped.

When reviewing a sync, these results replace running the checks again on another machine: read how the merge resolved its conflicts, the agent's report, the test plan's failures and the checks.

## Releases

`.github/workflows/fork_release.yml` runs on every push to `main` that changes more than Markdown files, such as merging the weekly sync:

- An Intel macOS runner builds the Apple silicon app, `Zed-aarch64.zip`, with `script/fork/bundle-mac --target aarch64-apple-darwin`, which cross-compiles it like upstream's `script/bundle-mac`. GitHub's free Apple silicon runners are often unavailable, and jobs waiting for one are cancelled after 15 minutes.
- A Linux runner builds `zed-linux-x86_64.tar.gz` with `script/bundle-linux`.
- Both are published as a GitHub release tagged `v<version>-fork.<date>.<run>` and marked as the latest.

To install or update the fork from the latest release on macOS or Linux, run:

```sh
curl -fsSL https://raw.githubusercontent.com/ffarall/zed/main/script/fork/install | sh
```

`script/fork/bundle-mac --install` builds and installs the fork from a local checkout instead. It builds for the Mac it runs on into `target/release`, unless `--target` names another architecture.

The fork is built on upstream's dev channel. On macOS, its bundle is named `Zed.app` but it's identified as "Zed Dev". It shares your settings with official Zed, but keeps its own history of projects, and it never auto-updates to an official Zed release. The fork has no Apple Developer ID, so its app is signed ad hoc, and macOS refuses to open it after a browser download. The install script downloads it without quarantining it.
