use std::{rc::Rc, sync::Arc};

use anyhow::Result;
use collections::HashMap;
use editor::Editor;
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, Render, ScrollHandle, SharedString, Subscription, Task, WeakEntity, Window,
};
use language::LanguageRegistry;
use ui::{
    Checkbox, ContextMenu, Divider, IconButtonShape, PopoverMenu, ToggleState, Tooltip,
    WithScrollbar as _, prelude::*,
};
use util::ResultExt as _;
use workspace::{
    Item, Workspace,
    item::{ItemEvent, TabContentParams},
    notifications::NotifyTaskExt as _,
};

use crate::{
    api::{
        CheckStatus, IssueComment, Label as GithubLabel, MergeMethod, MergeStateStatus, Mergeable,
        PullRequestDetails, PullRequestState, ReactionContent, RepositoryInfo, RepositoryName,
        Review, ReviewEvent, ReviewState, ReviewThread, Reviewer, TimelineCommit, TimelineEvent,
        TimelineEventKind, TimelineItem,
    },
    components::{
        CommentAction, CommentCard, MarkdownCache, avatar, check_icon, format_timestamp,
        label_chip, merged_color, new_comment_editor, render_comment_editor, review_decision_icon,
        review_state_description, section_header, state_badge,
    },
    diff_view::{PullRequestDiff, RevealThread},
    pull_request::{PullRequest, PullRequestEvent},
    store::PullRequestStore,
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum EditTarget {
    Title,
    Description,
    IssueComment(SharedString),
    ReviewComment(SharedString),
    ReviewBody(SharedString),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarInput {
    Reviewer,
    Assignee,
}

pub struct PullRequestOverview {
    workspace: WeakEntity<Workspace>,
    store: Entity<PullRequestStore>,
    pull_request: Entity<PullRequest>,
    language_registry: Arc<LanguageRegistry>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    markdown: MarkdownCache,
    pub(crate) composer: Entity<Editor>,
    editing: Option<(EditTarget, Entity<Editor>)>,
    sidebar_input: Option<(SidebarInput, Entity<Editor>)>,
    repository_info: Option<RepositoryInfo>,
    labels: Option<Vec<GithubLabel>>,
    merge_method: Option<MergeMethod>,
    delete_branch_on_merge: bool,
    checks_expanded: bool,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<()> for PullRequestOverview {}

impl Focusable for PullRequestOverview {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl PullRequestOverview {
    pub fn open(
        workspace: &mut Workspace,
        store: Entity<PullRequestStore>,
        repository: RepositoryName,
        number: u64,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let existing = workspace
            .items_of_type::<PullRequestOverview>(cx)
            .find(|overview| {
                let pull_request = overview.read(cx).pull_request.read(cx);
                pull_request.number() == number && pull_request.repository() == &repository
            });
        if let Some(existing) = existing {
            existing.update(cx, |overview, cx| {
                overview
                    .pull_request
                    .update(cx, |pull_request, cx| pull_request.refresh(cx))
            });
            workspace.activate_item(&existing, true, true, window, cx);
            return;
        }
        let pull_request =
            match store.update(cx, |store, cx| store.pull_request(repository, number, cx)) {
                Ok(pull_request) => pull_request,
                Err(error) => {
                    workspace.show_error(error, cx);
                    return;
                }
            };
        let workspace_handle = cx.entity().downgrade();
        let language_registry = workspace.project().read(cx).languages().clone();
        let overview = cx.new(|cx| {
            Self::new(
                workspace_handle,
                store,
                pull_request,
                language_registry,
                window,
                cx,
            )
        });
        workspace.add_item_to_active_pane(Box::new(overview), None, true, window, cx);
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        store: Entity<PullRequestStore>,
        pull_request: Entity<PullRequest>,
        language_registry: Arc<LanguageRegistry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let composer = new_comment_editor("Leave a comment (Markdown supported)…", window, cx);
        let subscriptions = vec![
            cx.observe(&pull_request, |_, _, cx| cx.notify()),
            cx.subscribe(&pull_request, |this, _, event, cx| {
                if event == &PullRequestEvent::DetailsChanged {
                    this.load_repository_info(cx);
                }
            }),
        ];
        let mut this = Self {
            workspace,
            store,
            pull_request,
            language_registry,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            markdown: MarkdownCache::default(),
            composer,
            editing: None,
            sidebar_input: None,
            repository_info: None,
            labels: None,
            merge_method: None,
            delete_branch_on_merge: false,
            checks_expanded: false,
            _tasks: Vec::new(),
            _subscriptions: subscriptions,
        };
        this.load_repository_info(cx);
        this
    }

    pub fn pull_request(&self) -> &Entity<PullRequest> {
        &self.pull_request
    }

    fn load_repository_info(&mut self, cx: &mut Context<Self>) {
        if self.repository_info.is_some() {
            return;
        }
        let repository = self.pull_request.read(cx).repository().clone();
        let task = self
            .store
            .update(cx, |store, cx| store.repository_info(&repository, cx));
        self._tasks.push(cx.spawn(async move |this, cx| {
            if let Some(info) = task.await.log_err() {
                this.update(cx, |this, cx| {
                    this.merge_method = info
                        .viewer_default_merge_method
                        .filter(|method| info.allowed_merge_methods().contains(method))
                        .or_else(|| info.allowed_merge_methods().first().copied());
                    this.delete_branch_on_merge = info.delete_branch_on_merge;
                    this.repository_info = Some(info);
                    cx.notify();
                })
                .log_err();
            }
        }));
    }

    fn run(
        &mut self,
        task: Task<Result<()>>,
        on_success: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            match result {
                Ok(()) => {
                    this.update_in(cx, |this, window, cx| on_success(this, window, cx))
                        .log_err();
                }
                Err(error) => {
                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.show_error(error, cx);
                        })
                        .log_err();
                }
            }
        })
        .detach();
    }

    pub(crate) fn submit_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.composer.read(cx).text(cx).trim().to_string();
        if body.is_empty() {
            return;
        }
        let task = self
            .pull_request
            .update(cx, |pull_request, cx| pull_request.add_comment(body, cx));
        self.run(
            task,
            |this, window, cx| {
                this.composer
                    .update(cx, |editor, cx| editor.clear(window, cx))
            },
            window,
            cx,
        );
    }

    pub(crate) fn submit_review(
        &mut self,
        event: ReviewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let body = self.composer.read(cx).text(cx).trim().to_string();
        let has_pending = self
            .pull_request
            .read(cx)
            .details()
            .is_some_and(|details| details.pending_review.is_some());
        if body.is_empty() && event == ReviewEvent::RequestChanges && !has_pending {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace.show_error(
                        anyhow::anyhow!("Explain the requested changes in the comment box"),
                        cx,
                    )
                })
                .log_err();
            return;
        }
        let task = self.pull_request.update(cx, |pull_request, cx| {
            pull_request.submit_review(event, body, cx)
        });
        self.run(
            task,
            |this, window, cx| {
                this.composer
                    .update(cx, |editor, cx| editor.clear(window, cx))
            },
            window,
            cx,
        );
    }

    fn start_edit(
        &mut self,
        target: EditTarget,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = new_comment_editor("", window, cx);
        editor.update(cx, |editor, cx| editor.set_text(text, window, cx));
        window.focus(&editor.focus_handle(cx), cx);
        self.editing = Some((target, editor));
        cx.notify();
    }

    fn save_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((target, editor)) = self.editing.clone() else {
            return;
        };
        let text = editor.read(cx).text(cx);
        let task = self
            .pull_request
            .update(cx, |pull_request, cx| match target {
                EditTarget::Title => pull_request.update(Some(text.trim().to_string()), None, cx),
                EditTarget::Description => pull_request.update(None, Some(text), cx),
                EditTarget::IssueComment(id) => pull_request.edit_issue_comment(id, text, cx),
                EditTarget::ReviewComment(id) => pull_request.edit_review_comment(id, text, cx),
                EditTarget::ReviewBody(id) => pull_request.edit_review_body(id, text, cx),
            });
        self.run(
            task,
            |this, _, cx| {
                this.editing = None;
                cx.notify();
            },
            window,
            cx,
        );
    }

    fn comment_handler(
        &self,
        target: EditTarget,
        subject_id: SharedString,
        body: SharedString,
        url: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> Rc<dyn Fn(CommentAction, &mut Window, &mut App)> {
        let this = cx.entity().downgrade();
        Rc::new(move |action, window, cx| {
            let target = target.clone();
            let subject_id = subject_id.clone();
            let body = body.clone();
            let url = url.clone();
            this.update(cx, |this, cx| match action {
                CommentAction::React(content, add) => {
                    this.toggle_reaction(subject_id, content, add, window, cx)
                }
                CommentAction::Edit => this.start_edit(target, &body, window, cx),
                CommentAction::SaveEdit => this.save_edit(window, cx),
                CommentAction::CancelEdit => {
                    this.editing = None;
                    cx.notify();
                }
                CommentAction::Delete => this.delete(target, window, cx),
                CommentAction::CopyLink => {
                    if let Some(url) = url {
                        cx.write_to_clipboard(ClipboardItem::new_string(url.to_string()));
                    }
                }
            })
            .log_err();
        })
    }

    fn toggle_reaction(
        &mut self,
        subject_id: SharedString,
        content: ReactionContent,
        add: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let task = self.pull_request.update(cx, |pull_request, cx| {
            pull_request.toggle_reaction(subject_id, content, add, cx)
        });
        task.detach_and_notify_err(self.workspace.clone(), window, cx);
    }

    fn delete(&mut self, target: EditTarget, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = window.prompt(
            gpui::PromptLevel::Warning,
            "Delete this comment?",
            None,
            &["Delete", "Cancel"],
            cx,
        );
        let pull_request = self.pull_request.clone();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            if prompt.await != Ok(0) {
                return;
            }
            let task = pull_request.update(cx, |pull_request, cx| match target {
                EditTarget::IssueComment(id) => pull_request.delete_issue_comment(id, cx),
                EditTarget::ReviewComment(id) => pull_request.delete_review_comment(id, cx),
                _ => Task::ready(Ok(())),
            });
            if let Err(error) = task.await {
                workspace
                    .update(cx, |workspace, cx| workspace.show_error(error, cx))
                    .log_err();
            }
        })
        .detach();
    }

    fn confirm_then(
        &mut self,
        message: &'static str,
        detail: Option<&'static str>,
        confirm: &'static str,
        action: impl FnOnce(&mut PullRequest, &mut Context<PullRequest>) -> Task<Result<()>> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = window.prompt(
            gpui::PromptLevel::Warning,
            message,
            detail,
            &[confirm, "Cancel"],
            cx,
        );
        let pull_request = self.pull_request.clone();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            if prompt.await != Ok(0) {
                return;
            }
            let task = pull_request.update(cx, action);
            if let Err(error) = task.await {
                workspace
                    .update(cx, |workspace, cx| workspace.show_error(error, cx))
                    .log_err();
            }
        })
        .detach();
    }

    fn merge(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(method) = self.merge_method else {
            return;
        };
        let Some(details) = self.pull_request.read(cx).details().cloned() else {
            return;
        };
        let delete_branch = self.delete_branch_on_merge && !details.is_cross_repository;
        let (headline, body) = match method {
            MergeMethod::Squash => (
                Some(format!("{} (#{})", details.title, details.number)),
                None,
            ),
            MergeMethod::Merge => (
                Some(format!(
                    "Merge pull request #{} from {}",
                    details.number,
                    details
                        .head_repository
                        .as_ref()
                        .map(|repository| format!(
                            "{}/{}",
                            repository.name.owner, details.head_ref_name
                        ))
                        .unwrap_or_else(|| details.head_ref_name.to_string())
                )),
                Some(details.title.to_string()),
            ),
            MergeMethod::Rebase => (None, None),
        };
        let prompt = window.prompt(
            gpui::PromptLevel::Info,
            &format!("{} #{}?", method.label(), details.number),
            Some(&details.title),
            &[method.label(), "Cancel"],
            cx,
        );
        let pull_request = self.pull_request.clone();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            if prompt.await != Ok(0) {
                return;
            }
            let task = pull_request.update(cx, |pull_request, cx| {
                pull_request.merge(method, headline, body, delete_branch, cx)
            });
            if let Err(error) = task.await {
                workspace
                    .update(cx, |workspace, cx| workspace.show_error(error, cx))
                    .log_err();
            }
        })
        .detach();
    }

    fn checkout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::checkout_pull_request(
            self.pull_request.clone(),
            self.workspace.clone(),
            window,
            cx,
        );
    }

    pub(crate) fn open_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let repository = self.pull_request.read(cx).repository().clone();
        let number = self.pull_request.read(cx).number();
        crate::defer_workspace_update(&self.workspace, window, cx, move |workspace, window, cx| {
            PullRequestDiff::open(workspace, store, repository, number, None, window, cx)
        });
    }

    /// Opens the changes of a thread's file, moved to the thread.
    fn open_thread(&mut self, thread: &ReviewThread, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let repository = self.pull_request.read(cx).repository().clone();
        let number = self.pull_request.read(cx).number();
        let path = thread.path.clone();
        let target = RevealThread {
            thread_id: thread.id.clone(),
            reply: false,
        };
        crate::defer_workspace_update(&self.workspace, window, cx, move |workspace, window, cx| {
            PullRequestDiff::open_file(
                workspace,
                store,
                repository,
                number,
                path,
                true,
                Some(target),
                window,
                cx,
            )
        });
    }

    fn open_sidebar_input(
        &mut self,
        kind: SidebarInput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("GitHub username, press Enter", window, cx);
            editor
        });
        window.focus(&editor.focus_handle(cx), cx);
        self.sidebar_input = Some((kind, editor));
        cx.notify();
    }

    fn submit_sidebar_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((kind, editor)) = self.sidebar_input.take() else {
            return;
        };
        let logins: Vec<String> = editor
            .read(cx)
            .text(cx)
            .split([',', ' '])
            .map(|login| login.trim().to_string())
            .filter(|login| !login.is_empty())
            .collect();
        cx.notify();
        if logins.is_empty() {
            return;
        }
        let task = self.pull_request.update(cx, |pull_request, cx| match kind {
            SidebarInput::Reviewer => pull_request.request_reviewers(logins, cx),
            SidebarInput::Assignee => pull_request.set_assignees(logins, true, cx),
        });
        task.detach_and_notify_err(self.workspace.clone(), window, cx);
    }

    fn load_labels(&mut self, cx: &mut Context<Self>) {
        if self.labels.is_some() {
            return;
        }
        let client = self.pull_request.read(cx).client().clone();
        let repository = self.pull_request.read(cx).repository().clone();
        self._tasks.push(cx.spawn(async move |this, cx| {
            let labels = cx
                .background_spawn(async move { client.labels(&repository).await })
                .await;
            this.update(cx, |this, cx| {
                this.labels = Some(labels.log_err().unwrap_or_default());
                cx.notify();
            })
            .log_err();
        }));
    }

    fn render_header(
        &self,
        details: &PullRequestDetails,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_checked_out = self.store.read(cx).is_checked_out(details);
        let checking_out = self.store.read(cx).checking_out() == Some(details.number);
        let editing_title = matches!(&self.editing, Some((EditTarget::Title, _)));
        let url = details.url.clone();
        let head_label = match &details.head_repository {
            Some(repository) if details.is_cross_repository => {
                format!("{}:{}", repository.name.owner, details.head_ref_name)
            }
            _ => details.head_ref_name.to_string(),
        };
        let head_label_for_copy = details.head_ref_name.to_string();
        let commit_word = if details.commit_count == 1 {
            "commit"
        } else {
            "commits"
        };
        let merge_text = match details.state {
            PullRequestState::Merged => format!(
                "{} merged {} {commit_word} into",
                details
                    .merged_by
                    .as_ref()
                    .map(|actor| actor.login.to_string())
                    .unwrap_or_else(|| details.author.login.to_string()),
                details.commit_count
            ),
            _ => format!(
                "{} wants to merge {} {commit_word} into",
                details.author.login, details.commit_count
            ),
        };

        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(if let Some((EditTarget::Title, editor)) = &self.editing {
                        h_flex()
                            .flex_1()
                            .gap_1()
                            .child(div().flex_1().child(render_comment_editor(editor, cx)))
                            .child(
                                Button::new("save-title", "Save")
                                    .style(ButtonStyle::Filled)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_edit(window, cx)
                                    })),
                            )
                            .child(Button::new("cancel-title", "Cancel").on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.editing = None;
                                    cx.notify();
                                },
                            )))
                            .into_any_element()
                    } else {
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .child(Headline::new(details.title.clone()).size(HeadlineSize::Medium))
                            .child(
                                Label::new(format!("#{}", details.number))
                                    .size(LabelSize::Large)
                                    .color(Color::Muted),
                            )
                            .when(details.viewer_can_update && !editing_title, |this| {
                                let title = details.title.clone();
                                this.child(
                                    IconButton::new("edit-title", IconName::Pencil)
                                        .icon_size(IconSize::Small)
                                        .icon_color(Color::Muted)
                                        .tooltip(Tooltip::text("Edit Title"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.start_edit(EditTarget::Title, &title, window, cx)
                                        })),
                                )
                            })
                            .into_any_element()
                    })
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .child(
                                IconButton::new("refresh", IconName::RotateCw)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Refresh"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pull_request
                                            .update(cx, |pull_request, cx| pull_request.refresh(cx))
                                    })),
                            )
                            .child(
                                IconButton::new("open-on-github", IconName::ArrowUpRight)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Open on GitHub"))
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            )
                            .child(
                                Button::new(
                                    "view-changes",
                                    format!("Files Changed ({})", details.changed_files),
                                )
                                .start_icon(Icon::new(IconName::FileDiff).size(IconSize::Small))
                                .style(ButtonStyle::Outlined)
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.open_changes(window, cx)
                                    }),
                                ),
                            )
                            .when(details.state == PullRequestState::Open, |this| {
                                this.child(if is_checked_out {
                                    Button::new("checked-out", "Checked Out")
                                        .start_icon(
                                            Icon::new(IconName::Check)
                                                .size(IconSize::Small)
                                                .color(Color::Success),
                                        )
                                        .style(ButtonStyle::Subtle)
                                        .disabled(true)
                                        .into_any_element()
                                } else {
                                    Button::new(
                                        "checkout",
                                        if checking_out {
                                            "Checking Out…"
                                        } else {
                                            "Checkout"
                                        },
                                    )
                                    .start_icon(
                                        Icon::new(IconName::GitBranch).size(IconSize::Small),
                                    )
                                    .style(ButtonStyle::Filled)
                                    .disabled(checking_out)
                                    .on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.checkout(window, cx)
                                        }),
                                    )
                                    .into_any_element()
                                })
                            }),
                    ),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .flex_wrap()
                    .child(state_badge(details.state, details.is_draft, cx))
                    .child(avatar(details.author.avatar_url.as_ref(), px(18.)))
                    .child(
                        Label::new(merge_text)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(branch_chip(details.base_ref_name.to_string(), cx))
                    .child(
                        Label::new("from")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(branch_chip(head_label, cx))
                    .child(
                        IconButton::new("copy-branch", IconName::Copy)
                            .shape(IconButtonShape::Square)
                            .icon_size(IconSize::XSmall)
                            .icon_color(Color::Muted)
                            .tooltip(Tooltip::text("Copy Branch Name"))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    head_label_for_copy.clone(),
                                ))
                            }),
                    )
                    .child(
                        Label::new(format!("+{} −{}", details.additions, details.deletions))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
    }

    fn render_description(
        &mut self,
        details: &PullRequestDetails,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = SharedString::from(format!("description-{}", details.id));
        let body = self.markdown.get(
            &key,
            &details.body,
            Some(self.language_registry.clone()),
            cx,
        );
        let editing = match &self.editing {
            Some((EditTarget::Description, editor)) => Some(editor.clone()),
            _ => None,
        };
        let handler = self.comment_handler(
            EditTarget::Description,
            details.id.clone(),
            details.body.clone(),
            Some(details.url.clone()),
            cx,
        );
        CommentCard {
            id: key,
            author: details.author.clone(),
            action: "opened this pull request".into(),
            created_at: details.created_at,
            edited: false,
            badges: Vec::new(),
            body: Some(body),
            reactions: Vec::new(),
            can_react: false,
            can_edit: details.viewer_can_update,
            can_delete: false,
            url: Some(details.url.clone()),
            editing,
            busy: self.pull_request.read(cx).is_busy(),
            compact: false,
        }
        .render(handler, window, cx)
    }

    fn render_issue_comment(
        &mut self,
        comment: &IssueComment,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let body = self.markdown.get(
            &comment.id,
            &comment.body,
            Some(self.language_registry.clone()),
            cx,
        );
        let target = EditTarget::IssueComment(comment.id.clone());
        let editing = match &self.editing {
            Some((editing_target, editor)) if editing_target == &target => Some(editor.clone()),
            _ => None,
        };
        let handler = self.comment_handler(
            target,
            comment.id.clone(),
            comment.body.clone(),
            Some(comment.url.clone()),
            cx,
        );
        CommentCard {
            id: comment.id.clone(),
            author: comment.author.clone(),
            action: "commented".into(),
            created_at: comment.created_at,
            edited: comment.last_edited_at.is_some(),
            badges: Vec::new(),
            body: Some(body),
            reactions: comment.reactions.clone(),
            can_react: comment.viewer_can_react,
            can_edit: comment.viewer_can_update,
            can_delete: comment.viewer_can_delete,
            url: Some(comment.url.clone()),
            editing,
            busy: self.pull_request.read(cx).is_busy(),
            compact: false,
        }
        .render(handler, window, cx)
    }

    fn render_review(
        &mut self,
        review: &Review,
        threads: &[ReviewThread],
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (action, icon, color) = review_state_description(review.state);
        let target = EditTarget::ReviewBody(review.id.clone());
        let editing = match &self.editing {
            Some((editing_target, editor)) if editing_target == &target => Some(editor.clone()),
            _ => None,
        };
        let body = (!review.body.trim().is_empty() || editing.is_some()).then(|| {
            self.markdown.get(
                &review.id,
                &review.body,
                Some(self.language_registry.clone()),
                cx,
            )
        });
        let handler = self.comment_handler(
            target,
            review.id.clone(),
            review.body.clone(),
            Some(review.url.clone()),
            cx,
        );
        let card = CommentCard {
            id: review.id.clone(),
            author: review.author.clone(),
            action: action.into(),
            created_at: review.created_at,
            edited: false,
            badges: Vec::new(),
            body,
            reactions: Vec::new(),
            can_react: false,
            can_edit: review.viewer_can_update,
            can_delete: false,
            url: Some(review.url.clone()),
            editing,
            busy: self.pull_request.read(cx).is_busy(),
            compact: false,
        }
        .render(handler, window, cx);

        let thread_elements: Vec<AnyElement> = threads
            .iter()
            .map(|thread| self.render_timeline_thread(thread, window, cx))
            .collect();

        h_flex()
            .w_full()
            .items_start()
            .gap_2()
            .child(
                div()
                    .mt_2()
                    .flex_none()
                    .child(Icon::new(icon).size(IconSize::Small).color(color)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(card)
                    .children(thread_elements),
            )
            .into_any_element()
    }

    fn render_timeline_thread(
        &mut self,
        thread: &ReviewThread,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let clicked_thread = thread.clone();
        let line = thread.display_line();
        let start_line = thread.start_line.or(thread.original_start_line);
        let location = match (start_line, line) {
            (Some(start), Some(end)) if start < end => format!("{}:{start}–{end}", thread.path),
            (_, Some(line)) => format!("{}:{line}", thread.path),
            (_, None) => thread.path.to_string(),
        };
        let hunk = thread
            .comments
            .first()
            .map(|comment| {
                comment
                    .diff_hunk
                    .lines()
                    .rev()
                    .take(4)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        let comments: Vec<AnyElement> = thread
            .comments
            .iter()
            .map(|comment| {
                let body = self.markdown.get(
                    &comment.id,
                    &comment.body,
                    Some(self.language_registry.clone()),
                    cx,
                );
                let target = EditTarget::ReviewComment(comment.id.clone());
                let editing = match &self.editing {
                    Some((editing_target, editor)) if editing_target == &target => {
                        Some(editor.clone())
                    }
                    _ => None,
                };
                let handler = self.comment_handler(
                    target,
                    comment.id.clone(),
                    comment.body.clone(),
                    Some(comment.url.clone()),
                    cx,
                );
                let mut badges = Vec::new();
                if comment.is_pending() {
                    badges.push((SharedString::from("Pending"), Color::Warning));
                }
                CommentCard {
                    id: comment.id.clone(),
                    author: comment.author.clone(),
                    action: SharedString::default(),
                    created_at: comment.created_at,
                    edited: comment.last_edited_at.is_some(),
                    badges,
                    body: Some(body),
                    reactions: comment.reactions.clone(),
                    can_react: comment.viewer_can_react,
                    can_edit: comment.viewer_can_update,
                    can_delete: comment.viewer_can_delete,
                    url: Some(comment.url.clone()),
                    editing,
                    busy: false,
                    compact: true,
                }
                .render(handler, window, cx)
            })
            .collect();
        v_flex()
            .w_full()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .overflow_hidden()
            .child(
                h_flex()
                    .id(SharedString::from(format!("thread-header-{}", thread.id)))
                    .px_2()
                    .py_1()
                    .gap_1p5()
                    .bg(cx.theme().colors().element_background)
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_thread(&clicked_thread, window, cx)
                    }))
                    .child(
                        Icon::new(IconName::FileDiff)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(Label::new(location).size(LabelSize::Small).truncate())
                    .child(div().flex_1())
                    .when(thread.is_outdated, |this| {
                        this.child(
                            Label::new("Outdated")
                                .size(LabelSize::XSmall)
                                .color(Color::Warning),
                        )
                    })
                    .when(thread.is_resolved, |this| {
                        this.child(
                            Label::new("Resolved")
                                .size(LabelSize::XSmall)
                                .color(Color::Success),
                        )
                    }),
            )
            .when(!hunk.is_empty(), |this| {
                this.child(
                    div()
                        .px_2()
                        .py_1()
                        .bg(cx.theme().colors().editor_background)
                        .font_buffer(cx)
                        .text_xs()
                        .children(hunk.lines().map(|line| {
                            let color = if line.starts_with('+') {
                                Color::Created
                            } else if line.starts_with('-') {
                                Color::Deleted
                            } else {
                                Color::Muted
                            };
                            div().child(
                                Label::new(line.to_string())
                                    .size(LabelSize::XSmall)
                                    .color(color)
                                    .buffer_font(cx),
                            )
                        })),
                )
            })
            .when(!thread.is_resolved, |this| {
                this.child(v_flex().p_2().gap_2().children(comments))
            })
            .into_any_element()
    }

    fn render_commit(&self, commit: &TimelineCommit, _cx: &mut Context<Self>) -> AnyElement {
        let url = commit.url.clone();
        h_flex()
            .id(SharedString::from(format!("commit-{}", commit.oid)))
            .w_full()
            .pl_1()
            .gap_2()
            .child(
                Icon::new(IconName::GitCommit)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(avatar(
                commit
                    .author
                    .as_ref()
                    .and_then(|author| author.avatar_url.as_ref()),
                px(16.),
            ))
            .child(
                Label::new(commit.message_headline.clone())
                    .size(LabelSize::Small)
                    .truncate(),
            )
            .child(div().flex_1())
            .child(
                Button::new(
                    SharedString::from(format!("commit-link-{}", commit.oid)),
                    commit.abbreviated_oid.clone(),
                )
                .style(ButtonStyle::Subtle)
                .label_size(LabelSize::XSmall)
                .tooltip(Tooltip::text("Open Commit on GitHub"))
                .on_click(move |_, _, cx| cx.open_url(&url)),
            )
            .into_any_element()
    }

    fn render_event(&self, event: &TimelineEvent, cx: &mut Context<Self>) -> AnyElement {
        let (icon, color, text): (IconName, Color, String) = match &event.kind {
            TimelineEventKind::Merged { commit, into } => (
                IconName::PullRequest,
                Color::Custom(merged_color()),
                format!(
                    "merged commit {} into {into}",
                    commit.as_deref().unwrap_or("")
                ),
            ),
            TimelineEventKind::Closed => (IconName::XCircle, Color::Deleted, "closed this".into()),
            TimelineEventKind::Reopened => (
                IconName::PullRequest,
                Color::Created,
                "reopened this".into(),
            ),
            TimelineEventKind::ForcePushed { before, after } => (
                IconName::GitBranch,
                Color::Muted,
                format!(
                    "force-pushed from {} to {}",
                    before.as_deref().unwrap_or("?"),
                    after.as_deref().unwrap_or("?")
                ),
            ),
            TimelineEventKind::HeadRefDeleted { branch } => (
                IconName::GitBranch,
                Color::Muted,
                format!("deleted the {branch} branch"),
            ),
            TimelineEventKind::ReviewRequested { reviewer } => (
                IconName::Eye,
                Color::Muted,
                format!(
                    "requested a review from {}",
                    reviewer.as_deref().unwrap_or("someone")
                ),
            ),
            TimelineEventKind::ReadyForReview => (
                IconName::Eye,
                Color::Muted,
                "marked this pull request as ready for review".into(),
            ),
            TimelineEventKind::ConvertedToDraft => (
                IconName::Pencil,
                Color::Muted,
                "converted this pull request to a draft".into(),
            ),
            TimelineEventKind::Labeled { label } => (
                IconName::Plus,
                Color::Muted,
                format!("added the {} label", label.name),
            ),
            TimelineEventKind::Unlabeled { label } => (
                IconName::Dash,
                Color::Muted,
                format!("removed the {} label", label.name),
            ),
            TimelineEventKind::Assigned { assignee } => (
                IconName::Person,
                Color::Muted,
                match assignee {
                    Some(assignee) if assignee == &event.actor.login => "self-assigned this".into(),
                    Some(assignee) => format!("assigned {assignee}"),
                    None => "assigned someone".into(),
                },
            ),
            TimelineEventKind::Unassigned { assignee } => (
                IconName::Person,
                Color::Muted,
                format!("unassigned {}", assignee.as_deref().unwrap_or("someone")),
            ),
            TimelineEventKind::Renamed {
                previous_title,
                current_title,
            } => (
                IconName::Pencil,
                Color::Muted,
                format!("changed the title from \"{previous_title}\" to \"{current_title}\""),
            ),
            TimelineEventKind::CrossReferenced {
                number,
                title,
                is_pull_request,
                ..
            } => (
                IconName::Link,
                Color::Muted,
                format!(
                    "mentioned this in {} #{number} {title}",
                    if *is_pull_request {
                        "pull request"
                    } else {
                        "issue"
                    }
                ),
            ),
        };
        let link = match &event.kind {
            TimelineEventKind::CrossReferenced { url, .. } => Some(url.clone()),
            _ => None,
        };
        h_flex()
            .id(SharedString::from(format!("event-{}", event.id)))
            .w_full()
            .pl_1()
            .gap_2()
            .child(Icon::new(icon).size(IconSize::Small).color(color))
            .child(avatar(event.actor.avatar_url.as_ref(), px(16.)))
            .child(
                Label::new(event.actor.login.clone())
                    .size(LabelSize::Small)
                    .weight(FontWeight::SEMIBOLD),
            )
            .child(
                Label::new(text)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            )
            .child(
                Label::new(format_timestamp(event.created_at))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
            .when_some(link, |this, link| {
                this.cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .on_click(move |_, _, cx| cx.open_url(&link))
            })
            .into_any_element()
    }

    fn render_timeline(
        &mut self,
        details: &PullRequestDetails,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut threads_by_review: HashMap<SharedString, Vec<ReviewThread>> = HashMap::default();
        for thread in &details.review_threads {
            if let Some(review_id) = thread
                .comments
                .first()
                .and_then(|comment| comment.review_id.clone())
            {
                threads_by_review
                    .entry(review_id)
                    .or_default()
                    .push(thread.clone());
            }
        }
        let mut elements = Vec::new();
        for item in &details.timeline {
            let element = match item {
                TimelineItem::Comment(comment) => self.render_issue_comment(comment, window, cx),
                TimelineItem::Review(review) => {
                    let threads = threads_by_review.remove(&review.id).unwrap_or_default();
                    if review.state == ReviewState::Commented
                        && review.body.trim().is_empty()
                        && threads.is_empty()
                    {
                        continue;
                    }
                    self.render_review(review, &threads, window, cx)
                }
                TimelineItem::Commit(commit) => self.render_commit(commit, cx),
                // GitHub records merged pull requests as closed too, but only shows the merge.
                TimelineItem::Event(event)
                    if details.state == PullRequestState::Merged
                        && event.kind == TimelineEventKind::Closed =>
                {
                    continue;
                }
                TimelineItem::Event(event) => self.render_event(event, cx),
            };
            elements.push(element);
        }
        elements
    }

    fn render_checks(
        &self,
        details: &PullRequestDetails,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let state = details.checks_state?;
        let (icon, color, _) = check_icon(state);
        let failed = details
            .checks
            .iter()
            .filter(|check| check.status == CheckStatus::Failure)
            .count();
        let pending = details
            .checks
            .iter()
            .filter(|check| check.status == CheckStatus::Pending)
            .count();
        let succeeded = details
            .checks
            .iter()
            .filter(|check| check.status == CheckStatus::Success)
            .count();
        let summary = match state {
            CheckStatus::Success => "All checks have passed".to_string(),
            CheckStatus::Failure => "Some checks were not successful".to_string(),
            CheckStatus::Pending => "Some checks haven't completed yet".to_string(),
            _ => "Checks finished".to_string(),
        };
        let detail = format!("{succeeded} successful, {failed} failing, {pending} in progress");
        let expanded = self.checks_expanded;
        let mut checks = details.checks.clone();
        checks.sort_by_key(|check| match check.status {
            CheckStatus::Failure => 0,
            CheckStatus::Pending => 1,
            CheckStatus::Success => 2,
            CheckStatus::Neutral => 3,
            CheckStatus::Skipped => 4,
        });
        Some(
            v_flex()
                .w_full()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    h_flex()
                        .id("checks-summary")
                        .p_2()
                        .gap_2()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.checks_expanded = !this.checks_expanded;
                            cx.notify();
                        }))
                        .child(Icon::new(icon).color(color))
                        .child(
                            v_flex()
                                .child(Label::new(summary).weight(FontWeight::SEMIBOLD))
                                .child(
                                    Label::new(detail)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                        .child(div().flex_1())
                        .child(
                            Label::new(if expanded { "Hide" } else { "Show All Checks" })
                                .size(LabelSize::Small)
                                .color(Color::Accent),
                        ),
                )
                .when(expanded, |this| {
                    this.child(Divider::horizontal())
                        .child(v_flex().p_1().children(checks.into_iter().enumerate().map(
                            |(index, check)| {
                                let (icon, color, _) = check_icon(check.status);
                                let url = check.url.clone();
                                h_flex()
                                    .id(("check", index))
                                    .px_1()
                                    .py_0p5()
                                    .gap_2()
                                    .child(Icon::new(icon).size(IconSize::Small).color(color))
                                    .child(
                                        Label::new(check.name.clone())
                                            .size(LabelSize::Small)
                                            .truncate(),
                                    )
                                    .when_some(check.description, |this, description| {
                                        this.child(
                                            Label::new(description)
                                                .size(LabelSize::XSmall)
                                                .color(Color::Muted)
                                                .truncate(),
                                        )
                                    })
                                    .child(div().flex_1())
                                    .when_some(url, |this, url| {
                                        this.child(
                                            Button::new(("check-details", index), "Details")
                                                .style(ButtonStyle::Subtle)
                                                .label_size(LabelSize::XSmall)
                                                .on_click(move |_, _, cx| cx.open_url(&url)),
                                        )
                                    })
                            },
                        )))
                })
                .into_any_element(),
        )
    }

    fn render_merge_box(&self, details: &PullRequestDetails, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.pull_request.read(cx).is_busy();
        match details.state {
            PullRequestState::Merged => {
                let can_delete_branch = details.head_ref_id.is_some() && details.viewer_can_update;
                return h_flex()
                    .w_full()
                    .p_2()
                    .gap_2()
                    .rounded_md()
                    .border_1()
                    .border_color(merged_color().opacity(0.6))
                    .child(Icon::new(IconName::PullRequest).color(Color::Custom(merged_color())))
                    .child(
                        Label::new(format!(
                            "Pull request successfully merged{}",
                            details
                                .merged_by
                                .as_ref()
                                .map(|actor| format!(" by {}", actor.login))
                                .unwrap_or_default()
                        ))
                        .weight(FontWeight::SEMIBOLD),
                    )
                    .child(div().flex_1())
                    .when(can_delete_branch, |this| {
                        this.child(
                            Button::new("delete-branch", "Delete Branch")
                                .style(ButtonStyle::Outlined)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_then(
                                        "Delete the pull request's branch?",
                                        None,
                                        "Delete Branch",
                                        |pull_request, cx| pull_request.delete_head_branch(cx),
                                        window,
                                        cx,
                                    )
                                })),
                        )
                    })
                    .into_any_element();
            }
            PullRequestState::Closed => {
                return h_flex()
                    .w_full()
                    .p_2()
                    .gap_2()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().status().deleted.opacity(0.6))
                    .child(Icon::new(IconName::XCircle).color(Color::Deleted))
                    .child(Label::new("This pull request is closed").weight(FontWeight::SEMIBOLD))
                    .into_any_element();
            }
            PullRequestState::Open | PullRequestState::Unknown => {}
        }

        let (status_icon, status_color, status_title, status_detail) = if details.is_draft {
            (
                IconName::Pencil,
                Color::Muted,
                "This pull request is still a work in progress",
                "Draft pull requests cannot be merged.",
            )
        } else if details.mergeable == Mergeable::Conflicting {
            (
                IconName::GitMergeConflict,
                Color::Conflict,
                "This branch has conflicts that must be resolved",
                "Resolve the conflicts locally or on GitHub, then push the result.",
            )
        } else {
            match details.merge_state_status {
                MergeStateStatus::Clean | MergeStateStatus::HasHooks => (
                    IconName::Check,
                    Color::Success,
                    "This branch has no conflicts with the base branch",
                    "Merging can be performed automatically.",
                ),
                MergeStateStatus::Behind => (
                    IconName::Warning,
                    Color::Warning,
                    "This branch is out-of-date with the base branch",
                    "Merge the latest changes from the base branch into this branch.",
                ),
                MergeStateStatus::Blocked => (
                    IconName::Lock,
                    Color::Warning,
                    "Merging is blocked",
                    "Required reviews or status checks have not been satisfied.",
                ),
                MergeStateStatus::Unstable => (
                    IconName::Warning,
                    Color::Warning,
                    "Some required checks are failing or pending",
                    "Merging may still be possible depending on branch protection rules.",
                ),
                MergeStateStatus::Dirty => (
                    IconName::GitMergeConflict,
                    Color::Conflict,
                    "Merging is blocked by conflicts",
                    "Resolve the conflicts before merging.",
                ),
                MergeStateStatus::Draft => (
                    IconName::Pencil,
                    Color::Muted,
                    "This pull request is still a work in progress",
                    "Draft pull requests cannot be merged.",
                ),
                MergeStateStatus::Unknown => (
                    IconName::Circle,
                    Color::Muted,
                    "Checking mergeability…",
                    "GitHub is still computing whether this branch can be merged.",
                ),
            }
        };

        let can_merge = !details.is_draft
            && details.mergeable != Mergeable::Conflicting
            && !matches!(
                details.merge_state_status,
                MergeStateStatus::Dirty | MergeStateStatus::Draft
            );
        let allowed_methods = self
            .repository_info
            .as_ref()
            .map(|info| info.allowed_merge_methods())
            .unwrap_or_default();
        let merge_method = self.merge_method;
        let decision = details.review_decision.and_then(review_decision_icon);
        let viewer_can_merge = self
            .repository_info
            .as_ref()
            .and_then(|info| info.viewer_permission.as_ref())
            .is_some_and(|permission| {
                matches!(permission.as_ref(), "ADMIN" | "MAINTAIN" | "WRITE")
            });
        let overview_handle = cx.entity().downgrade();

        v_flex()
            .w_full()
            .p_2()
            .gap_2()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .when_some(decision, |this, (icon, color, label)| {
                this.child(
                    h_flex()
                        .gap_2()
                        .child(Icon::new(icon).color(color))
                        .child(Label::new(label).weight(FontWeight::SEMIBOLD)),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(status_icon).color(status_color))
                    .child(
                        v_flex()
                            .child(Label::new(status_title).weight(FontWeight::SEMIBOLD))
                            .child(
                                Label::new(status_detail)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    ),
            )
            .when_some(details.auto_merge.clone(), |this, auto_merge| {
                this.child(
                    Label::new(format!(
                        "Auto-merge is enabled{}{}",
                        auto_merge
                            .enabled_by
                            .map(|actor| format!(" by {}", actor.login))
                            .unwrap_or_default(),
                        auto_merge
                            .merge_method
                            .map(|method| format!(" ({})", method.label()))
                            .unwrap_or_default()
                    ))
                    .size(LabelSize::Small)
                    .color(Color::Accent),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .when(details.is_draft && details.viewer_can_update, |this| {
                        this.child(
                            Button::new("ready-for-review", "Ready for Review")
                                .style(ButtonStyle::Filled)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let task = this.pull_request.update(cx, |pull_request, cx| {
                                        pull_request.set_draft(false, cx)
                                    });
                                    task.detach_and_notify_err(this.workspace.clone(), window, cx);
                                })),
                        )
                    })
                    .when(viewer_can_merge && !details.is_draft, |this| {
                        this.child(
                            Button::new(
                                "merge",
                                merge_method.map(|method| method.label()).unwrap_or("Merge"),
                            )
                            .style(ButtonStyle::Filled)
                            .disabled(!can_merge || busy || merge_method.is_none())
                            .on_click(cx.listener(|this, _, window, cx| this.merge(window, cx))),
                        )
                        .when(allowed_methods.len() > 1, |this_row| {
                            let this = overview_handle.clone();
                            this_row.child(
                                PopoverMenu::new("merge-method")
                                    .trigger_with_tooltip(
                                        IconButton::new(
                                            "merge-method-button",
                                            IconName::ChevronDown,
                                        )
                                        .icon_size(IconSize::Small),
                                        Tooltip::text("Choose Merge Method"),
                                    )
                                    .menu(move |window, cx| {
                                        let this = this.clone();
                                        let allowed_methods = allowed_methods.clone();
                                        Some(ContextMenu::build(
                                            window,
                                            cx,
                                            move |mut menu, _, _| {
                                                for method in allowed_methods {
                                                    let this = this.clone();
                                                    menu = menu.toggleable_entry(
                                                        method.label(),
                                                        Some(method) == merge_method,
                                                        ui::IconPosition::Start,
                                                        None,
                                                        move |_, cx| {
                                                            this.update(cx, |this, cx| {
                                                                this.merge_method = Some(method);
                                                                cx.notify();
                                                            })
                                                            .log_err();
                                                        },
                                                    );
                                                }
                                                menu
                                            },
                                        ))
                                    }),
                            )
                        })
                        .when(!details.is_cross_repository, |this| {
                            this.child(
                                Checkbox::new(
                                    "delete-branch-on-merge",
                                    ToggleState::from(self.delete_branch_on_merge),
                                )
                                .label("Delete branch after merge")
                                .on_click(cx.listener(
                                    |this, state: &ToggleState, _, cx| {
                                        this.delete_branch_on_merge = state.selected();
                                        cx.notify();
                                    },
                                )),
                            )
                        })
                    })
                    .when(
                        details.viewer_can_enable_auto_merge && details.auto_merge.is_none(),
                        |this| {
                            this.child(
                                Button::new("enable-auto-merge", "Enable Auto-Merge")
                                    .style(ButtonStyle::Outlined)
                                    .disabled(busy || merge_method.is_none())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let method = this.merge_method;
                                        let task =
                                            this.pull_request.update(cx, |pull_request, cx| {
                                                pull_request.set_auto_merge(method, cx)
                                            });
                                        task.detach_and_notify_err(
                                            this.workspace.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        },
                    )
                    .when(
                        details.viewer_can_disable_auto_merge && details.auto_merge.is_some(),
                        |this| {
                            this.child(
                                Button::new("disable-auto-merge", "Disable Auto-Merge")
                                    .style(ButtonStyle::Outlined)
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let task =
                                            this.pull_request.update(cx, |pull_request, cx| {
                                                pull_request.set_auto_merge(None, cx)
                                            });
                                        task.detach_and_notify_err(
                                            this.workspace.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        },
                    ),
            )
            .when(
                !viewer_can_merge && self.repository_info.is_some(),
                |this| {
                    this.child(
                        Label::new("You don't have permission to merge this pull request.")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                },
            )
            .into_any_element()
    }

    fn render_composer(&self, details: &PullRequestDetails, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.pull_request.read(cx).is_busy();
        let pending_review = details.pending_review.clone();
        let is_open = details.state == PullRequestState::Open;
        let can_review = !details.viewer_did_author && details.state == PullRequestState::Open;

        v_flex()
            .w_full()
            .gap_2()
            .when_some(pending_review.clone(), |this, review| {
                this.child(
                    h_flex()
                        .p_2()
                        .gap_2()
                        .rounded_md()
                        .bg(cx.theme().status().warning_background)
                        .child(Icon::new(IconName::Clock).color(Color::Warning))
                        .child(
                            Label::new(format!(
                                "You have a pending review with {} comment{}. Submit it to make your comments visible to others.",
                                review.comment_count,
                                if review.comment_count == 1 { "" } else { "s" }
                            ))
                            .size(LabelSize::Small),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("discard-review", "Discard Review")
                                .style(ButtonStyle::Subtle)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_then(
                                        "Discard your pending review?",
                                        Some("All pending comments will be deleted."),
                                        "Discard",
                                        |pull_request, cx| pull_request.discard_pending_review(cx),
                                        window,
                                        cx,
                                    )
                                })),
                        ),
                )
            })
            .child(render_comment_editor(&self.composer, cx))
            .child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .when(details.viewer_can_update, |this| {
                        this.child(if is_open {
                            Button::new("close-pull-request", "Close Pull Request")
                                .style(ButtonStyle::Subtle)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_then(
                                        "Close this pull request?",
                                        None,
                                        "Close",
                                        |pull_request, cx| pull_request.set_open(false, cx),
                                        window,
                                        cx,
                                    )
                                }))
                                .into_any_element()
                        } else if details.state == PullRequestState::Closed {
                            Button::new("reopen-pull-request", "Reopen Pull Request")
                                .style(ButtonStyle::Subtle)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let task = this
                                        .pull_request
                                        .update(cx, |pull_request, cx| pull_request.set_open(true, cx));
                                    task.detach_and_notify_err(this.workspace.clone(), window, cx);
                                }))
                                .into_any_element()
                        } else {
                            div().into_any_element()
                        })
                        .when(is_open && !details.is_draft, |this| {
                            this.child(
                                Button::new("convert-to-draft", "Convert to Draft")
                                    .style(ButtonStyle::Subtle)
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let task = this.pull_request.update(cx, |pull_request, cx| {
                                            pull_request.set_draft(true, cx)
                                        });
                                        task.detach_and_notify_err(this.workspace.clone(), window, cx);
                                    })),
                            )
                        })
                    })
                    .child(div().flex_1())
                    .when(can_review, |this| {
                        this.child(
                            Button::new("request-changes", "Request Changes")
                                .style(ButtonStyle::Outlined)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_review(ReviewEvent::RequestChanges, window, cx)
                                })),
                        )
                        .child(
                            Button::new("approve", "Approve")
                                .style(ButtonStyle::Outlined)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_review(ReviewEvent::Approve, window, cx)
                                })),
                        )
                    })
                    .map(|this| {
                        if pending_review.is_some() {
                            this.child(
                                Button::new("submit-review", "Submit Review")
                                    .style(ButtonStyle::Filled)
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_review(ReviewEvent::Comment, window, cx)
                                    })),
                            )
                        } else {
                            this.child(
                                Button::new("comment", "Comment")
                                    .style(ButtonStyle::Filled)
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_comment(window, cx)
                                    })),
                            )
                        }
                    }),
            )
            .into_any_element()
    }

    fn render_sidebar(
        &mut self,
        details: &PullRequestDetails,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let busy = self.pull_request.read(cx).is_busy();
        let can_update = details.viewer_can_update;
        let mut reviewers: Vec<AnyElement> = Vec::new();
        for review in details
            .latest_reviews
            .iter()
            .filter(|review| review.author.login != details.author.login)
        {
            let (_, icon, color) = review_state_description(review.state);
            reviewers.push(
                h_flex()
                    .gap_1p5()
                    .child(avatar(review.author.avatar_url.as_ref(), px(16.)))
                    .child(Label::new(review.author.login.clone()).size(LabelSize::Small))
                    .child(div().flex_1())
                    .child(Icon::new(icon).size(IconSize::XSmall).color(color))
                    .into_any_element(),
            );
        }
        for (index, request) in details.review_requests.iter().enumerate() {
            let (name, avatar_url) = match &request.reviewer {
                Reviewer::User(actor) => (actor.login.clone(), actor.avatar_url.clone()),
                Reviewer::Team { name } => (name.clone(), None),
            };
            let removable = matches!(request.reviewer, Reviewer::User(_)) && can_update;
            let login = name.clone();
            reviewers.push(
                h_flex()
                    .group("reviewer")
                    .gap_1p5()
                    .child(avatar(avatar_url.as_ref(), px(16.)))
                    .child(Label::new(name).size(LabelSize::Small))
                    .child(div().flex_1())
                    .child(
                        Icon::new(IconName::Clock)
                            .size(IconSize::XSmall)
                            .color(Color::Warning),
                    )
                    .when(removable, |this| {
                        this.child(
                            IconButton::new(("remove-reviewer", index), IconName::Close)
                                .shape(IconButtonShape::Square)
                                .icon_size(IconSize::XSmall)
                                .icon_color(Color::Muted)
                                .tooltip(Tooltip::text("Remove Review Request"))
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let login = login.clone();
                                    let task = this.pull_request.update(cx, |pull_request, cx| {
                                        pull_request.remove_review_request(login, cx)
                                    });
                                    task.detach_and_notify_err(this.workspace.clone(), window, cx);
                                })),
                        )
                    })
                    .into_any_element(),
            );
        }

        let assignees: Vec<AnyElement> = details
            .assignees
            .iter()
            .enumerate()
            .map(|(index, assignee)| {
                let login = assignee.login.clone();
                h_flex()
                    .gap_1p5()
                    .child(avatar(assignee.avatar_url.as_ref(), px(16.)))
                    .child(Label::new(assignee.login.clone()).size(LabelSize::Small))
                    .child(div().flex_1())
                    .when(can_update, |this| {
                        this.child(
                            IconButton::new(("remove-assignee", index), IconName::Close)
                                .shape(IconButtonShape::Square)
                                .icon_size(IconSize::XSmall)
                                .icon_color(Color::Muted)
                                .tooltip(Tooltip::text("Remove Assignee"))
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let task = this.pull_request.update(cx, |pull_request, cx| {
                                        pull_request.set_assignees(
                                            vec![login.to_string()],
                                            false,
                                            cx,
                                        )
                                    });
                                    task.detach_and_notify_err(this.workspace.clone(), window, cx);
                                })),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        let current_labels = details.labels.clone();
        let this_handle = cx.entity().downgrade();
        let available_labels = self.labels.clone();

        let sidebar_input = |kind: SidebarInput, this: &Self| -> Option<AnyElement> {
            match &this.sidebar_input {
                Some((input_kind, editor)) if *input_kind == kind => {
                    Some(render_comment_editor(editor, cx).into_any_element())
                }
                _ => None,
            }
        };
        let reviewer_input = sidebar_input(SidebarInput::Reviewer, self);
        let assignee_input = sidebar_input(SidebarInput::Assignee, self);

        v_flex()
            .w(px(240.))
            .flex_none()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(sidebar_header(
                        "Reviewers",
                        can_update.then(|| {
                            cx.listener(|this: &mut Self, _: &gpui::ClickEvent, window: &mut Window, cx: &mut Context<Self>| {
                                this.open_sidebar_input(SidebarInput::Reviewer, window, cx)
                            })
                        }),
                    ))
                    .children(reviewer_input)
                    .when(reviewers.is_empty(), |this| {
                        this.child(Label::new("No reviews").size(LabelSize::Small).color(Color::Muted))
                    })
                    .children(reviewers),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(sidebar_header(
                        "Assignees",
                        can_update.then(|| {
                            cx.listener(|this: &mut Self, _: &gpui::ClickEvent, window: &mut Window, cx: &mut Context<Self>| {
                                this.open_sidebar_input(SidebarInput::Assignee, window, cx)
                            })
                        }),
                    ))
                    .children(assignee_input)
                    .when(assignees.is_empty(), |this| {
                        this.child(Label::new("No one assigned").size(LabelSize::Small).color(Color::Muted))
                    })
                    .children(assignees),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .child(
                                Label::new("Labels")
                                    .size(LabelSize::Small)
                                    .weight(FontWeight::SEMIBOLD)
                                    .color(Color::Muted),
                            )
                            .child(div().flex_1())
                            .when(can_update, |this| {
                                let this_handle = this_handle.clone();
                                this.child(
                                    PopoverMenu::new("labels-menu")
                                        .trigger_with_tooltip(
                                            IconButton::new("edit-labels", IconName::Pencil)
                                                .shape(IconButtonShape::Square)
                                                .icon_size(IconSize::XSmall)
                                                .icon_color(Color::Muted),
                                            Tooltip::text("Edit Labels"),
                                        )
                                        .menu(move |window, cx| {
                                            this_handle
                                                .update(cx, |this, cx| this.load_labels(cx))
                                                .log_err();
                                            let this_handle = this_handle.clone();
                                            let current_labels = current_labels.clone();
                                            let available_labels = available_labels.clone();
                                            Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                                                let Some(available_labels) = available_labels else {
                                                    return menu.label("Loading labels…");
                                                };
                                                if available_labels.is_empty() {
                                                    return menu.label("No labels in this repository");
                                                }
                                                for label in available_labels {
                                                    let applied = current_labels
                                                        .iter()
                                                        .any(|current| current.name == label.name);
                                                    let this_handle = this_handle.clone();
                                                    let label_id = label.id.clone();
                                                    menu = menu.toggleable_entry(
                                                        label.name,
                                                        applied,
                                                        ui::IconPosition::Start,
                                                        None,
                                                        move |window, cx| {
                                                            let Some(label_id) = label_id.clone() else {
                                                                return;
                                                            };
                                                            this_handle
                                                                .update(cx, |this, cx| {
                                                                    let task = this.pull_request.update(cx, |pull_request, cx| {
                                                                        pull_request.set_labels(vec![label_id.to_string()], !applied, cx)
                                                                    });
                                                                    task.detach_and_notify_err(this.workspace.clone(), window, cx);
                                                                })
                                                                .log_err();
                                                        },
                                                    );
                                                }
                                                menu
                                            }))
                                        }),
                                )
                            }),
                    )
                    .child(Divider::horizontal())
                    .when(details.labels.is_empty(), |this| {
                        this.child(Label::new("None yet").size(LabelSize::Small).color(Color::Muted))
                    })
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1()
                            .children(details.labels.iter().map(label_chip)),
                    ),
            )
            .when_some(details.milestone.clone(), |this, milestone| {
                this.child(
                    v_flex()
                        .gap_1()
                        .child(section_header("Milestone"))
                        .child(Label::new(milestone).size(LabelSize::Small)),
                )
            })
            .into_any_element()
    }
}

fn branch_chip(name: String, cx: &App) -> impl IntoElement {
    div()
        .px_1()
        .rounded_sm()
        .bg(cx.theme().colors().element_background)
        .child(
            Label::new(name)
                .size(LabelSize::Small)
                .color(Color::Accent)
                .buffer_font(cx),
        )
}

fn sidebar_header(
    title: &'static str,
    on_add: Option<impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static>,
) -> impl IntoElement {
    v_flex()
        .gap_1()
        .child(
            h_flex()
                .child(
                    Label::new(title)
                        .size(LabelSize::Small)
                        .weight(FontWeight::SEMIBOLD)
                        .color(Color::Muted),
                )
                .child(div().flex_1())
                .when_some(on_add, |this, on_add| {
                    this.child(
                        IconButton::new(SharedString::from(format!("add-{title}")), IconName::Plus)
                            .shape(IconButtonShape::Square)
                            .icon_size(IconSize::XSmall)
                            .icon_color(Color::Muted)
                            .tooltip(Tooltip::text(format!("Add {title}")))
                            .on_click(on_add),
                    )
                }),
        )
        .child(Divider::horizontal())
}

impl Render for PullRequestOverview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pull_request = self.pull_request.read(cx);
        let details = pull_request.details().cloned();
        let error = pull_request.error().cloned();
        let is_loading = pull_request.is_loading();

        let content: AnyElement = match details {
            None => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(if let Some(error) = error {
                    Label::new(error).color(Color::Error).into_any_element()
                } else {
                    Label::new("Loading pull request…")
                        .color(Color::Muted)
                        .into_any_element()
                })
                .into_any_element(),
            Some(details) => {
                let header = self.render_header(&details, cx).into_any_element();
                let description = self.render_description(&details, window, cx);
                let timeline = self.render_timeline(&details, window, cx);
                let checks = self.render_checks(&details, cx);
                let merge_box = self.render_merge_box(&details, cx);
                let composer = self.render_composer(&details, cx);
                let sidebar = self.render_sidebar(&details, cx);
                div()
                    .id("pull-request-overview-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(1100.))
                            .mx_auto()
                            .p_4()
                            .gap_4()
                            .child(header)
                            .when_some(error, |this, error| {
                                this.child(
                                    Label::new(error).size(LabelSize::Small).color(Color::Error),
                                )
                            })
                            .child(Divider::horizontal())
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_start()
                                    .gap_6()
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_3()
                                            .child(description)
                                            .children(timeline)
                                            .child(Divider::horizontal())
                                            .children(checks)
                                            .child(merge_box)
                                            .child(composer),
                                    )
                                    .child(sidebar),
                            ),
                    )
                    .vertical_scrollbar_for(&self.scroll_handle, window, cx)
                    .into_any_element()
            }
        };

        v_flex()
            .key_context("PullRequestOverview")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .on_action(
                cx.listener(|this, _: &editor::actions::Newline, window, cx| {
                    if this
                        .sidebar_input
                        .as_ref()
                        .is_some_and(|(_, editor)| editor.focus_handle(cx).is_focused(window))
                    {
                        this.submit_sidebar_input(window, cx);
                    } else {
                        cx.propagate();
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &menu::Cancel, _, cx| {
                if this.sidebar_input.take().is_some() || this.editing.take().is_some() {
                    cx.notify();
                } else {
                    cx.propagate();
                }
            }))
            .when(is_loading, |this| {
                this.child(
                    div()
                        .h(px(2.))
                        .w_full()
                        .bg(cx.theme().colors().border_focused),
                )
            })
            .child(content)
    }
}

impl Item for PullRequestOverview {
    type Event = ();

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        let pull_request = self.pull_request.read(cx);
        Label::new(format!(
            "#{} {}",
            pull_request.number(),
            pull_request.title()
        ))
        .color(params.text_color())
        .truncate()
        .into_any_element()
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        let pull_request = self.pull_request.read(cx);
        format!("#{} {}", pull_request.number(), pull_request.title()).into()
    }

    fn tab_icon(&self, _window: &Window, cx: &App) -> Option<Icon> {
        let (icon, color) = match self.pull_request.read(cx).details() {
            Some(details) => crate::components::state_icon(details.state, details.is_draft),
            None => (IconName::PullRequest, Color::Muted),
        };
        Some(Icon::new(icon).color(color))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        let pull_request = self.pull_request.read(cx);
        Some(
            format!(
                "{} #{}: {}",
                pull_request.repository(),
                pull_request.number(),
                pull_request.title()
            )
            .into(),
        )
    }

    fn to_item_events(_: &Self::Event, _: &mut dyn FnMut(ItemEvent)) {}

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }
}
