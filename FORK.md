# Differences from upstream Zed

This repository is a fork of [zed-industries/zed](https://github.com/zed-industries/zed). It adds a GitHub pull request review workflow modelled on VS Code's GitHub Pull Requests extension, and makes the git panel open diffs the same way. Everything not listed here behaves like upstream.

The fork is based on upstream `main` at [`3c13985892`](https://github.com/zed-industries/zed/commit/3c13985892fd12d6d262cc60500da974f4240baa) (2026-12-13).

## GitHub pull requests

The new `github_pull_requests` crate brings pull request reviews into Zed. It works with github.com and GitHub Enterprise repositories found in the project's git remotes.

### Pull requests panel

- Docked on the left by default, with a status bar button.
- Lists "Local Pull Request Branches" first, then one category per search query in `pull_requests.queries`.
- Expanding a pull request shows its changed files, nested in their folders or as a flat list. Folder chains with a single child are merged (for example `crates/editor`). A header button switches between the two layouts and saves the choice in `pull_requests.tree_view`.
- Every file and folder has a Viewed checkbox that is synced with GitHub. A folder's checkbox is half-checked when only some of its files are viewed, and clicking it marks or unmarks every file inside it.

### Comments panel

- Docked at the bottom by default, with a status bar button. Like VS Code's Comments panel, it lists a pull request's review threads grouped by file. Each thread shows whether it's resolved or pending, its first comment's author and first line, its number of replies and its line.
- It shows the pull request of the last active Overview or diff tab, otherwise the checked out branch's. Checking out another branch switches to its pull request, unless a pull request tab is active.
- Clicking a thread opens its file's diff in a preview tab, moved to the thread with the cursor on its line, and expands the thread if it's collapsed. Double-clicking keeps the tab open. Outdated threads have no position in the current diff, so their file opens at the top.
- Threads with replies expand to list them. Hovering a thread shows buttons to reply (which opens the thread with a reply focused), resolve or unresolve it, and open it on GitHub.
- The header shows the number of unresolved threads and opens the pull request's Overview when its title is clicked. Its filter menu hides resolved or outdated threads, and a text box filters threads by file, author or comment text.

### Overview tab

Shows a pull request's description, timeline, checks, reviewers, assignees, labels and reactions. From there you can comment, submit a review, merge (including auto-merge), close, reopen, mark a draft as ready for review, and check out its branch. Clicking the file and line above a review thread in the timeline opens that file's diff, moved to the thread.

### Diff tabs

- Clicking a changed file opens only that file's changes in a tab named like `client.rs (#42)`. It is a preview tab with an italic title, so opening another file replaces it. Double-clicking the file or starting a comment keeps the tab open.
- An "All Changes" button opens every changed file in one view, scrolled to the current file.
- Files are shown whole, side by side, with matching lines aligned. The Unified/Split toggle (or the `diff_view_style` setting) switches to the unified layout.
- When the pull request's branch is checked out, the right side shows the project's own files, so you can edit and save them from the diff, and the diff updates as you type. Otherwise it shows GitHub's version of the files, which is read-only.
- Git change markers are shown in the scrollbar.
- Review threads, pending review drafts, suggested changes, replies, and resolving or unresolving threads all happen inline. Comments on old lines are shown on the left side and the rest on the right.
- The gutter comment button (drag to select several lines) is only offered on lines GitHub accepts comments on: the diff's hunks plus three lines of context around them.
- The ↑ and ↓ buttons move to the previous and next change, like VS Code's diff editor. Review threads are navigated with the `GoToNextThread` and `GoToPreviousThread` actions.
- Change, thread and file navigation stop at the first and last item instead of wrapping around. In a single-file tab, thread navigation stays within that file, and file navigation opens the adjacent file in the panel's order.

### Other pull request features

- Review threads of the checked out branch's pull request are shown inline in regular editors (`pull_requests.show_comments_in_editors`), and new ones can be started from the gutter comment button.
- A status bar item shows the pull request for the checked out branch.
- A view to create a pull request for the checked out branch.
- Checking out pull request branches, including branches from forks.

### Authentication

The first token found is used:

1. A personal access token saved in the system keychain by `pull_requests::SignIn`.
2. The `GITHUB_TOKEN` or `GH_TOKEN` environment variable, or `GH_ENTERPRISE_TOKEN` or `GITHUB_ENTERPRISE_TOKEN` for GitHub Enterprise.
3. The GitHub CLI's token (`gh auth token`).

`pull_requests::SignOut` removes the token saved in the keychain.

### Actions

None of these have default key bindings. The command palette shows them as, for example, "pull requests: sign in".

| Action | Description |
| --- | --- |
| `pull_requests::ToggleFocus` | Toggles focus on the pull requests panel |
| `pull_requests::ToggleCommentsPanel` | Toggles focus on the comments panel |
| `pull_requests::ToggleTreeView` | Switches the changed files between the folder tree and a flat list |
| `pull_requests::OpenCurrentBranchPullRequest` | Opens the pull request for the checked out branch |
| `pull_requests::ReviewCurrentBranchPullRequest` | Opens the changes of the pull request for the checked out branch |
| `pull_requests::CreatePullRequest` | Creates a pull request for the checked out branch |
| `pull_requests::SignIn` | Signs in to GitHub with a personal access token |
| `pull_requests::SignOut` | Forgets the GitHub token saved in the keychain |
| `pull_requests::Refresh` | Reloads pull requests from GitHub |
| `pull_requests::CheckoutDefaultBranch` | Switches back to the repository's default branch |
| `pull_requests::GoToNextThread` / `GoToPreviousThread` | Moves to the next or previous review thread |
| `pull_requests::GoToNextChange` / `GoToPreviousChange` | Moves to the next or previous change, like the diff tab's ↓ and ↑ buttons |
| `pull_requests::GoToNextFile` / `GoToPreviousFile` | Moves to the next or previous changed file |

## Git panel and file diffs

- Clicking a changed file in the git panel opens that file's diff in a preview tab: the whole file, side by side (following `diff_view_style`), with change markers in the scrollbar. Clicking another file replaces the preview. Double-clicking, or editing inside the diff, keeps the tab open.
- As a result, `git_panel.entry_primary_click_action` defaults to `file_diff` instead of `project_diff`. Setting it back to `project_diff` restores upstream's behaviour, and Enter still opens the project diff with every changed file.
- Preview file diff tabs show their title in italics, like other preview tabs.
- Editors of files with uncommitted changes, including untracked files, show an "Open Changes" (±) button in their toolbar. It opens the file's diff against HEAD in the editor's own pane, or switches to that diff if it is already open. The button appears and disappears as the file's git status changes.

## Settings

| Setting | Default | Description |
| --- | --- | --- |
| `pull_requests.button` | `true` | Whether to show the pull requests panel button in the status bar |
| `pull_requests.dock` | `"left"` | Where to dock the pull requests panel (`left` or `right`) |
| `pull_requests.default_width` | `320` | Default width of the pull requests panel in pixels |
| `pull_requests.show_comments_in_editors` | `true` | Whether to show the checked out pull request's review threads in editors |
| `pull_requests.tree_view` | `true` | Whether to show changed files nested in their folders rather than as a flat list |
| `pull_requests.queries` | See below | The categories listed in the pull requests panel |
| `pull_requests.comments_panel.button` | `true` | Whether to show the comments panel button in the status bar |
| `pull_requests.comments_panel.dock` | `"bottom"` | Where to dock the comments panel (`left`, `bottom` or `right`) |
| `git_panel.entry_primary_click_action` | `"file_diff"` (upstream: `"project_diff"`) | What clicking a changed file in the git panel does |

Queries use GitHub's search syntax and are limited to the selected repository. `${user}` is replaced with your GitHub username. By default there is one category, "All Open", which is collapsed because listing every open pull request can be slow. For example, to also list the pull requests waiting for your review and the ones you created:

```json
"queries": [
  { "label": "Waiting For My Review", "query": "is:open review-requested:${user}" },
  { "label": "Created By Me", "query": "is:open author:${user}" },
  { "label": "All Open", "query": "is:open" }
]
```

Importing VS Code settings also imports `githubPullRequests.queries`. The `pull_requests` settings aren't in the settings editor yet, so they have to be set in `settings.json`.

## APIs for other crates

- `Editor::set_diff_review_handler` sends clicks on the gutter comment button to a custom handler instead of the built-in review overlay. While a handler is set, the button is shown regardless of the diff review feature flag and AI settings, and its tooltip reads "Add Comment".
- `Editor::set_diff_review_row_filter` limits which rows offer the gutter comment button.
- `git_ui::has_uncommitted_changes` and `git_ui::open_uncommitted_changes` back the "Open Changes" button.

## App icon

- Dev builds use their own icon, a Zed mark on an indigo grid with a green pull request badge, so they're easy to tell apart from the official app.
- When the `zed` binary runs outside an app bundle (for example `cargo run` or `target/release/zed`), it sets its release channel's icon at startup through AppKit, so the macOS Dock no longer shows a generic executable icon.

## Releases and installing

- Every push to `main` that changes more than Markdown files builds the fork for macOS (Apple silicon, cross-compiled on an Intel runner) and Linux (x86_64) and publishes them as a GitHub release (`.github/workflows/fork_release.yml`).
- `curl -fsSL https://raw.githubusercontent.com/ffarall/zed/main/script/fork/install | sh` installs or updates the fork from the latest release: on macOS as `~/Applications/Zed.app`, on Linux in `~/.local`. Tools that look for `Zed.app`, like T3 Code's "Open in Zed", find it before an official Zed in `/Applications`.
- `script/fork/bundle-mac --install` builds and installs the macOS app from a local checkout, reusing the cache of `cargo build --release -p zed --features gpui_platform/runtime_shaders`. `--target aarch64-apple-darwin` or `--target x86_64-apple-darwin` cross-compiles it instead, into `target/<target>/release`.
- Releases are built on the dev channel, so the app is identified as "Zed Dev", keeps its own history of projects and never auto-updates to an official release. They aren't signed with an Apple Developer ID, so macOS refuses to open them after a browser download.
- `FORK_MAINTENANCE.md` describes the weekly upstream sync, the manual test plan run after it, and the releases.

## Development

- `cargo test -p github_pull_requests` runs against an in-memory fake of the GitHub APIs (`crates/github_pull_requests/src/fake_github.rs`) backed by a real git repository. Live tests against github.com are marked `#[ignore]`. The write test needs a throwaway repository in `GITHUB_SANDBOX_REPO`.
- The visual test runner (`cargo run -p zed --bin zed-visual-test-runner --features visual-tests`) has new scenarios, selected with `VISUAL_TEST_ONLY`:
  - `pull_requests` renders the pull request UI against the fake GitHub.
  - `pull_requests_live` renders a real pull request (set with `VISUAL_TEST_PULL_REQUEST`) using the GitHub API, read-only.
  - `git` renders the git panel's file tree and a file's diff.
- Pull requests to `main` run `.github/workflows/fork_checks.yml`, since upstream's checks skip themselves outside zed-industries. On Linux it runs the tests and clippy of the crates the fork changes. On macOS it builds the app and the visual test runner and uploads the `git` and `pull_requests` screenshots.

## Upstream files the fork changes

These are the places where merges from upstream can conflict. The `crates/github_pull_requests` crate, `script/fork/`, `.github/workflows/fork_release.yml`, `.github/workflows/fork_checks.yml` and `FORK_MAINTENANCE.md` are new and only exist in the fork.

| Files | Change |
| --- | --- |
| `README.md`, `AGENTS.md`, `FORK.md` | Fork notice, this document, and the rule to keep them up to date |
| `Cargo.toml`, `Cargo.lock`, `crates/zed/Cargo.toml` | The `github_pull_requests` crate, and the `objc2` and `objc2-app-kit` dependencies that set the app icon on macOS |
| `assets/settings/default.json`, `crates/settings_content/src/settings_content.rs`, `docs/src/reference/all-settings.md` | `pull_requests` settings and the new `entry_primary_click_action` default |
| `crates/settings/src/vscode_import.rs` | Importing `githubPullRequests.queries` |
| `crates/editor/src/config.rs`, `editor.rs`, `element.rs`, `element/mouse.rs`, `git.rs` | Diff review handler and row filter |
| `crates/git_ui/src/git_panel.rs`, `git_ui.rs`, `solo_diff_view.rs` | File diff preview tabs and the "Open Changes" button |
| `crates/zed/src/main.rs`, `crates/zed/src/zed.rs` | Registering the pull requests and comments panels and the status item, and setting the app icon |
| `crates/zed/src/zed/quick_action_bar.rs` | The "Open Changes" button |
| `crates/zed/src/visual_test_runner.rs` | Pull request and git visual test scenarios |
| `crates/zed/resources/app-icon-dev.png`, `app-icon-dev@2x.png` | Dev app icon |
