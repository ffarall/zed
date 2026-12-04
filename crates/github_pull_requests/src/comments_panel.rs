//! Lists a pull request's review threads by file, like VS Code's Comments panel.

use std::{ops::Range, path::Path};

use anyhow::Result;
use collections::HashSet;
use editor::{Editor, EditorElement, EditorEvent, EditorStyle};
use gpui::{
    Action, AnyElement, App, AsyncWindowContext, ClickEvent, Context, Entity, EventEmitter,
    FocusHandle, Focusable, FontStyle, KeyContext, MouseButton, Pixels, Render, ScrollStrategy,
    SharedString, Subscription, Task, TextStyle, UniformListScrollHandle, WeakEntity, Window,
    actions, uniform_list,
};
use project::Project;
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::{
    ContextMenu, Disclosure, IconButtonShape, ListItem, ListItemSpacing, PopoverMenu, Tooltip,
    prelude::*, rems_from_px,
};
use util::ResultExt as _;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
    notifications::NotifyTaskExt as _,
};

use crate::{
    PullRequestsSettings, Refresh, SignIn,
    api::{RepositoryName, ReviewComment, ReviewThread},
    auth::AuthState,
    components::avatar,
    diff_view::{PullRequestDiff, RevealThread},
    overview::PullRequestOverview,
    panel::indent_spacer,
    pull_request::{PullRequest, PullRequestEvent},
    store::{PullRequestStore, PullRequestStoreEvent},
};

actions!(
    pull_requests,
    [
        /// Toggles focus on the panel listing the pull request's review comments.
        ToggleCommentsPanel,
    ]
);

type PullRequestKey = (RepositoryName, u64);

#[derive(Clone, Debug, PartialEq, Eq)]
enum CommentsEntry {
    File {
        path: SharedString,
        thread_count: usize,
    },
    Thread {
        thread_id: SharedString,
    },
    Reply {
        thread_id: SharedString,
        comment_index: usize,
    },
}

pub struct PullRequestCommentsPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    store: Option<Entity<PullRequestStore>>,
    focus_handle: FocusHandle,
    pub(crate) filter_editor: Entity<Editor>,
    /// The pull request of the last active pull request tab, shown instead of the checked out
    /// branch's.
    followed: Option<PullRequestKey>,
    /// The pull request of the active tab, when it's a pull request's overview or changes.
    active_tab: Option<PullRequestKey>,
    pull_request: Option<(Entity<PullRequest>, Vec<Subscription>)>,
    show_resolved: bool,
    show_outdated: bool,
    collapsed_files: HashSet<SharedString>,
    expanded_threads: HashSet<SharedString>,
    entries: Vec<CommentsEntry>,
    selected: Option<usize>,
    scroll_handle: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for PullRequestCommentsPanel {}

impl Focusable for PullRequestCommentsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// The pull request shown by the workspace's active tab.
fn active_pull_request(workspace: &Workspace, cx: &App) -> Option<PullRequestKey> {
    let item = workspace.active_item(cx)?;
    let pull_request = match item.downcast::<PullRequestDiff>() {
        Some(diff) => diff.read(cx).pull_request().clone(),
        None => item
            .downcast::<PullRequestOverview>()?
            .read(cx)
            .pull_request()
            .clone(),
    };
    let pull_request = pull_request.read(cx);
    Some((pull_request.repository().clone(), pull_request.number()))
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_string()
}

fn thread_location(thread: &ReviewThread) -> String {
    match (
        thread.start_line.or(thread.original_start_line),
        thread.display_line(),
    ) {
        (Some(start), Some(end)) if start < end => format!("Lines {start}–{end}"),
        (_, Some(line)) => format!("Line {line}"),
        (_, None) => "File".to_string(),
    }
}

fn thread_matches(thread: &ReviewThread, filter: &str) -> bool {
    let contains = |text: &str| text.to_lowercase().contains(filter);
    filter.is_empty()
        || contains(&thread.path)
        || thread
            .comments
            .iter()
            .any(|comment| contains(&comment.author.login) || contains(&comment.body))
}

impl PullRequestCommentsPanel {
    pub fn load(
        workspace: WeakEntity<Workspace>,
        cx: AsyncWindowContext,
    ) -> Task<Result<Entity<Self>>> {
        cx.spawn(async move |cx| {
            workspace.update_in(cx, |workspace, window, cx| {
                cx.new(|cx| Self::new(workspace, window, cx))
            })
        })
    }

    pub fn new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let store = PullRequestStore::for_project(&project, cx);
        let filter_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Filter comments…", window, cx);
            editor
        });
        let mut subscriptions =
            vec![
                cx.subscribe(&filter_editor, |this, _, event: &EditorEvent, cx| {
                    if matches!(event, EditorEvent::BufferEdited) {
                        this.update_entries(cx);
                    }
                }),
            ];
        if let Some(store) = &store {
            subscriptions.push(cx.subscribe(store, |this, _, event, cx| match event {
                PullRequestStoreEvent::ContextChanged | PullRequestStoreEvent::SessionChanged => {
                    this.pull_request = None;
                    this.update_pull_request(cx);
                }
                // Checking out another branch shows its pull request, unless a pull request
                // tab is active.
                PullRequestStoreEvent::CurrentBranchPullRequestChanged => {
                    this.followed = this.active_tab.clone();
                    this.update_pull_request(cx);
                }
                PullRequestStoreEvent::PullRequestsChanged => {}
            }));
            subscriptions.push(cx.observe(store, |_, _, cx| cx.notify()));
        }
        if let Some(workspace_handle) = workspace.weak_handle().upgrade() {
            subscriptions.push(cx.subscribe(
                &workspace_handle,
                |this, workspace, event: &workspace::Event, cx| {
                    if matches!(event, workspace::Event::ActiveItemChanged) {
                        this.active_tab = active_pull_request(workspace.read(cx), cx);
                        if this.active_tab.is_some() {
                            this.followed = this.active_tab.clone();
                            this.update_pull_request(cx);
                        }
                    }
                },
            ));
        }
        let active_tab = active_pull_request(workspace, cx);
        let mut this = Self {
            workspace: workspace.weak_handle(),
            project,
            store,
            focus_handle: cx.focus_handle(),
            filter_editor,
            followed: active_tab.clone(),
            active_tab,
            pull_request: None,
            show_resolved: true,
            show_outdated: true,
            collapsed_files: HashSet::default(),
            expanded_threads: HashSet::default(),
            entries: Vec::new(),
            selected: None,
            scroll_handle: UniformListScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        this.update_pull_request(cx);
        this
    }

    pub fn pull_request(&self) -> Option<&Entity<PullRequest>> {
        self.pull_request.as_ref().map(|(model, _)| model)
    }

    /// Shows the followed pull request or, when there's none, the checked out branch's.
    fn update_pull_request(&mut self, cx: &mut Context<Self>) {
        let key = self.followed.clone().or_else(|| {
            let current = self
                .store
                .as_ref()?
                .read(cx)
                .current_branch_pull_request()?;
            Some((current.repository.clone(), current.number))
        });
        let shown = self.pull_request().map(|model| {
            let model = model.read(cx);
            (model.repository().clone(), model.number())
        });
        if key != shown {
            self.pull_request = None;
            self.collapsed_files.clear();
            self.expanded_threads.clear();
            self.selected = None;
            if let (Some((repository, number)), Some(store)) = (key, self.store.clone())
                && store.read(cx).session(cx).is_some()
                && let Some(model) = store
                    .update(cx, |store, cx| store.pull_request(repository, number, cx))
                    .log_err()
            {
                let subscriptions = vec![
                    cx.subscribe(&model, |this, _, event, cx| match event {
                        PullRequestEvent::DetailsChanged => this.update_entries(cx),
                        PullRequestEvent::OperationStarted
                        | PullRequestEvent::OperationFinished => cx.notify(),
                        PullRequestEvent::FilesChanged => {}
                    }),
                    cx.observe(&model, |_, _, cx| cx.notify()),
                ];
                self.pull_request = Some((model, subscriptions));
            }
        }
        self.update_entries(cx);
    }

    fn thread<'a>(&self, thread_id: &str, cx: &'a App) -> Option<&'a ReviewThread> {
        self.pull_request()?
            .read(cx)
            .details()?
            .review_threads
            .iter()
            .find(|thread| thread.id.as_ref() == thread_id)
    }

    fn update_entries(&mut self, cx: &mut Context<Self>) {
        let selected_entry = self
            .selected
            .and_then(|index| self.entries.get(index).cloned());
        let filter = self.filter_editor.read(cx).text(cx).trim().to_lowercase();
        let mut entries = Vec::new();
        if let Some(details) = self
            .pull_request()
            .and_then(|model| model.read(cx).details())
        {
            let mut threads: Vec<&ReviewThread> = details
                .review_threads
                .iter()
                .filter(|thread| {
                    (self.show_resolved || !thread.is_resolved)
                        && (self.show_outdated || !thread.is_outdated)
                        && thread_matches(thread, &filter)
                })
                .collect();
            threads.sort_by(|a, b| {
                a.path
                    .cmp(&b.path)
                    .then_with(|| a.display_line().cmp(&b.display_line()))
            });
            for file_threads in threads.chunk_by(|a, b| a.path == b.path) {
                let Some(path) = file_threads.first().map(|thread| thread.path.clone()) else {
                    continue;
                };
                let collapsed = self.collapsed_files.contains(&path);
                entries.push(CommentsEntry::File {
                    path,
                    thread_count: file_threads.len(),
                });
                if collapsed {
                    continue;
                }
                for thread in file_threads {
                    entries.push(CommentsEntry::Thread {
                        thread_id: thread.id.clone(),
                    });
                    if self.expanded_threads.contains(&thread.id) {
                        entries.extend((1..thread.comments.len()).map(|comment_index| {
                            CommentsEntry::Reply {
                                thread_id: thread.id.clone(),
                                comment_index,
                            }
                        }));
                    }
                }
            }
        }
        self.entries = entries;
        self.selected = selected_entry
            .and_then(|selected| self.entries.iter().position(|entry| entry == &selected));
        cx.notify();
    }

    fn set_show_resolved(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_resolved = show;
        self.update_entries(cx);
    }

    fn set_show_outdated(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_outdated = show;
        self.update_entries(cx);
    }

    fn toggle_file(&mut self, path: SharedString, cx: &mut Context<Self>) {
        if !self.collapsed_files.remove(&path) {
            self.collapsed_files.insert(path);
        }
        self.update_entries(cx);
    }

    fn toggle_thread(&mut self, thread_id: SharedString, cx: &mut Context<Self>) {
        if !self.expanded_threads.remove(&thread_id) {
            self.expanded_threads.insert(thread_id);
        }
        self.update_entries(cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(model) = self.pull_request() {
            model.update(cx, |model, cx| model.refresh(cx));
        }
    }

    /// Opens the thread's file in a diff tab, moved to the thread. Like files opened from the
    /// pull requests panel, it's a preview tab when `allow_preview` is set.
    fn open_thread(
        &mut self,
        thread_id: SharedString,
        reply: bool,
        allow_preview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(store), Some(model)) = (self.store.clone(), self.pull_request()) else {
            return;
        };
        let Some(path) = self
            .thread(&thread_id, cx)
            .map(|thread| thread.path.clone())
        else {
            return;
        };
        let repository = model.read(cx).repository().clone();
        let number = model.read(cx).number();
        let target = RevealThread { thread_id, reply };
        crate::defer_workspace_update(&self.workspace, window, cx, move |workspace, window, cx| {
            PullRequestDiff::open_file(
                workspace,
                store,
                repository,
                number,
                path,
                allow_preview,
                Some(target),
                window,
                cx,
            );
        });
    }

    fn open_overview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(store), Some(model)) = (self.store.clone(), self.pull_request()) else {
            return;
        };
        let repository = model.read(cx).repository().clone();
        let number = model.read(cx).number();
        crate::defer_workspace_update(&self.workspace, window, cx, move |workspace, window, cx| {
            PullRequestOverview::open(workspace, store, repository, number, window, cx);
        });
    }

    fn set_resolved(
        &mut self,
        thread_id: SharedString,
        resolved: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = self.pull_request().cloned() else {
            return;
        };
        let task = model.update(cx, |model, cx| {
            model.set_thread_resolved(thread_id, resolved, cx)
        });
        task.detach_and_notify_err(self.workspace.clone(), window, cx);
    }

    /// Opens a thread or, for files, collapses or expands their threads. Threads open in a
    /// preview tab unless `allow_preview` is unset, as when they are double-clicked.
    fn activate_entry(
        &mut self,
        entry: CommentsEntry,
        allow_preview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match entry {
            CommentsEntry::File { path, .. } => self.toggle_file(path, cx),
            CommentsEntry::Thread { thread_id } | CommentsEntry::Reply { thread_id, .. } => {
                self.open_thread(thread_id, false, allow_preview, window, cx)
            }
        }
    }

    fn select_next(&mut self, _: &menu::SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        if self.entries.is_empty() {
            return;
        }
        let next = match self.selected {
            Some(index) => (index + 1).min(self.entries.len() - 1),
            None => 0,
        };
        self.select(next, cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.entries.is_empty() {
            return;
        }
        let previous = match self.selected {
            Some(index) => index.saturating_sub(1),
            None => self.entries.len() - 1,
        };
        self.select(previous, cx);
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected = Some(index);
        self.scroll_handle
            .scroll_to_item(index, ScrollStrategy::Center);
        cx.notify();
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(entry) = self
            .selected
            .and_then(|index| self.entries.get(index).cloned())
        {
            self.activate_entry(entry, true, window, cx);
        }
    }

    fn render_entries(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        range
            .filter_map(|index| {
                let entry = self.entries.get(index)?.clone();
                Some(self.render_entry(index, entry, cx))
            })
            .collect()
    }

    fn render_entry(
        &mut self,
        index: usize,
        entry: CommentsEntry,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let base = ListItem::new(("comments-entry", index))
            .spacing(ListItemSpacing::Sparse)
            // Indentation is drawn with a spacer so long rows don't overflow the panel.
            .indent_step_size(px(0.))
            .toggle_state(self.selected == Some(index))
            .on_click(cx.listener({
                let entry = entry.clone();
                move |this, event: &ClickEvent, window, cx| {
                    this.selected = Some(index);
                    this.activate_entry(entry.clone(), event.click_count() <= 1, window, cx);
                }
            }));
        let disclosure_slot = || div().flex_none().w(rems_from_px(22_f32));

        match entry {
            CommentsEntry::File { path, thread_count } => {
                let expanded = !self.collapsed_files.contains(&path);
                let file_path = Path::new(path.as_ref());
                let file_name = file_path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| path.to_string());
                let directory = file_path
                    .parent()
                    .map(|parent| parent.to_string_lossy().to_string())
                    .filter(|parent| !parent.is_empty());
                base.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1p5()
                        .child(
                            disclosure_slot().child(
                                Disclosure::new(
                                    SharedString::from(format!("file-disclosure-{path}")),
                                    expanded,
                                )
                                .shape(IconButtonShape::Square)
                                .on_click(cx.listener({
                                    let path = path.clone();
                                    move |this, _, _, cx| this.toggle_file(path.clone(), cx)
                                })),
                            ),
                        )
                        .child(
                            Icon::new(IconName::File)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(Label::new(file_name).size(LabelSize::Small).truncate())
                        .when_some(directory, |this, directory| {
                            this.child(
                                Label::new(directory)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                        })
                        .child(div().flex_1())
                        .child(
                            Label::new(thread_count.to_string())
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        ),
                )
                .into_any_element()
            }
            CommentsEntry::Thread { thread_id } => {
                let Some(thread) = self.thread(&thread_id, cx).cloned() else {
                    return div().into_any_element();
                };
                let Some(first_comment) = thread.comments.first().cloned() else {
                    return div().into_any_element();
                };
                let reply_count = thread.comments.len().saturating_sub(1);
                let expanded = self.expanded_threads.contains(&thread.id);
                let busy = self
                    .pull_request()
                    .is_some_and(|model| model.read(cx).is_busy());
                let (status_icon, status_color) = if thread.is_resolved {
                    (IconName::Check, Color::Success)
                } else if thread.is_pending() {
                    (IconName::Chat, Color::Warning)
                } else {
                    (IconName::Chat, Color::Accent)
                };
                let element_id = |kind: &str| SharedString::from(format!("{kind}-{}", thread.id));

                let info = h_flex()
                    .gap_1p5()
                    .when(thread.is_pending(), |this| {
                        this.child(
                            Label::new("Pending")
                                .size(LabelSize::XSmall)
                                .color(Color::Warning),
                        )
                    })
                    .when(thread.is_outdated, |this| {
                        this.child(
                            Label::new("Outdated")
                                .size(LabelSize::XSmall)
                                .color(Color::Warning),
                        )
                    })
                    .when(reply_count > 0, |this| {
                        this.child(
                            Label::new(if reply_count == 1 {
                                "1 reply".to_string()
                            } else {
                                format!("{reply_count} replies")
                            })
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                        )
                    })
                    .child(
                        Label::new(thread_location(&thread))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    );

                let buttons = h_flex()
                    .gap_0p5()
                    .when(thread.viewer_can_reply, |this| {
                        this.child(
                            IconButton::new(element_id("reply"), IconName::ReplyArrowRight)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Reply"))
                                .on_click(cx.listener({
                                    let thread_id = thread.id.clone();
                                    move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.open_thread(thread_id.clone(), true, false, window, cx)
                                    }
                                })),
                        )
                    })
                    .when(!thread.is_resolved && thread.viewer_can_resolve, |this| {
                        this.child(
                            IconButton::new(element_id("resolve"), IconName::Check)
                                .icon_size(IconSize::Small)
                                .disabled(busy)
                                .tooltip(Tooltip::text("Resolve"))
                                .on_click(cx.listener({
                                    let thread_id = thread.id.clone();
                                    move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.set_resolved(thread_id.clone(), true, window, cx)
                                    }
                                })),
                        )
                    })
                    .when(thread.is_resolved && thread.viewer_can_unresolve, |this| {
                        this.child(
                            IconButton::new(element_id("unresolve"), IconName::Undo)
                                .icon_size(IconSize::Small)
                                .disabled(busy)
                                .tooltip(Tooltip::text("Unresolve"))
                                .on_click(cx.listener({
                                    let thread_id = thread.id.clone();
                                    move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.set_resolved(thread_id.clone(), false, window, cx)
                                    }
                                })),
                        )
                    })
                    .child(
                        IconButton::new(element_id("open-on-github"), IconName::ArrowUpRight)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Open on GitHub"))
                            .on_click({
                                let url = first_comment.url.clone();
                                move |_, _, cx| {
                                    cx.stop_propagation();
                                    cx.open_url(&url)
                                }
                            }),
                    );

                base.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1p5()
                        .child(indent_spacer(1))
                        .child(disclosure_slot().when(reply_count > 0, |this| {
                            this.child(
                                Disclosure::new(element_id("thread-disclosure"), expanded)
                                    .shape(IconButtonShape::Square)
                                    .on_click(cx.listener({
                                        let thread_id = thread.id.clone();
                                        move |this, _, _, cx| {
                                            this.toggle_thread(thread_id.clone(), cx)
                                        }
                                    })),
                            )
                        }))
                        .child(
                            Icon::new(status_icon)
                                .size(IconSize::XSmall)
                                .color(status_color),
                        )
                        .child(self.render_comment_summary(&first_comment, thread.is_resolved)),
                )
                .end_slot(info)
                .end_slot_on_hover(buttons)
                .into_any_element()
            }
            CommentsEntry::Reply {
                thread_id,
                comment_index,
            } => {
                let Some(thread) = self.thread(&thread_id, cx) else {
                    return div().into_any_element();
                };
                let Some(comment) = thread.comments.get(comment_index).cloned() else {
                    return div().into_any_element();
                };
                let is_resolved = thread.is_resolved;
                base.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1p5()
                        .child(indent_spacer(3))
                        .child(self.render_comment_summary(&comment, is_resolved)),
                )
                .when(comment.is_pending(), |this| {
                    this.end_slot(
                        Label::new("Pending")
                            .size(LabelSize::XSmall)
                            .color(Color::Warning),
                    )
                })
                .into_any_element()
            }
        }
    }

    /// The comment's author followed by the first line of its text.
    fn render_comment_summary(&self, comment: &ReviewComment, muted: bool) -> impl IntoElement {
        h_flex()
            .flex_1()
            .min_w_0()
            .gap_1p5()
            .child(avatar(comment.author.avatar_url.as_ref(), px(16.)))
            .child(
                div().flex_none().child(
                    Label::new(comment.author.login.clone())
                        .size(LabelSize::Small)
                        .when(muted, |label| label.color(Color::Muted)),
                ),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(first_line(&comment.body))
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                ),
            )
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let details = self
            .pull_request()
            .and_then(|model| model.read(cx).details());
        let title = details.map(|details| format!("#{} {}", details.number, details.title));
        let unresolved = details.map(|details| {
            details
                .review_threads
                .iter()
                .filter(|thread| !thread.is_resolved)
                .count()
        });
        let is_filtered = !self.show_resolved || !self.show_outdated;
        let show_resolved = self.show_resolved;
        let show_outdated = self.show_outdated;
        let panel = cx.weak_entity();

        h_flex()
            .h(px(32.))
            .px_2()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Icon::new(IconName::Chat)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .map(|this| match title {
                Some(title) => this.child(
                    h_flex()
                        .id("comments-pull-request")
                        .min_w_0()
                        .px_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .hover(|style| style.bg(cx.theme().colors().element_hover))
                        .tooltip(Tooltip::text("Open Pull Request"))
                        .on_click(cx.listener(|this, _, window, cx| this.open_overview(window, cx)))
                        .child(
                            Label::new(title)
                                .size(LabelSize::Small)
                                .weight(gpui::FontWeight::SEMIBOLD)
                                .truncate(),
                        ),
                ),
                None => this.child(Label::new("Comments").size(LabelSize::Small)),
            })
            .child(div().flex_1())
            .when_some(unresolved, |this, unresolved| {
                this.child(
                    div().flex_none().child(
                        Label::new(format!("{unresolved} unresolved"))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
                )
            })
            .child(
                PopoverMenu::new("comments-filter-menu")
                    .trigger_with_tooltip(
                        IconButton::new("comments-filter", IconName::Filter)
                            .icon_size(IconSize::Small)
                            .toggle_state(is_filtered),
                        Tooltip::text("Filter Comments"),
                    )
                    .anchor(gpui::Anchor::TopRight)
                    .menu(move |window, cx| {
                        let panel = panel.clone();
                        Some(ContextMenu::build(window, cx, move |menu, _, _| {
                            let resolved_panel = panel.clone();
                            let outdated_panel = panel.clone();
                            menu.toggleable_entry(
                                "Show Resolved",
                                show_resolved,
                                IconPosition::Start,
                                None,
                                move |_, cx| {
                                    resolved_panel
                                        .update(cx, |panel, cx| {
                                            panel.set_show_resolved(!show_resolved, cx)
                                        })
                                        .log_err();
                                },
                            )
                            .toggleable_entry(
                                "Show Outdated",
                                show_outdated,
                                IconPosition::Start,
                                None,
                                move |_, cx| {
                                    outdated_panel
                                        .update(cx, |panel, cx| {
                                            panel.set_show_outdated(!show_outdated, cx)
                                        })
                                        .log_err();
                                },
                            )
                        }))
                    }),
            )
            .child(
                IconButton::new("comments-refresh", IconName::RotateCw)
                    .icon_size(IconSize::Small)
                    .disabled(self.pull_request.is_none())
                    .tooltip(Tooltip::for_action_title("Refresh", &Refresh))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
    }

    fn render_filter(&self, cx: &App) -> impl IntoElement {
        let settings = ThemeSettings::get_global(cx);
        let text_style = TextStyle {
            color: cx.theme().colors().text,
            font_family: settings.ui_font.family.clone(),
            font_features: settings.ui_font.features.clone(),
            font_fallbacks: settings.ui_font.fallbacks.clone(),
            font_size: rems(0.8125).into(),
            font_weight: settings.ui_font.weight,
            font_style: FontStyle::Normal,
            line_height: relative(1.3),
            ..Default::default()
        };
        h_flex()
            .px_2()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Icon::new(IconName::MagnifyingGlass)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(div().flex_1().child(EditorElement::new(
                &self.filter_editor,
                EditorStyle {
                    background: cx.theme().colors().panel_background,
                    local_player: cx.theme().players().local(),
                    text: text_style,
                    ..Default::default()
                },
            )))
    }

    /// Explains why no comments are listed, unless they can be.
    fn render_message(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Some(store) = &self.store else {
            return Some(render_notice(
                "GitHub pull requests are unavailable in this window.",
                Color::Muted,
            ));
        };
        let store = store.read(cx);
        if store.context().is_none() {
            return Some(render_notice(
                "Open a folder that contains a Git repository hosted on GitHub to see the review comments of its pull requests.",
                Color::Muted,
            ));
        }
        match store.auth_state(cx) {
            None | Some(AuthState::Loading) => {
                return Some(render_notice("Connecting to GitHub…", Color::Muted));
            }
            Some(AuthState::SignedOut { .. }) => {
                return Some(
                    v_flex()
                        .p_4()
                        .gap_2()
                        .child(
                            Label::new("Sign in to GitHub to see the review comments.")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            h_flex().child(
                                Button::new("comments-sign-in", "Sign In")
                                    .style(ButtonStyle::Filled)
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(SignIn.boxed_clone(), cx)
                                    }),
                            ),
                        )
                        .into_any_element(),
                );
            }
            Some(AuthState::SignedIn(_)) => {}
        }
        let Some(model) = self.pull_request() else {
            return Some(render_notice(
                "Open a pull request, or check out its branch, to see its review comments.",
                Color::Muted,
            ));
        };
        let model = model.read(cx);
        let details = model.details()?;
        if details.review_threads.is_empty() {
            return Some(render_notice("No review comments yet.", Color::Muted));
        }
        if self.entries.is_empty() {
            return Some(render_notice("No comments match the filter.", Color::Muted));
        }
        None
    }

    fn render_loading_state(&self, cx: &App) -> Option<AnyElement> {
        let model = self.pull_request()?.read(cx);
        if model.details().is_some() {
            return None;
        }
        Some(match model.error() {
            Some(error) => render_notice(error.clone(), Color::Error),
            None => render_notice("Loading…", Color::Muted),
        })
    }
}

fn render_notice(message: impl Into<SharedString>, color: Color) -> AnyElement {
    div()
        .p_4()
        .child(Label::new(message).size(LabelSize::Small).color(color))
        .into_any_element()
}

#[cfg(test)]
impl PullRequestCommentsPanel {
    /// Describes the listed rows, indented by depth.
    pub(crate) fn rows(&self, cx: &App) -> Vec<String> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                CommentsEntry::File { path, thread_count } => {
                    Some(format!("{path} ({thread_count})"))
                }
                CommentsEntry::Thread { thread_id } => {
                    let thread = self.thread(thread_id, cx)?;
                    let comment = thread.comments.first()?;
                    Some(format!(
                        "  {}: {} [{}]",
                        comment.author.login,
                        first_line(&comment.body),
                        thread_location(thread)
                    ))
                }
                CommentsEntry::Reply {
                    thread_id,
                    comment_index,
                } => {
                    let comment = self.thread(thread_id, cx)?.comments.get(*comment_index)?;
                    Some(format!(
                        "    {}: {}",
                        comment.author.login,
                        first_line(&comment.body)
                    ))
                }
            })
            .collect()
    }

    fn row_entry(&self, row: &str, cx: &App) -> CommentsEntry {
        let rows = self.rows(cx);
        let index = rows
            .iter()
            .position(|candidate| candidate == row)
            .unwrap_or_else(|| panic!("no row {row:?} in {rows:?}"));
        self.entries[index].clone()
    }

    /// Clicks a row described by [`Self::rows`].
    pub(crate) fn click_row(
        &mut self,
        row: &str,
        allow_preview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry = self.row_entry(row, cx);
        self.activate_entry(entry, allow_preview, window, cx);
    }

    /// Clicks the disclosure of a thread row described by [`Self::rows`].
    pub(crate) fn toggle_row(&mut self, row: &str, cx: &mut Context<Self>) {
        match self.row_entry(row, cx) {
            CommentsEntry::File { path, .. } => self.toggle_file(path, cx),
            CommentsEntry::Thread { thread_id } => self.toggle_thread(thread_id, cx),
            CommentsEntry::Reply { .. } => panic!("replies can't be expanded"),
        }
    }

    /// Clicks the Reply button of a thread row described by [`Self::rows`].
    pub(crate) fn reply_to_row(&mut self, row: &str, window: &mut Window, cx: &mut Context<Self>) {
        let CommentsEntry::Thread { thread_id } = self.row_entry(row, cx) else {
            panic!("{row:?} isn't a thread");
        };
        self.open_thread(thread_id, true, false, window, cx);
    }

    /// Clicks the Resolve or Unresolve button of a thread row described by [`Self::rows`].
    pub(crate) fn toggle_resolved_row(
        &mut self,
        row: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let CommentsEntry::Thread { thread_id } = self.row_entry(row, cx) else {
            panic!("{row:?} isn't a thread");
        };
        let resolved = self
            .thread(&thread_id, cx)
            .is_some_and(|thread| thread.is_resolved);
        self.set_resolved(thread_id, !resolved, window, cx);
    }

    pub(crate) fn set_filters(
        &mut self,
        show_resolved: bool,
        show_outdated: bool,
        cx: &mut Context<Self>,
    ) {
        self.show_resolved = show_resolved;
        self.show_outdated = show_outdated;
        self.update_entries(cx);
    }
}

impl Render for PullRequestCommentsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("PullRequestCommentsPanel");
        key_context.add("menu");

        let content: AnyElement = match self.render_message(cx) {
            Some(message) => message,
            None => match self.render_loading_state(cx) {
                Some(loading) => loading,
                None => uniform_list(
                    "pull-request-comments",
                    self.entries.len(),
                    cx.processor(|this, range: Range<usize>, window, cx| {
                        this.render_entries(range, window, cx)
                    }),
                )
                .flex_1()
                .size_full()
                .track_scroll(&self.scroll_handle)
                .into_any_element(),
            },
        };
        let has_threads = self
            .pull_request()
            .and_then(|model| model.read(cx).details())
            .is_some_and(|details| !details.review_threads.is_empty());

        v_flex()
            .id("pull-request-comments-panel")
            .key_context(key_context)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(|this, _: &Refresh, _, cx| this.refresh(cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if !this.filter_editor.focus_handle(cx).is_focused(window) {
                        window.focus(&this.focus_handle, cx);
                    }
                }),
            )
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .child(self.render_header(cx))
            .when(has_threads, |this| this.child(self.render_filter(cx)))
            .child(content)
    }
}

impl Panel for PullRequestCommentsPanel {
    fn persistent_name() -> &'static str {
        "PullRequestCommentsPanel"
    }

    fn panel_key() -> &'static str {
        "PullRequestCommentsPanel"
    }

    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        PullRequestsSettings::get_global(cx).comments_panel_dock
    }

    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        let fs = self.project.read(cx).fs().clone();
        settings::update_settings_file(fs, cx, move |settings, _| {
            settings
                .pull_requests
                .get_or_insert_default()
                .comments_panel
                .get_or_insert_default()
                .dock = Some(position.into())
        });
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        match self.position(window, cx) {
            DockPosition::Bottom => px(240.),
            DockPosition::Left | DockPosition::Right => px(360.),
        }
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        PullRequestsSettings::get_global(cx)
            .comments_panel_button
            .then_some(IconName::Chat)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Pull Request Comments")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleCommentsPanel)
    }

    fn hide_button_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings
                .pull_requests
                .get_or_insert_default()
                .comments_panel
                .get_or_insert_default()
                .button = Some(false);
        }))
    }

    fn activation_priority(&self) -> u32 {
        9
    }
}
