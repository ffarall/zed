use std::{path::Path, sync::Arc, time::Duration};

use credentials_provider::test_support::FakeCredentialsProvider;
use gpui::{
    AppContext as _, BorrowAppContext as _, Entity, Focusable as _, TestAppContext,
    VisualTestContext,
};
use multi_buffer::{MultiBufferRow, ToPoint as _};
use pretty_assertions::assert_eq;
use project::{FakeFs, Project};
use serde_json::json;
use settings::{DiffViewStyle, PullRequestQueryContent, SettingsStore};
use util::path;
use workspace::{Item as _, MultiWorkspace, Workspace, item::SaveOptions};

use crate::{
    api::{DiffSide, PullRequestState, RepositoryName, ReviewDecision, ReviewEvent, ViewedState},
    comments_panel::PullRequestCommentsPanel,
    diff_view::{EditorSide, PullRequestDiff, commentable_rows_for},
    fake_github::{
        CLIENT_BASE, CLIENT_HEAD, FakeGithub, FakeThread, RETRY_HEAD, review_comment, sample_github,
    },
    overview::PullRequestOverview,
    panel::PullRequestsPanel,
    store::{PullRequestStore, parse_github_remote_url},
};

fn init_test(github: &FakeGithub, cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        let credentials = Arc::new(FakeCredentialsProvider::default());
        credentials.state.lock().keys.insert(
            "https://github.com/zed-github-pull-requests".into(),
            b"test-token".to_vec(),
        );
        crate::init_with(github.http_client(), credentials, cx);
    });
}

async fn open_workspace<'a>(
    branch: &str,
    cx: &'a mut TestAppContext,
) -> (Entity<Workspace>, &'a mut VisualTestContext) {
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/project"),
        json!({ ".git": {}, "src": { "client.rs": CLIENT_HEAD, "retry.rs": RETRY_HEAD } }),
    )
    .await;
    let dot_git = Path::new(path!("/project/.git"));
    fs.set_remote_for_repo(dot_git, "origin", "git@github.com:zed-industries/zed.git");
    fs.set_branch_name(dot_git, Some(branch));
    let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
    cx.run_until_parked();
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());
    cx.run_until_parked();
    (workspace, cx)
}

fn set_diff_view_style(style: DiffViewStyle, cx: &mut gpui::App) {
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.editor.diff_view_style = Some(style);
        });
    });
}

fn open_diff(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<PullRequestDiff> {
    let store = store(workspace, cx);
    workspace.update_in(cx, |workspace, window, cx| {
        PullRequestDiff::open(
            workspace,
            store,
            RepositoryName::new("zed-industries", "zed"),
            42,
            None,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<PullRequestDiff>(cx)
            .expect("the diff should be open")
    })
}

fn set_tree_view(tree_view: bool, cx: &mut gpui::App) {
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.pull_requests.get_or_insert_default().tree_view = Some(tree_view);
        });
    });
}

fn active_diff(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Entity<PullRequestDiff> {
    workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<PullRequestDiff>(cx)
            .expect("a diff should be active")
    })
}

fn open_file_diff(
    workspace: &Entity<Workspace>,
    path: &str,
    allow_preview: bool,
    cx: &mut VisualTestContext,
) -> Entity<PullRequestDiff> {
    let store = store(workspace, cx);
    workspace.update_in(cx, |workspace, window, cx| {
        PullRequestDiff::open_file(
            workspace,
            store,
            RepositoryName::new("zed-industries", "zed"),
            42,
            path.to_string().into(),
            allow_preview,
            None,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    active_diff(workspace, cx)
}

/// The titles of the active pane's tabs and whether each one is a preview tab.
fn tabs(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<(String, bool)> {
    workspace.read_with(cx, |workspace, cx| {
        let pane = workspace.active_pane().read(cx);
        pane.items()
            .map(|item| {
                (
                    item.tab_content_text(0, cx).to_string(),
                    pane.is_active_preview_item(item.item_id()),
                )
            })
            .collect()
    })
}

fn cursor_row(diff: &Entity<PullRequestDiff>, cx: &mut VisualTestContext) -> u32 {
    diff.read_with(cx, |diff, cx| {
        let editor = diff.rhs_editor(cx);
        let editor = editor.read(cx);
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        editor
            .selections
            .newest_anchor()
            .head()
            .to_point(&snapshot)
            .row
    })
}

fn store(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<PullRequestStore> {
    let store = workspace.update(cx, |workspace, cx| {
        PullRequestStore::for_project(workspace.project(), cx).expect("store should exist")
    });
    cx.run_until_parked();
    store
}

#[gpui::test]
async fn test_panel_lists_pull_requests(cx: &mut TestAppContext) {
    let github = sample_github();
    init_test(&github, cx);
    let (workspace, cx) = open_workspace("retry-logic", cx).await;

    let panel = workspace.update_in(cx, |workspace, window, cx| {
        let project = workspace.project().clone();
        let handle = cx.entity().downgrade();
        cx.new(|cx| PullRequestsPanel::new(handle, project, window, cx))
    });
    cx.run_until_parked();

    let categories = |panel: &Entity<PullRequestsPanel>, cx: &mut VisualTestContext| {
        panel.read_with(cx, |panel, _| {
            panel
                .categories
                .iter()
                .map(|category| {
                    (
                        category.title.to_string(),
                        category
                            .items()
                            .iter()
                            .map(|pull_request| pull_request.number)
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        })
    };

    assert_eq!(
        categories(&panel, cx),
        vec![
            ("Local Pull Request Branches".to_string(), vec![42]),
            ("All Open".to_string(), vec![]),
        ]
    );

    panel.update(cx, |panel, cx| panel.toggle_category(1, cx));
    cx.run_until_parked();
    assert_eq!(categories(&panel, cx)[1].1, vec![42, 43]);

    cx.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.pull_requests.get_or_insert_default().queries = Some(vec![
                    PullRequestQueryContent {
                        label: "Waiting For My Review".into(),
                        query: "is:open review-requested:${user}".into(),
                    },
                    PullRequestQueryContent {
                        label: "Assigned To Me".into(),
                        query: "is:open assignee:${user}".into(),
                    },
                    PullRequestQueryContent {
                        label: "Created By Me".into(),
                        query: "is:open author:${user}".into(),
                    },
                ]);
            });
        });
    });
    cx.run_until_parked();
    assert_eq!(
        categories(&panel, cx),
        vec![
            ("Local Pull Request Branches".to_string(), vec![42]),
            ("Waiting For My Review".to_string(), vec![42]),
            ("Assigned To Me".to_string(), vec![]),
            ("Created By Me".to_string(), vec![43]),
        ]
    );

    let store = store(&workspace, cx);
    store.read_with(cx, |store, _| {
        let current = store
            .current_branch_pull_request()
            .expect("the checked out branch has a pull request");
        assert_eq!(current.number, 42);
        assert_eq!(
            store.context().map(|context| context.selected.clone()),
            Some(RepositoryName::new("zed-industries", "zed"))
        );
    });

    panel.update_in(cx, |panel, window, cx| {
        panel
            .search_editor
            .update(cx, |editor, cx| editor.set_text("typo", window, cx));
        panel.submit_search(window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        categories(&panel, cx)[0],
        ("Search: typo".to_string(), vec![43])
    );

    panel.update_in(cx, |panel, window, cx| {
        panel
            .search_editor
            .update(cx, |editor, cx| editor.set_text("#43", window, cx));
        panel.submit_search(window, cx);
    });
    cx.run_until_parked();
    let active_number = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<PullRequestOverview>(cx)
            .map(|overview| overview.read(cx).pull_request().read(cx).number())
    });
    assert_eq!(active_number, Some(43));
}

#[gpui::test]
async fn test_overview_comment_and_review(cx: &mut TestAppContext) {
    let github = sample_github();
    init_test(&github, cx);
    let (workspace, cx) = open_workspace("main", cx).await;
    let store = store(&workspace, cx);

    workspace.update_in(cx, |workspace, window, cx| {
        PullRequestOverview::open(
            workspace,
            store.clone(),
            RepositoryName::new("zed-industries", "zed"),
            42,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let overview = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<PullRequestOverview>(cx)
            .expect("the overview should be open")
    });

    overview.read_with(cx, |overview, cx| {
        let pull_request = overview.pull_request().read(cx);
        let details = pull_request
            .details()
            .unwrap_or_else(|| panic!("details should load: {:?}", pull_request.error()));
        assert_eq!(details.title.as_ref(), "Add retry logic to the HTTP client");
        assert_eq!(details.review_threads.len(), 3);
        assert_eq!(details.checks.len(), 2);
        assert_eq!(details.review_requests.len(), 1);
        assert!(!details.viewer_did_author);
    });

    // Clicking "Files Changed" runs while the overview is being updated.
    overview.update_in(cx, |overview, window, cx| overview.open_changes(window, cx));
    cx.run_until_parked();
    let active_diff = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<PullRequestDiff>(cx)
            .map(|diff| diff.read(cx).pull_request().read(cx).number())
    });
    assert_eq!(active_diff, Some(42));
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&overview, true, true, window, cx);
    });

    overview.update_in(cx, |overview, window, cx| {
        overview.composer.update(cx, |editor, cx| {
            editor.set_text("Looks good overall.", window, cx)
        });
        overview.submit_comment(window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        github.state().pull_requests[0]
            .comments
            .last()
            .map(|comment| (comment.author.clone(), comment.body.clone())),
        Some(("reviewer".to_string(), "Looks good overall.".to_string()))
    );
    overview.read_with(cx, |overview, cx| {
        assert!(overview.composer.read(cx).text(cx).is_empty());
    });

    overview.update_in(cx, |overview, window, cx| {
        overview.submit_review(ReviewEvent::Approve, window, cx);
    });
    cx.run_until_parked();
    overview.read_with(cx, |overview, cx| {
        let details = overview.pull_request().read(cx).details().unwrap();
        assert_eq!(details.review_decision, Some(ReviewDecision::Approved));
    });

    let pull_request = overview.read_with(cx, |overview, _| overview.pull_request().clone());
    pull_request
        .update(cx, |pull_request, cx| {
            pull_request.merge(crate::api::MergeMethod::Squash, None, None, false, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    pull_request.read_with(cx, |pull_request, _| {
        assert_eq!(
            pull_request.details().map(|details| details.state),
            Some(PullRequestState::Merged)
        );
    });
    assert!(
        github
            .mutation_names()
            .contains(&"mergePullRequest".to_string())
    );
}

#[gpui::test]
async fn test_diff_view_change_navigation(cx: &mut TestAppContext) {
    let github = sample_github();
    init_test(&github, cx);
    let (workspace, cx) = open_workspace("main", cx).await;
    let diff = open_diff(&workspace, cx);

    let change_rows = diff.read_with(cx, |diff, cx| {
        let snapshot = diff.rhs_editor(cx).read(cx).buffer().read(cx).snapshot(cx);
        let mut rows: Vec<u32> = snapshot
            .diff_hunks_in_range(multi_buffer::MultiBufferPoint::zero()..snapshot.max_point())
            .map(|hunk| hunk.row_range.start.0)
            .collect();
        rows.dedup();
        rows
    });
    assert_eq!(cursor_row(&diff, cx), 0);
    // A change starting on the cursor's row is already shown, so the first move skips it.
    let rows_below_cursor: Vec<u32> = change_rows.iter().copied().filter(|row| *row > 0).collect();
    assert!(
        rows_below_cursor.len() > 2,
        "the sample pull request has several changes: {change_rows:?}"
    );

    for expected in &rows_below_cursor {
        diff.update_in(cx, |diff, window, cx| diff.go_to_change(true, window, cx));
        assert_eq!(cursor_row(&diff, cx), *expected);
    }
    // Like thread and file navigation, it stops at the last change instead of wrapping around.
    diff.update_in(cx, |diff, window, cx| diff.go_to_change(true, window, cx));
    assert_eq!(cursor_row(&diff, cx), change_rows[change_rows.len() - 1]);
    diff.update_in(cx, |diff, window, cx| diff.go_to_change(false, window, cx));
    assert_eq!(cursor_row(&diff, cx), change_rows[change_rows.len() - 2]);

    // From the left side of the split view, navigation continues from the aligned row.
    let lhs_editor = diff
        .read_with(cx, |diff, cx| diff.lhs_editor(cx))
        .expect("the diff is split by default");
    lhs_editor.update_in(cx, |editor, window, cx| {
        window.focus(&editor.focus_handle(cx), cx);
        editor.change_selections(Default::default(), window, cx, |selections| {
            selections.select_ranges([multi_buffer::MultiBufferPoint::zero()
                ..multi_buffer::MultiBufferPoint::zero()])
        });
    });
    diff.update_in(cx, |diff, window, cx| diff.go_to_change(true, window, cx));
    assert_eq!(cursor_row(&diff, cx), rows_below_cursor[0]);
}

#[gpui::test]
async fn test_diff_view_review_flow(cx: &mut TestAppContext) {
    let github = sample_github();
    init_test(&github, cx);
    cx.update(|cx| set_diff_view_style(DiffViewStyle::Unified, cx));
    let (workspace, cx) = open_workspace("main", cx).await;
    let diff = open_diff(&workspace, cx);

    let (client_buffer, file_paths) = diff.read_with(cx, |diff, cx| {
        let paths: Vec<String> = diff
            .files
            .iter()
            .map(|loaded| loaded.file.path.to_string())
            .collect();
        let buffer = diff
            .files
            .iter()
            .find(|loaded| loaded.file.path.as_ref() == "src/client.rs")
            .map(|loaded| loaded.buffer.read(cx).remote_id())
            .expect("client.rs should be loaded");
        (buffer, paths)
    });
    assert_eq!(
        file_paths,
        vec!["src/client.rs", "src/retry.rs", "docs/legacy.md"]
    );

    let text = diff.read_with(cx, |diff, cx| {
        diff.rhs_editor(cx)
            .read(cx)
            .buffer()
            .read(cx)
            .snapshot(cx)
            .text()
    });
    assert!(text.contains("retry: RetryPolicy::default(),"));
    assert!(
        text.contains("timeout: Duration::from_secs(30),"),
        "deleted lines are shown in the unified diff"
    );

    // Each thread is attached below the row it refers to, including the
    // thread on a deleted line.
    diff.read_with(cx, |diff, cx| {
        let row_map = diff.row_map(EditorSide::Rhs, cx);
        let mut threads: Vec<_> = diff.thread_blocks.keys().map(|id| id.to_string()).collect();
        threads.sort();
        assert_eq!(threads, vec!["PRRT_left", "PRRT_resolved", "PRRT_timeout"]);
        let left_row = row_map.left.get(&(client_buffer, 9)).copied();
        assert!(left_row.is_some(), "base line 10 is a deleted row");
        let snapshot = diff.rhs_editor(cx).read(cx).buffer().read(cx).snapshot(cx);
        let line_text = |row: u32| {
            snapshot
                .text_for_range(
                    multi_buffer::MultiBufferPoint::new(row, 0)
                        ..multi_buffer::MultiBufferPoint::new(
                            row,
                            snapshot.line_len(MultiBufferRow(row)),
                        ),
                )
                .collect::<String>()
        };
        assert_eq!(
            line_text(left_row.unwrap()).trim(),
            "timeout: Duration::from_secs(30),"
        );
        let right_row = row_map.right.get(&(client_buffer, 12)).copied().unwrap();
        assert_eq!(
            line_text(right_row).trim(),
            "timeout: Duration::from_secs(10),"
        );
    });

    // Thread navigation moves the cursor to each thread's row in order.
    let thread_rows = diff.read_with(cx, |diff, _| {
        let mut rows: Vec<u32> = diff.thread_blocks.values().map(|block| block.row).collect();
        rows.sort_unstable();
        rows
    });
    for expected in &thread_rows {
        diff.update_in(cx, |diff, window, cx| diff.go_to_thread(true, window, cx));
        assert_eq!(cursor_row(&diff, cx), *expected);
    }
    // Like VS Code, navigation stops at the last thread instead of wrapping around.
    diff.update_in(cx, |diff, window, cx| diff.go_to_thread(true, window, cx));
    assert_eq!(cursor_row(&diff, cx), thread_rows[thread_rows.len() - 1]);
    diff.update_in(cx, |diff, window, cx| diff.go_to_thread(false, window, cx));
    assert_eq!(cursor_row(&diff, cx), thread_rows[thread_rows.len() - 2]);

    // File navigation moves to the first row of the next or previous file, in the order the
    // files are displayed, and stops at the first and last files.
    let file_starts = diff.read_with(cx, |diff, cx| {
        let row_map = diff.row_map(EditorSide::Rhs, cx);
        let mut starts: Vec<u32> = diff
            .files
            .iter()
            .filter_map(|loaded| {
                let buffer_id = loaded.buffer.read(cx).remote_id();
                row_map
                    .by_row
                    .iter()
                    .filter(|(_, (id, _, _))| *id == buffer_id)
                    .map(|(row, _)| *row)
                    .min()
            })
            .collect();
        starts.sort_unstable();
        starts
    });
    assert_eq!(file_starts.len(), 3);
    for expected in [
        file_starts[2],
        file_starts[2],
        file_starts[1],
        file_starts[0],
    ] {
        let forward = expected == file_starts[2];
        diff.update_in(cx, |diff, window, cx| diff.go_to_file(forward, window, cx));
        assert_eq!(cursor_row(&diff, cx), expected);
    }
    diff.update_in(cx, |diff, window, cx| diff.go_to_file(false, window, cx));
    assert_eq!(cursor_row(&diff, cx), file_starts[0]);

    // Start a review with a comment on an added line.
    let start_draft = |side: DiffSide, line: u32, cx: &mut VisualTestContext| {
        diff.update_in(cx, |diff, window, cx| {
            let row_map = diff.row_map(EditorSide::Rhs, cx);
            let lookup = match side {
                DiffSide::Left => &row_map.left,
                DiffSide::Right => &row_map.right,
            };
            let row = lookup[&(client_buffer, line - 1)];
            let snapshot = diff.rhs_editor(cx).read(cx).buffer().read(cx).snapshot(cx);
            let start = snapshot.anchor_after(multi_buffer::MultiBufferPoint::new(row, 0));
            let end = snapshot.anchor_before(multi_buffer::MultiBufferPoint::new(
                row,
                snapshot.line_len(MultiBufferRow(row)),
            ));
            diff.start_draft(EditorSide::Rhs, start..end, window, cx);
            diff.drafts.last().unwrap().view.clone()
        })
    };

    let draft = start_draft(DiffSide::Right, 7, cx);
    draft.update_in(cx, |draft, window, cx| draft.insert_suggestion(window, cx));
    draft.read_with(cx, |draft, cx| {
        assert_eq!(
            draft.editor().read(cx).text(cx),
            "```suggestion\n    retry: RetryPolicy,\n```\n"
        );
    });
    draft.update_in(cx, |draft, window, cx| {
        draft.editor().update(cx, |editor, cx| {
            editor.set_text("Should this be configurable?", window, cx)
        });
        draft.submit(true, window, cx);
    });
    cx.run_until_parked();
    {
        let state = github.state();
        let pull_request = &state.pull_requests[0];
        let pending = pull_request
            .reviews
            .iter()
            .find(|review| review.state == "PENDING")
            .expect("a pending review was started");
        let thread = pull_request
            .threads
            .iter()
            .find(|thread| thread.comments[0].review_id == pending.id)
            .expect("the comment belongs to the pending review");
        assert_eq!(
            (thread.path.as_str(), thread.line, thread.side.as_str()),
            ("src/client.rs", Some(7), "RIGHT")
        );
    }
    diff.read_with(cx, |diff, cx| {
        assert!(diff.drafts.is_empty(), "the draft closes after submitting");
        assert_eq!(diff.thread_blocks.len(), 4);
        let details = diff.pull_request().read(cx).details().unwrap();
        assert_eq!(
            details
                .pending_review
                .as_ref()
                .map(|review| review.comment_count),
            Some(1)
        );
    });

    // Comment on a deleted line; it joins the pending review.
    let draft = start_draft(DiffSide::Left, 15, cx);
    draft.update_in(cx, |draft, window, cx| {
        draft.editor().update(cx, |editor, cx| {
            editor.set_text("This call moved.", window, cx)
        });
        draft.submit(false, window, cx);
    });
    cx.run_until_parked();
    {
        let state = github.state();
        let thread = state.pull_requests[0]
            .threads
            .iter()
            .find(|thread| thread.comments[0].body == "This call moved.")
            .expect("the comment was created");
        assert_eq!((thread.line, thread.side.as_str()), (Some(15), "LEFT"));
    }

    // Reply to and resolve an existing thread.
    let thread_view = diff.read_with(cx, |diff, _| {
        diff.thread_blocks["PRRT_timeout"].view.clone()
    });
    thread_view.update_in(cx, |thread, window, cx| {
        let editor = crate::components::new_comment_editor("", window, cx);
        editor.update(cx, |editor, cx| editor.set_text("Makes sense.", window, cx));
        thread.reply_editor = Some(editor);
        thread.reply(false, window, cx);
    });
    cx.run_until_parked();
    thread_view.update_in(cx, |thread, window, cx| {
        thread.set_resolved(true, window, cx)
    });
    cx.run_until_parked();
    {
        let state = github.state();
        let thread = state.pull_requests[0]
            .threads
            .iter()
            .find(|thread| thread.id == "PRRT_timeout")
            .unwrap();
        assert!(thread.is_resolved);
        assert_eq!(thread.comments.len(), 3);
        assert_eq!(thread.comments[2].body, "Makes sense.");
    }
    thread_view.read_with(cx, |thread, _| assert!(thread.thread().is_resolved));

    // Mark a file as viewed.
    let pull_request = diff.read_with(cx, |diff, _| diff.pull_request().clone());
    pull_request
        .update(cx, |pull_request, cx| {
            pull_request.set_file_viewed("src/retry.rs".into(), true, cx)
        })
        .await
        .unwrap();
    assert!(
        github.state().pull_requests[0]
            .viewed_files
            .contains("src/retry.rs")
    );
    pull_request.read_with(cx, |pull_request, _| {
        let file = pull_request
            .files()
            .unwrap()
            .iter()
            .find(|file| file.path.as_ref() == "src/retry.rs")
            .unwrap();
        assert_eq!(file.viewed_state, ViewedState::Viewed);
    });

    // Submitting the review publishes the pending comments.
    diff.update_in(cx, |diff, window, cx| {
        diff.submit_review(ReviewEvent::RequestChanges, window, cx)
    });
    cx.run_until_parked();
    {
        let state = github.state();
        assert!(
            state.pull_requests[0]
                .reviews
                .iter()
                .all(|review| review.state != "PENDING")
        );
        assert!(
            state.pull_requests[0]
                .reviews
                .iter()
                .any(|review| review.author == "reviewer" && review.state == "CHANGES_REQUESTED")
        );
    }
    diff.read_with(cx, |diff, cx| {
        let details = diff.pull_request().read(cx).details().unwrap();
        assert!(details.pending_review.is_none());
        assert_eq!(
            details.review_decision,
            Some(ReviewDecision::ChangesRequested)
        );
        assert!(
            details
                .review_threads
                .iter()
                .flat_map(|thread| &thread.comments)
                .all(|comment| !comment.is_pending())
        );
    });

    // The gutter's add-comment button is wired to this view.
    diff.read_with(cx, |diff, cx| {
        let snapshot = diff.rhs_editor(cx).read(cx).buffer().read(cx).snapshot(cx);
        let anchor = snapshot.anchor_before(multi_buffer::MultiBufferPoint::new(0, 0));
        assert_eq!(anchor.to_point(&snapshot).row, 0);
    });
}

#[gpui::test]
async fn test_single_file_diff_view(cx: &mut TestAppContext) {
    let github = sample_github();
    init_test(&github, cx);
    cx.update(|cx| set_diff_view_style(DiffViewStyle::Unified, cx));
    let (workspace, cx) = open_workspace("main", cx).await;

    let client = open_file_diff(&workspace, "src/client.rs", true, cx);
    client.read_with(cx, |diff, _| {
        assert_eq!(
            diff.single_file().map(|path| path.to_string()),
            Some("src/client.rs".to_string())
        );
        let paths: Vec<String> = diff
            .files
            .iter()
            .map(|loaded| loaded.file.path.to_string())
            .collect();
        assert_eq!(
            paths,
            vec!["src/client.rs"],
            "only the clicked file is loaded"
        );
        assert_eq!(diff.thread_blocks.len(), 3);
    });
    assert_eq!(tabs(&workspace, cx), vec![("client.rs (#42)".into(), true)]);

    // Thread navigation stays within the file and stops at its first and last threads.
    let thread_rows = client.read_with(cx, |diff, _| {
        let mut rows: Vec<u32> = diff.thread_blocks.values().map(|block| block.row).collect();
        rows.sort_unstable();
        rows
    });
    for expected in &thread_rows {
        client.update_in(cx, |diff, window, cx| diff.go_to_thread(true, window, cx));
        assert_eq!(cursor_row(&client, cx), *expected);
    }
    client.update_in(cx, |diff, window, cx| diff.go_to_thread(true, window, cx));
    assert_eq!(cursor_row(&client, cx), thread_rows[thread_rows.len() - 1]);
    for expected in thread_rows.iter().rev().skip(1) {
        client.update_in(cx, |diff, window, cx| diff.go_to_thread(false, window, cx));
        assert_eq!(cursor_row(&client, cx), *expected);
    }
    client.update_in(cx, |diff, window, cx| diff.go_to_thread(false, window, cx));
    assert_eq!(cursor_row(&client, cx), thread_rows[0]);

    // Opening another file replaces the preview tab.
    let retry = open_file_diff(&workspace, "src/retry.rs", true, cx);
    assert_eq!(tabs(&workspace, cx), vec![("retry.rs (#42)".into(), true)]);

    // Moving between files follows the file list, which shows folders before files.
    retry.update_in(cx, |diff, window, cx| diff.go_to_file(false, window, cx));
    cx.run_until_parked();
    assert_eq!(tabs(&workspace, cx), vec![("client.rs (#42)".into(), true)]);
    active_diff(&workspace, cx)
        .update_in(cx, |diff, window, cx| diff.go_to_file(false, window, cx));
    cx.run_until_parked();
    assert_eq!(tabs(&workspace, cx), vec![("legacy.md (#42)".into(), true)]);
    active_diff(&workspace, cx)
        .update_in(cx, |diff, window, cx| diff.go_to_file(false, window, cx));
    cx.run_until_parked();
    assert_eq!(
        tabs(&workspace, cx),
        vec![("legacy.md (#42)".into(), true)],
        "navigation stops at the first file"
    );
    cx.update(|_, cx| set_tree_view(false, cx));
    active_diff(&workspace, cx)
        .update_in(cx, |diff, window, cx| diff.go_to_file(false, window, cx));
    cx.run_until_parked();
    assert_eq!(
        tabs(&workspace, cx),
        vec![("retry.rs (#42)".into(), true)],
        "the flat list keeps the pull request's order"
    );
    cx.update(|_, cx| set_tree_view(true, cx));
    active_diff(&workspace, cx)
        .update_in(cx, |diff, window, cx| diff.go_to_file(false, window, cx));
    cx.run_until_parked();
    assert_eq!(tabs(&workspace, cx), vec![("client.rs (#42)".into(), true)]);

    // Starting a comment keeps the tab open when other files are opened.
    let client = active_diff(&workspace, cx);
    client.update_in(cx, |diff, window, cx| {
        diff.start_draft_at_line("src/client.rs", DiffSide::Right, 7, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(client.read_with(cx, |diff, _| diff.drafts.len()), 1);
    assert_eq!(
        tabs(&workspace, cx),
        vec![("client.rs (#42)".into(), false)]
    );
    let retry = open_file_diff(&workspace, "src/retry.rs", true, cx);
    assert_eq!(
        tabs(&workspace, cx),
        vec![
            ("client.rs (#42)".into(), false),
            ("retry.rs (#42)".into(), true)
        ]
    );

    // Opening a file without a preview, as when double-clicking it, keeps its tab.
    let reopened = open_file_diff(&workspace, "src/retry.rs", false, cx);
    assert_eq!(reopened.entity_id(), retry.entity_id());
    assert_eq!(
        tabs(&workspace, cx),
        vec![
            ("client.rs (#42)".into(), false),
            ("retry.rs (#42)".into(), false)
        ]
    );

    // All of the changes still open in their own tab.
    retry.update_in(cx, |diff, window, cx| diff.open_all_changes(window, cx));
    cx.run_until_parked();
    assert_eq!(
        tabs(&workspace, cx),
        vec![
            ("client.rs (#42)".into(), false),
            ("retry.rs (#42)".into(), false),
            ("Changes in #42".into(), false)
        ]
    );
    active_diff(&workspace, cx).read_with(cx, |diff, _| {
        assert_eq!(diff.single_file(), None);
        assert_eq!(diff.files.len(), 3);
    });
}

#[gpui::test]
async fn test_panel_file_list(cx: &mut TestAppContext) {
    let github = sample_github();
    init_test(&github, cx);
    let (workspace, cx) = open_workspace("retry-logic", cx).await;
    let panel = workspace.update_in(cx, |workspace, window, cx| {
        let project = workspace.project().clone();
        let handle = cx.entity().downgrade();
        cx.new(|cx| PullRequestsPanel::new(handle, project, window, cx))
    });
    cx.run_until_parked();

    panel.update(cx, |panel, cx| panel.toggle_pull_request(0, 0, cx));
    cx.run_until_parked();
    let rows = |cx: &mut VisualTestContext| panel.read_with(cx, |panel, cx| panel.file_rows(cx));

    // Like VS Code, files are nested in their folders by default.
    assert_eq!(
        rows(cx),
        vec![
            "[ ] docs/",
            "  [ ] legacy.md",
            "[ ] src/",
            "  [ ] client.rs",
            "  [ ] retry.rs"
        ]
    );
    panel.update_in(cx, |panel, window, cx| {
        panel.click_file_row("[ ] src/", true, window, cx)
    });
    assert_eq!(rows(cx), vec!["[ ] docs/", "  [ ] legacy.md", "[ ] src/"]);
    panel.update_in(cx, |panel, window, cx| {
        panel.click_file_row("[ ] src/", true, window, cx)
    });
    assert_eq!(rows(cx).len(), 5);

    // The checkboxes mark files as viewed.
    panel.update_in(cx, |panel, window, cx| {
        panel.toggle_viewed_row("  [ ] retry.rs", window, cx)
    });
    cx.run_until_parked();
    assert!(
        github.state().pull_requests[0]
            .viewed_files
            .contains("src/retry.rs")
    );
    assert_eq!(rows(cx)[4], "  [x] retry.rs");
    assert_eq!(
        rows(cx)[2],
        "[-] src/",
        "a partly viewed folder is half-checked"
    );
    panel.update_in(cx, |panel, window, cx| {
        panel.toggle_viewed_row("  [x] retry.rs", window, cx)
    });
    cx.run_until_parked();
    assert!(github.state().pull_requests[0].viewed_files.is_empty());
    assert_eq!(rows(cx)[4], "  [ ] retry.rs");

    // A folder's checkbox marks every file inside it, or unmarks them once they're all viewed.
    panel.update_in(cx, |panel, window, cx| {
        panel.toggle_viewed_row("  [ ] client.rs", window, cx)
    });
    cx.run_until_parked();
    panel.update_in(cx, |panel, window, cx| {
        panel.toggle_viewed_row("[-] src/", window, cx)
    });
    cx.run_until_parked();
    assert_eq!(
        rows(cx),
        vec![
            "[ ] docs/",
            "  [ ] legacy.md",
            "[x] src/",
            "  [x] client.rs",
            "  [x] retry.rs"
        ]
    );
    {
        let state = github.state();
        let mut viewed: Vec<&str> = state.pull_requests[0]
            .viewed_files
            .iter()
            .map(String::as_str)
            .collect();
        viewed.sort_unstable();
        assert_eq!(viewed, vec!["src/client.rs", "src/retry.rs"]);
    }
    panel.update_in(cx, |panel, window, cx| {
        panel.toggle_viewed_row("[x] src/", window, cx)
    });
    cx.run_until_parked();
    assert_eq!(
        rows(cx)[2..],
        ["[ ] src/", "  [ ] client.rs", "  [ ] retry.rs"]
    );
    assert!(github.state().pull_requests[0].viewed_files.is_empty());

    // Clicking a file opens its changes in a preview tab, and double-clicking keeps it open.
    panel.update_in(cx, |panel, window, cx| {
        panel.click_file_row("  [ ] client.rs", true, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(tabs(&workspace, cx), vec![("client.rs (#42)".into(), true)]);
    panel.update_in(cx, |panel, window, cx| {
        panel.click_file_row("  [ ] retry.rs", true, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(tabs(&workspace, cx), vec![("retry.rs (#42)".into(), true)]);
    panel.update_in(cx, |panel, window, cx| {
        panel.click_file_row("  [ ] retry.rs", false, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(tabs(&workspace, cx), vec![("retry.rs (#42)".into(), false)]);

    // The flat list shows each file's path in the pull request's order.
    cx.update(|_, cx| set_tree_view(false, cx));
    cx.run_until_parked();
    assert_eq!(
        rows(cx),
        vec![
            "[ ] src/client.rs",
            "[ ] src/retry.rs",
            "[ ] docs/legacy.md"
        ]
    );

    // Files that GitHub fails to update, here because a push removed them from the pull
    // request, go back to their previous state.
    cx.update(|_, cx| set_tree_view(true, cx));
    github.state().pull_requests[0]
        .files
        .retain(|file| file.path != "src/retry.rs");
    let store = store(&workspace, cx);
    let pull_request = store
        .update(cx, |store, cx| {
            store.pull_request(RepositoryName::new("zed-industries", "zed"), 42, cx)
        })
        .expect("the pull request should be loaded");
    let task = pull_request.update(cx, |pull_request, cx| {
        pull_request.set_files_viewed(
            vec!["src/client.rs".into(), "src/retry.rs".into()],
            true,
            cx,
        )
    });
    assert_eq!(
        rows(cx)[2],
        "[x] src/",
        "the change shows before GitHub responds"
    );
    let error = task.await.expect_err("src/retry.rs is no longer changed");
    assert!(
        format!("{error:#}").starts_with("failed to mark src/retry.rs as viewed"),
        "unexpected error: {error:#}"
    );
    cx.run_until_parked();
    assert_eq!(
        rows(cx)[2..],
        ["[-] src/", "  [x] client.rs", "  [ ] retry.rs"]
    );
}

#[gpui::test]
async fn test_split_diff_view(cx: &mut TestAppContext) {
    let github = sample_github();
    init_test(&github, cx);
    cx.update(|cx| set_diff_view_style(DiffViewStyle::Split, cx));
    let (workspace, cx) = open_workspace("main", cx).await;
    let diff = open_diff(&workspace, cx);

    // Like VS Code, whole files are shown: the old version on the left and the new one on
    // the right.
    diff.read_with(cx, |diff, cx| {
        let lhs_editor = diff.lhs_editor(cx).expect("the diff should be split");
        let lhs_text = lhs_editor.read(cx).buffer().read(cx).snapshot(cx).text();
        let rhs_text = diff
            .rhs_editor(cx)
            .read(cx)
            .buffer()
            .read(cx)
            .snapshot(cx)
            .text();
        assert!(lhs_text.contains(CLIENT_BASE.trim_end()), "{lhs_text}");
        assert!(rhs_text.contains(CLIENT_HEAD.trim_end()), "{rhs_text}");
        assert!(rhs_text.contains(RETRY_HEAD.trim_end()), "{rhs_text}");
        assert!(!rhs_text.contains("Duration::from_secs(30)"));
    });

    // Threads on old lines are shown on the left, below the line they comment on.
    let assert_thread_sides = |expected_left: EditorSide, cx: &mut VisualTestContext| {
        diff.read_with(cx, |diff, cx| {
            let mut threads: Vec<_> = diff
                .thread_blocks
                .iter()
                .map(|(id, block)| (id.to_string(), block.side))
                .collect();
            threads.sort();
            assert_eq!(
                threads,
                vec![
                    ("PRRT_left".to_string(), expected_left),
                    ("PRRT_resolved".to_string(), EditorSide::Rhs),
                    ("PRRT_timeout".to_string(), EditorSide::Rhs),
                ]
            );
            let left = &diff.thread_blocks["PRRT_left"];
            let line = diff
                .row_map(left.side, cx)
                .by_row
                .get(&left.row)
                .map(|(_, side, line)| (*side, *line));
            assert_eq!(line, Some((DiffSide::Left, 9)));
        });
    };
    assert_thread_sides(EditorSide::Lhs, cx);

    // Thread navigation visits the left thread first, since its line is above the others.
    diff.update_in(cx, |diff, window, cx| diff.go_to_thread(true, window, cx));
    diff.read_with(cx, |diff, cx| {
        let lhs_editor = diff.lhs_editor(cx).unwrap();
        let lhs_editor = lhs_editor.read(cx);
        let snapshot = lhs_editor.buffer().read(cx).snapshot(cx);
        let cursor_row = lhs_editor
            .selections
            .newest_anchor()
            .head()
            .to_point(&snapshot)
            .row;
        assert_eq!(cursor_row, diff.thread_blocks["PRRT_left"].row);
    });

    // A comment started on a deleted line opens on the left.
    diff.update_in(cx, |diff, window, cx| {
        diff.start_draft_at_line("src/client.rs", DiffSide::Left, 15, window, cx)
    });
    let draft_editor = |diff: &PullRequestDiff| {
        assert_eq!(diff.drafts.len(), 1);
        diff.drafts[0].editor.entity_id()
    };
    let draft = diff.read_with(cx, |diff, cx| {
        assert_eq!(
            Some(draft_editor(diff)),
            diff.lhs_editor(cx).map(|e| e.entity_id())
        );
        diff.drafts[0].view.clone()
    });
    draft.update_in(cx, |draft, window, cx| {
        draft.editor().update(cx, |editor, cx| {
            editor.set_text("Why was this removed?", window, cx)
        });
    });

    // Switching to the unified view moves threads and drafts into the single editor,
    // keeping unsent drafts.
    cx.update(|_, cx| set_diff_view_style(DiffViewStyle::Unified, cx));
    cx.run_until_parked();
    diff.read_with(cx, |diff, cx| {
        assert!(diff.lhs_editor(cx).is_none());
        assert_eq!(draft_editor(diff), diff.rhs_editor(cx).entity_id());
        assert_eq!(diff.drafts[0].view, draft);
    });
    assert_thread_sides(EditorSide::Rhs, cx);

    cx.update(|_, cx| set_diff_view_style(DiffViewStyle::Split, cx));
    cx.run_until_parked();
    diff.read_with(cx, |diff, cx| {
        assert_eq!(
            Some(draft_editor(diff)),
            diff.lhs_editor(cx).map(|e| e.entity_id())
        );
    });
    assert_thread_sides(EditorSide::Lhs, cx);
    draft.read_with(cx, |draft, cx| {
        assert_eq!(draft.editor().read(cx).text(cx), "Why was this removed?");
    });

    draft.update_in(cx, |draft, window, cx| draft.submit(false, window, cx));
    cx.run_until_parked();
    {
        let state = github.state();
        let thread = state.pull_requests[0]
            .threads
            .iter()
            .find(|thread| thread.comments[0].body == "Why was this removed?")
            .expect("the comment was created");
        assert_eq!((thread.line, thread.side.as_str()), (Some(15), "LEFT"));
    }
    diff.read_with(cx, |diff, _| {
        assert!(diff.drafts.is_empty());
        assert_eq!(diff.thread_blocks.len(), 4);
    });
}

#[gpui::test]
async fn test_commentable_rows(cx: &mut TestAppContext) {
    let head: String = (1..=30).map(|line| format!("line {line}\n")).collect();
    let base = head.replace("line 15\n", "old line 15\n");
    let buffer = cx.new(|cx| language::Buffer::local(head, cx));
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
    let diff = cx.new(|cx| buffer_diff::BufferDiff::new(&snapshot, None, None, cx));
    diff.update(cx, |diff, cx| {
        diff.set_base_text(Some(base.as_str().into()), snapshot.clone(), cx)
    })
    .await;

    let [(new_buffer_id, new_rows), (old_buffer_id, old_rows)] =
        cx.update(|cx| commentable_rows_for(&buffer, &diff, cx));
    assert_eq!(new_buffer_id, snapshot.remote_id());
    assert_ne!(old_buffer_id, new_buffer_id);
    // The changed line plus three lines of context on each side.
    assert_eq!(new_rows, vec![11..18]);
    assert_eq!(old_rows, vec![11..18]);
}

#[gpui::test]
async fn test_threads_in_regular_editor(cx: &mut TestAppContext) {
    let github = sample_github();
    init_test(&github, cx);
    let (workspace, cx) = open_workspace("retry-logic", cx).await;
    store(&workspace, cx);

    let item = workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                std::path::PathBuf::from(path!("/project/src/client.rs")),
                workspace::OpenOptions::default(),
                window,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let editor = item.downcast::<editor::Editor>().unwrap();
    let thread_ids = |editor: &Entity<editor::Editor>, cx: &mut VisualTestContext| {
        editor.read_with(cx, |editor, cx| {
            let comments = editor
                .addon::<crate::editor_comments::EditorCommentsAddon>()
                .expect("project editors track pull request comments")
                ._comments
                .read(cx);
            let mut ids: Vec<String> = comments.threads.keys().map(|id| id.to_string()).collect();
            ids.sort();
            (ids, comments.handler_installed)
        })
    };
    // Threads on the original side of the diff have no place in the working copy.
    assert_eq!(
        thread_ids(&editor, cx),
        (
            vec!["PRRT_resolved".to_string(), "PRRT_timeout".to_string()],
            true
        )
    );

    // Another pull request's threads aren't shown once the branch changes.
    github.update_pull_request(42, |pull_request| {
        pull_request.head_ref_name = "something-else".into()
    });
    store(&workspace, cx).update(cx, |store, cx| {
        store.refresh_current_branch_pull_request(cx)
    });
    cx.run_until_parked();
    assert_eq!(thread_ids(&editor, cx), (Vec::new(), false));
}

#[test]
fn test_expand_query() {
    let repository = RepositoryName::new("zed-industries", "zed");
    assert_eq!(
        crate::panel::expand_query("is:open review-requested:${user}", "me", &repository),
        "repo:zed-industries/zed is:pr is:open review-requested:me sort:updated-desc"
    );
    assert_eq!(
        crate::panel::expand_query(
            "repo:${owner}/${repository} is:pr author:${user} sort:created-asc",
            "me",
            &repository
        ),
        "repo:zed-industries/zed is:pr author:me sort:created-asc"
    );
}

#[gpui::test]
async fn test_apply_suggestion(cx: &mut TestAppContext) {
    let github = sample_github();
    github.update_pull_request(42, |pull_request| {
        pull_request.threads.push(crate::fake_github::FakeThread {
            id: "PRRT_suggestion".into(),
            path: "src/client.rs".into(),
            line: Some(13),
            start_line: None,
            side: "RIGHT".into(),
            is_resolved: false,
            is_outdated: false,
            comments: vec![crate::fake_github::FakeReviewComment {
                id: "PRRC_suggestion".into(),
                author: "alice".into(),
                body: "Maybe:\n```suggestion\n            timeout: Duration::from_secs(20),\n```"
                    .into(),
                review_id: "PRR_alice".into(),
                created_at: "2026-11-29T10:00:00Z".into(),
                reactions: Vec::new(),
            }],
        });
    });
    init_test(&github, cx);
    let (workspace, cx) = open_workspace("retry-logic", cx).await;
    let store = store(&workspace, cx);
    workspace.update_in(cx, |workspace, window, cx| {
        PullRequestDiff::open(
            workspace,
            store.clone(),
            RepositoryName::new("zed-industries", "zed"),
            42,
            None,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let diff = workspace.read_with(cx, |workspace, cx| {
        workspace.active_item_as::<PullRequestDiff>(cx).unwrap()
    });
    let thread = diff.read_with(cx, |diff, _| {
        diff.thread_blocks["PRRT_suggestion"].view.clone()
    });
    let suggestion = thread.read_with(cx, |thread, _| {
        crate::components::suggestion_from_body(&thread.thread().comments[0].body)
    });
    assert_eq!(
        suggestion.as_deref(),
        Some("            timeout: Duration::from_secs(20),")
    );
    thread.update_in(cx, |thread, window, cx| {
        thread.apply_suggestion(suggestion.unwrap(), window, cx)
    });
    cx.run_until_parked();

    let editor = workspace.read_with(cx, |workspace, cx| {
        workspace.active_item_as::<editor::Editor>(cx).unwrap()
    });
    let text = editor.read_with(cx, |editor, cx| editor.text(cx));
    assert_eq!(
        text.lines().nth(12),
        Some("            timeout: Duration::from_secs(20),")
    );
    assert_eq!(text.lines().count(), CLIENT_HEAD.lines().count());
}

#[gpui::test]
async fn test_checked_out_diff_edits_working_copy(cx: &mut TestAppContext) {
    let github = sample_github();
    init_test(&github, cx);
    let (workspace, cx) = open_workspace("retry-logic", cx).await;
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let client_path = path!("/project/src/client.rs");
    let project_buffer = project
        .update(cx, |project, cx| {
            let project_path = project
                .find_project_path(client_path, cx)
                .expect("client.rs is in the project");
            project.open_buffer(project_path, cx)
        })
        .await
        .unwrap();
    let hunk_count = |diff: &Entity<PullRequestDiff>, cx: &mut VisualTestContext| {
        diff.read_with(cx, |diff, cx| {
            let loaded = &diff.files[0];
            let buffer = loaded.buffer.read(cx).text_snapshot();
            loaded.diff.read(cx).snapshot(cx).hunks(&buffer).count()
        })
    };

    // The checked out pull request's files are the project's buffers.
    let diff = open_file_diff(&workspace, "src/client.rs", true, cx);
    diff.read_with(cx, |diff, cx| {
        assert!(!diff.rhs_editor(cx).read(cx).read_only(cx));
        assert!(diff.files[0].is_working_copy);
        assert_eq!(diff.files[0].buffer, project_buffer);
    });
    assert_eq!(tabs(&workspace, cx), vec![("client.rs (#42)".into(), true)]);
    let original_hunk_count = hunk_count(&diff, cx);

    // Editing keeps the tab open and updates the diff against the merge base.
    let rhs_editor = diff.read_with(cx, |diff, cx| diff.rhs_editor(cx));
    rhs_editor.update_in(cx, |editor, window, cx| {
        editor.insert("// Reviewed\n", window, cx)
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(
        project_buffer
            .read_with(cx, |buffer, _| buffer.text())
            .starts_with("// Reviewed\n")
    );
    assert!(diff.read_with(cx, |diff, cx| diff.is_dirty(cx)));
    assert_eq!(
        tabs(&workspace, cx),
        vec![("client.rs (#42)".into(), false)]
    );
    assert_eq!(hunk_count(&diff, cx), original_hunk_count + 1);

    // Saving the diff saves the file.
    diff.update_in(cx, |diff, window, cx| {
        diff.save(SaveOptions::default(), project.clone(), window, cx)
    })
    .await
    .unwrap();
    let fs = project.read_with(cx, |project, _| project.fs().clone());
    assert!(
        fs.load(Path::new(client_path))
            .await
            .unwrap()
            .starts_with("// Reviewed\n")
    );
    assert!(!diff.read_with(cx, |diff, cx| diff.is_dirty(cx)));

    // Once another branch is checked out, the pull request's version is shown read-only.
    github.update_pull_request(42, |pull_request| {
        pull_request.head_ref_name = "something-else".into()
    });
    store(&workspace, cx).update(cx, |store, cx| {
        store.refresh_current_branch_pull_request(cx)
    });
    cx.run_until_parked();
    diff.read_with(cx, |diff, cx| {
        assert!(diff.rhs_editor(cx).read(cx).read_only(cx));
        assert!(!diff.files[0].is_working_copy);
        assert_eq!(diff.files[0].buffer.read(cx).text(), CLIENT_HEAD);
    });
    assert_eq!(hunk_count(&diff, cx), original_hunk_count);
}

#[gpui::test]
async fn test_comments_panel(cx: &mut TestAppContext) {
    let github = sample_github();
    github.update_pull_request(42, |pull_request| {
        pull_request.threads.push(FakeThread {
            id: "PRRT_outdated".into(),
            path: "src/retry.rs".into(),
            line: Some(3),
            start_line: None,
            side: "RIGHT".into(),
            is_resolved: false,
            is_outdated: true,
            comments: vec![review_comment(
                "PRRC_5",
                "bob",
                "Is this still needed?",
                "PRR_alice",
            )],
        });
    });
    init_test(&github, cx);
    let (workspace, cx) = open_workspace("retry-logic", cx).await;
    let panel = workspace.update_in(cx, |workspace, window, cx| {
        cx.new(|cx| PullRequestCommentsPanel::new(workspace, window, cx))
    });
    cx.run_until_parked();
    let rows = |panel: &Entity<PullRequestCommentsPanel>, cx: &mut VisualTestContext| {
        panel.read_with(cx, |panel, cx| panel.rows(cx))
    };
    let shown_number = |panel: &Entity<PullRequestCommentsPanel>, cx: &mut VisualTestContext| {
        panel.read_with(cx, |panel, cx| {
            panel
                .pull_request()
                .map(|pull_request| pull_request.read(cx).number())
        })
    };
    let thread_row = |diff: &Entity<PullRequestDiff>, id: &str, cx: &mut VisualTestContext| {
        diff.read_with(cx, |diff, _| {
            diff.thread_blocks
                .get(id)
                .map(|block| block.row)
                .expect("the thread is shown")
        })
    };
    let left_row = "  alice: The old timeout was documented somewhere. [Line 10]";
    let timeout_row = "  alice: Why lower the timeout to 10 seconds? [Line 13]";
    let resolved_row = "  alice: Nice! [Line 19]";
    let outdated_row = "  bob: Is this still needed? [Line 3]";

    // Without a pull request tab, the checked out branch's pull request is shown.
    assert_eq!(shown_number(&panel, cx), Some(42));
    assert_eq!(
        rows(&panel, cx),
        vec![
            "src/client.rs (3)",
            left_row,
            timeout_row,
            resolved_row,
            "src/retry.rs (1)",
            outdated_row,
        ]
    );

    // Threads expand to show their replies, and files collapse.
    panel.update(cx, |panel, cx| {
        panel.toggle_row(timeout_row, cx);
        panel.toggle_row("src/retry.rs (1)", cx);
    });
    assert_eq!(
        rows(&panel, cx),
        vec![
            "src/client.rs (3)",
            left_row,
            timeout_row,
            "    octocat: Retries make up for it.",
            resolved_row,
            "src/retry.rs (1)",
        ]
    );

    // The filter matches paths, authors and comments.
    panel.update_in(cx, |panel, window, cx| {
        panel
            .filter_editor
            .update(cx, |editor, cx| editor.set_text("retries", window, cx));
    });
    cx.run_until_parked();
    assert_eq!(
        rows(&panel, cx),
        vec![
            "src/client.rs (1)",
            timeout_row,
            "    octocat: Retries make up for it."
        ]
    );
    panel.update_in(cx, |panel, window, cx| {
        panel
            .filter_editor
            .update(cx, |editor, cx| editor.set_text("", window, cx));
        panel.set_filters(false, false, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        rows(&panel, cx),
        vec![
            "src/client.rs (2)",
            left_row,
            timeout_row,
            "    octocat: Retries make up for it.",
        ]
    );
    panel.update(cx, |panel, cx| panel.set_filters(true, true, cx));

    // Clicking a thread opens its file's changes at the thread.
    panel.update_in(cx, |panel, window, cx| {
        panel.click_row(timeout_row, true, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(tabs(&workspace, cx), vec![("client.rs (#42)".into(), true)]);
    let diff = active_diff(&workspace, cx);
    assert_eq!(cursor_row(&diff, cx), thread_row(&diff, "PRRT_timeout", cx));

    // Revealing a resolved thread moves to it in the open tab and expands it.
    panel.update_in(cx, |panel, window, cx| {
        panel.click_row(resolved_row, true, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(active_diff(&workspace, cx).entity_id(), diff.entity_id());
    assert_eq!(
        cursor_row(&diff, cx),
        thread_row(&diff, "PRRT_resolved", cx)
    );
    let resolved_view = diff.read_with(cx, |diff, _| {
        diff.thread_blocks
            .get("PRRT_resolved")
            .map(|block| block.view.clone())
            .expect("the resolved thread is shown")
    });
    assert!(!resolved_view.read_with(cx, |view, _| view.collapsed));

    // Replying keeps the tab open and focuses the reply.
    panel.update_in(cx, |panel, window, cx| {
        panel.reply_to_row(timeout_row, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(
        tabs(&workspace, cx),
        vec![("client.rs (#42)".into(), false)]
    );
    let reply_editor = diff
        .read_with(cx, |diff, cx| {
            diff.thread_blocks
                .get("PRRT_timeout")
                .and_then(|block| block.view.read(cx).reply_editor.clone())
        })
        .expect("a reply is started");
    assert!(cx.update(|window, cx| reply_editor.focus_handle(cx).is_focused(window)));

    // Resolving a thread from the panel resolves it on GitHub.
    panel.update_in(cx, |panel, window, cx| {
        panel.toggle_resolved_row(timeout_row, window, cx)
    });
    cx.run_until_parked();
    assert!(
        github
            .mutation_names()
            .contains(&"resolveReviewThread".to_string())
    );
    let is_resolved = panel.read_with(cx, |panel, cx| {
        panel
            .pull_request()
            .and_then(|pull_request| pull_request.read(cx).details().cloned())
            .is_some_and(|details| {
                details
                    .review_threads
                    .iter()
                    .any(|thread| thread.id.as_ref() == "PRRT_timeout" && thread.is_resolved)
            })
    });
    assert!(is_resolved);

    // The panel follows the active pull request tab.
    let store = store(&workspace, cx);
    workspace.update_in(cx, |workspace, window, cx| {
        PullRequestOverview::open(
            workspace,
            store,
            RepositoryName::new("zed-industries", "zed"),
            43,
            window,
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(shown_number(&panel, cx), Some(43));
    assert_eq!(rows(&panel, cx), Vec::<String>::new());
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&diff, true, true, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(shown_number(&panel, cx), Some(42));

    // Outdated threads have no position in the diff, so their file opens at the top.
    panel.update_in(cx, |panel, window, cx| {
        panel.click_row(outdated_row, true, window, cx)
    });
    cx.run_until_parked();
    let retry = active_diff(&workspace, cx);
    assert_eq!(
        retry.read_with(cx, |diff, _| diff.single_file().cloned()),
        Some("src/retry.rs".into())
    );
    assert_eq!(cursor_row(&retry, cx), 0);
}

#[test]
fn test_emoji_shortcodes() {
    assert_eq!(
        crate::components::replace_emoji_shortcodes(
            "Nice :tada: `:tada:`\n```\n:rocket:\n```\n:+1:"
        ),
        "Nice 🎉 `:tada:`\n```\n:rocket:\n```\n👍"
    );
}

#[test]
fn test_parse_github_remote_url() {
    let cases = [
        (
            "git@github.com:zed-industries/zed.git",
            Some(("github.com", "zed-industries", "zed")),
        ),
        (
            "https://github.com/zed-industries/zed",
            Some(("github.com", "zed-industries", "zed")),
        ),
        (
            "https://github.com/zed-industries/zed.git/",
            Some(("github.com", "zed-industries", "zed")),
        ),
        (
            "ssh://git@github.com/ffarall/zed.git",
            Some(("github.com", "ffarall", "zed")),
        ),
        (
            "https://github.example.com/team/project.git",
            Some(("github.example.com", "team", "project")),
        ),
        ("https://gitlab.com/team/project.git", None),
        ("https://github.com/only-owner", None),
    ];
    for (url, expected) in cases {
        let actual = parse_github_remote_url(url).map(|(host, repository)| {
            (
                host.hostname.to_string(),
                repository.owner.to_string(),
                repository.name.to_string(),
            )
        });
        let expected = expected
            .map(|(host, owner, name)| (host.to_string(), owner.to_string(), name.to_string()));
        assert_eq!(actual, expected, "{url}");
    }
}

#[allow(clippy::disallowed_methods)]
fn git(directory: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(directory)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git is installed");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn test_checkout_fork_pull_request_with_real_git() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let seed = root.join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-q", "-b", "main"]);
    std::fs::write(seed.join("README.md"), "hello\n").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-q", "-m", "initial"]);
    let upstream = root.join("upstream.git");
    let fork = root.join("fork.git");
    git(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            seed.to_str().unwrap(),
            upstream.to_str().unwrap(),
        ],
    );
    git(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            seed.to_str().unwrap(),
            fork.to_str().unwrap(),
        ],
    );
    git(&seed, &["checkout", "-q", "-b", "feature-x"]);
    std::fs::write(seed.join("README.md"), "hello\nworld\n").unwrap();
    git(&seed, &["commit", "-q", "-am", "feature"]);
    git(&seed, &["push", "-q", fork.to_str().unwrap(), "feature-x"]);
    let feature_sha = git(&seed, &["rev-parse", "HEAD"]);

    let local = root.join("local");
    git(
        root,
        &[
            "clone",
            "-q",
            upstream.to_str().unwrap(),
            local.to_str().unwrap(),
        ],
    );
    // A local branch with the same name that tracks something else forces a unique name.
    git(&local, &["branch", "feature-x", "main"]);

    let head_repository = crate::api::HeadRepository {
        id: "R_fork".into(),
        name: RepositoryName::new("octocat", "fork"),
        url: root.join("fork").to_string_lossy().to_string().into(),
        ssh_url: "unused".into(),
    };
    let request = || crate::checkout::CheckoutRequest {
        work_directory: local.clone(),
        number: 7,
        base_remote: Some("origin".into()),
        head_ref_name: "feature-x".into(),
        head_repository: Some(head_repository.clone()),
        host: crate::api::GithubHost::github_com(),
    };

    let branch = smol::block_on(crate::checkout::checkout(request())).unwrap();
    assert_eq!(branch, "pr/octocat/feature-x");
    assert_eq!(git(&local, &["rev-parse", "--abbrev-ref", "HEAD"]), branch);
    assert_eq!(git(&local, &["rev-parse", "HEAD"]), feature_sha);
    assert_eq!(
        git(&local, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "octocat/feature-x"
    );

    // New commits on the pull request are fast-forwarded on the next checkout,
    // reusing the remote and branch created the first time.
    git(&seed, &["commit", "-q", "--allow-empty", "-m", "more"]);
    git(&seed, &["push", "-q", fork.to_str().unwrap(), "feature-x"]);
    let updated_sha = git(&seed, &["rev-parse", "HEAD"]);
    git(&local, &["checkout", "-q", "main"]);
    let branch = smol::block_on(crate::checkout::checkout(request())).unwrap();
    assert_eq!(branch, "pr/octocat/feature-x");
    assert_eq!(git(&local, &["rev-parse", "HEAD"]), updated_sha);
    assert_eq!(git(&local, &["remote"]).lines().count(), 2);

    // A pull request whose head repository was deleted is fetched from the base repository.
    git(
        &seed,
        &[
            "push",
            "-q",
            upstream.to_str().unwrap(),
            "feature-x:refs/pull/9/head",
        ],
    );
    let deleted_fork = crate::checkout::CheckoutRequest {
        number: 9,
        head_repository: None,
        ..request()
    };
    let branch = smol::block_on(crate::checkout::checkout(deleted_fork)).unwrap();
    assert_eq!(branch, "pr/9");
    assert_eq!(git(&local, &["rev-parse", "HEAD"]), updated_sha);
}
