use std::{ops::Range, path::Path};

use anyhow::Result;
use collections::{HashMap, HashSet};
use editor::{Editor, EditorElement, EditorStyle};
use gpui::{
    Action, AnyElement, App, AsyncWindowContext, ClickEvent, ClipboardItem, Context, DismissEvent,
    Entity, EventEmitter, FocusHandle, Focusable, FontStyle, KeyContext, MouseButton,
    MouseDownEvent, Pixels, Point, Render, ScrollStrategy, SharedString, Subscription, Task,
    TextStyle, UniformListScrollHandle, WeakEntity, Window, actions, anchored, deferred,
    uniform_list,
};
use project::Project;
use settings::{Settings as _, SettingsStore};
use theme_settings::ThemeSettings;
use ui::{
    Checkbox, ContextMenu, Disclosure, ListItem, ListItemSpacing, PopoverMenu, ToggleState,
    Tooltip, prelude::*,
};
use util::ResultExt as _;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
    notifications::NotifyTaskExt as _,
};

use crate::{
    CheckoutDefaultBranch, CreatePullRequest, OpenCurrentBranchPullRequest, PullRequestsSettings,
    Refresh, SignIn, SignOut,
    api::{
        ChangedFile, FileChangeStatus, PullRequestSummary, RepositoryName, ViewedState,
        quote_search_term,
    },
    auth::AuthState,
    components::{avatar, check_icon, format_timestamp, review_decision_icon, state_icon},
    diff_view::PullRequestDiff,
    file_tree::{FileListEntry, file_list_entries, is_in_directory},
    overview::PullRequestOverview,
    pull_request::{PullRequest, PullRequestEvent},
    store::{PullRequestStore, PullRequestStoreEvent},
};

actions!(
    pull_requests,
    [
        /// Toggles focus on the GitHub pull requests panel.
        ToggleFocus,
        /// Toggles between showing a pull request's changed files nested in their folders and
        /// as a flat list.
        ToggleTreeView,
    ]
);

const PAGE_SIZE: u32 = 30;

type PullRequestKey = (RepositoryName, u64);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CategoryKind {
    LocalBranches,
    Query(String),
    Search(String),
}

enum CategoryState {
    Idle,
    Loading,
    Loaded {
        items: Vec<PullRequestSummary>,
        total: u64,
        cursor: Option<String>,
        has_next_page: bool,
        loading_more: bool,
    },
    Failed(SharedString),
}

pub(crate) struct Category {
    kind: CategoryKind,
    pub(crate) title: SharedString,
    expanded: bool,
    state: CategoryState,
    _task: Option<Task<()>>,
}

impl Category {
    fn new(title: &str, kind: CategoryKind, expanded: bool) -> Self {
        Self {
            kind,
            title: SharedString::from(title.to_string()),
            expanded,
            state: CategoryState::Idle,
            _task: None,
        }
    }

    pub(crate) fn items(&self) -> &[PullRequestSummary] {
        match &self.state {
            CategoryState::Loaded { items, .. } => items,
            _ => &[],
        }
    }
}

fn default_categories(cx: &App) -> Vec<Category> {
    let mut categories = vec![Category::new(
        "Local Pull Request Branches",
        CategoryKind::LocalBranches,
        true,
    )];
    for (label, query) in &PullRequestsSettings::get_global(cx).queries {
        // Listing every open pull request can be slow in large repositories.
        let expanded = query.trim() != "is:open";
        categories.push(Category::new(
            label,
            CategoryKind::Query(query.to_string()),
            expanded,
        ));
    }
    categories
}

/// Expands the variables VS Code supports in pull request queries and limits
/// the query to the repository unless it names its own scope.
pub(crate) fn expand_query(template: &str, user: &str, repository: &RepositoryName) -> String {
    let query = template
        .replace("${user}", user)
        .replace("${owner}", &repository.owner)
        .replace("${repository}", &repository.name);
    let has_scope = query.split_whitespace().any(|term| {
        ["repo:", "org:", "user:"]
            .iter()
            .any(|prefix| term.starts_with(prefix))
    });
    let mut terms = Vec::new();
    if !has_scope {
        terms.push(format!("repo:{repository}"));
    }
    if !query.split_whitespace().any(|term| term == "is:pr") {
        terms.push("is:pr".to_string());
    }
    terms.push(query);
    if !terms.iter().any(|term| term.contains("sort:")) {
        terms.push("sort:updated-desc".to_string());
    }
    terms.join(" ")
}

pub(crate) fn indent_spacer(level: usize) -> impl IntoElement {
    div().flex_none().w(px(level as f32 * 16.))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PanelEntry {
    Category(usize),
    PullRequest {
        category: usize,
        index: usize,
    },
    Description {
        category: usize,
        index: usize,
    },
    AllChanges {
        category: usize,
        index: usize,
    },
    Directory {
        category: usize,
        index: usize,
        path: SharedString,
        name: SharedString,
        depth: usize,
    },
    File {
        category: usize,
        index: usize,
        file_index: usize,
        depth: usize,
    },
    LoadingFiles {
        category: usize,
        index: usize,
    },
    LoadMore(usize),
    Message {
        category: usize,
        text: SharedString,
        is_error: bool,
    },
}

pub struct PullRequestsPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    store: Option<Entity<PullRequestStore>>,
    focus_handle: FocusHandle,
    pub(crate) search_editor: Entity<Editor>,
    pub(crate) categories: Vec<Category>,
    expanded_pull_requests: HashSet<PullRequestKey>,
    collapsed_directories: HashSet<(PullRequestKey, SharedString)>,
    tree_view: bool,
    models: HashMap<PullRequestKey, (Entity<PullRequest>, Subscription)>,
    entries: Vec<PanelEntry>,
    selected: Option<usize>,
    scroll_handle: UniformListScrollHandle,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    queries: Vec<(SharedString, SharedString)>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for PullRequestsPanel {}

impl Focusable for PullRequestsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl PullRequestsPanel {
    pub fn load(
        workspace: WeakEntity<Workspace>,
        cx: AsyncWindowContext,
    ) -> Task<Result<Entity<Self>>> {
        cx.spawn(async move |cx| {
            workspace.update_in(cx, |workspace, window, cx| {
                let workspace_handle = cx.entity().downgrade();
                let project = workspace.project().clone();
                cx.new(|cx| Self::new(workspace_handle, project, window, cx))
            })
        })
    }

    pub fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = PullRequestStore::for_project(&project, cx);
        let search_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search pull requests or enter #number…", window, cx);
            editor
        });
        let mut subscriptions = Vec::new();
        if let Some(store) = &store {
            subscriptions.push(cx.subscribe(store, |this, _, event, cx| match event {
                PullRequestStoreEvent::ContextChanged | PullRequestStoreEvent::SessionChanged => {
                    this.reset_categories(cx);
                }
                PullRequestStoreEvent::PullRequestsChanged => this.refresh(cx),
                PullRequestStoreEvent::CurrentBranchPullRequestChanged => {
                    this.reload_category_kind(&CategoryKind::LocalBranches, cx);
                    cx.notify();
                }
            }));
            subscriptions.push(cx.observe(store, |_, _, cx| cx.notify()));
        }
        subscriptions.push(cx.observe_global::<SettingsStore>(|this, cx| {
            let settings = PullRequestsSettings::get_global(cx);
            let queries = settings.queries.clone();
            let tree_view = settings.tree_view;
            if queries != this.queries {
                this.queries = queries;
                this.reset_categories(cx);
            }
            if tree_view != this.tree_view {
                this.tree_view = tree_view;
                this.update_entries(cx);
            }
        }));
        let mut this = Self {
            workspace,
            project,
            store,
            focus_handle: cx.focus_handle(),
            search_editor,
            categories: default_categories(cx),
            expanded_pull_requests: HashSet::default(),
            collapsed_directories: HashSet::default(),
            tree_view: PullRequestsSettings::get_global(cx).tree_view,
            models: HashMap::default(),
            entries: Vec::new(),
            selected: None,
            scroll_handle: UniformListScrollHandle::new(),
            context_menu: None,
            queries: PullRequestsSettings::get_global(cx).queries.clone(),
            _subscriptions: subscriptions,
        };
        this.reset_categories(cx);
        this
    }

    fn is_ready(&self, cx: &App) -> bool {
        self.store
            .as_ref()
            .is_some_and(|store| store.read(cx).session(cx).is_some())
    }

    fn reset_categories(&mut self, cx: &mut Context<Self>) {
        let search = self
            .categories
            .iter()
            .find(|category| matches!(category.kind, CategoryKind::Search(_)))
            .map(|category| (category.kind.clone(), category.title.clone()));
        let expanded: HashMap<CategoryKind, bool> = self
            .categories
            .iter()
            .map(|category| (category.kind.clone(), category.expanded))
            .collect();
        self.categories = default_categories(cx);
        for category in &mut self.categories {
            if let Some(expanded) = expanded.get(&category.kind) {
                category.expanded = *expanded;
            }
        }
        if let Some((kind, title)) = search {
            let mut category = Category::new(&title, kind, true);
            category.title = title;
            self.categories.insert(0, category);
        }
        self.models.clear();
        self.expanded_pull_requests.clear();
        if self.is_ready(cx) {
            for index in 0..self.categories.len() {
                if self.categories[index].expanded {
                    self.load_category(index, false, cx);
                }
            }
        }
        self.update_entries(cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if !self.is_ready(cx) {
            return;
        }
        for index in 0..self.categories.len() {
            if self.categories[index].expanded {
                self.load_category(index, false, cx);
            } else {
                self.categories[index].state = CategoryState::Idle;
            }
        }
        for (model, _) in self.models.values() {
            model.update(cx, |model, cx| model.refresh(cx));
        }
        if let Some(store) = &self.store {
            store.update(cx, |store, cx| {
                store.refresh_current_branch_pull_request(cx)
            });
        }
        self.update_entries(cx);
    }

    fn reload_category_kind(&mut self, kind: &CategoryKind, cx: &mut Context<Self>) {
        if let Some(index) = self
            .categories
            .iter()
            .position(|category| &category.kind == kind)
            && self.categories[index].expanded
            && self.is_ready(cx)
        {
            self.load_category(index, false, cx);
        }
    }

    fn query_for(&self, kind: &CategoryKind, cx: &App) -> Option<String> {
        let store = self.store.as_ref()?.read(cx);
        let context = store.context()?;
        let session = store.session(cx)?;
        let template = match kind {
            CategoryKind::LocalBranches => return None,
            CategoryKind::Query(template) | CategoryKind::Search(template) => template,
        };
        Some(expand_query(
            template,
            &session.viewer.login,
            &context.selected,
        ))
    }

    fn load_category(&mut self, index: usize, more: bool, cx: &mut Context<Self>) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let Some(category) = self.categories.get(index) else {
            return;
        };
        let kind = category.kind.clone();
        let cursor = match (&category.state, more) {
            (CategoryState::Loaded { cursor, .. }, true) => cursor.clone(),
            _ => None,
        };
        let task = match &kind {
            CategoryKind::LocalBranches => {
                let task = store.read(cx).local_pull_requests(cx);
                cx.background_spawn(async move {
                    task.await.map(|items| {
                        let total = items.len() as u64;
                        (items, total, None, false)
                    })
                })
            }
            CategoryKind::Query(_) | CategoryKind::Search(_) => {
                let Some(query) = self.query_for(&kind, cx) else {
                    return;
                };
                let task = store.read(cx).search(query, PAGE_SIZE, cursor, cx);
                cx.background_spawn(async move {
                    task.await.map(|page| {
                        (
                            page.pull_requests,
                            page.total_count,
                            page.end_cursor,
                            page.has_next_page,
                        )
                    })
                })
            }
        };

        let category = &mut self.categories[index];
        if more {
            if let CategoryState::Loaded { loading_more, .. } = &mut category.state {
                *loading_more = true;
            }
        } else if !matches!(category.state, CategoryState::Loaded { .. }) {
            category.state = CategoryState::Loading;
        }
        category._task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let Some(category) = this
                    .categories
                    .iter_mut()
                    .find(|category| category.kind == kind)
                else {
                    return;
                };
                match result {
                    Ok((mut items, total, cursor, has_next_page)) => {
                        if more
                            && let CategoryState::Loaded {
                                items: existing, ..
                            } = &mut category.state
                        {
                            let mut combined = std::mem::take(existing);
                            combined.append(&mut items);
                            items = combined;
                        }
                        category.state = CategoryState::Loaded {
                            items,
                            total,
                            cursor,
                            has_next_page,
                            loading_more: false,
                        };
                    }
                    Err(error) => {
                        category.state = CategoryState::Failed(format!("{error:#}").into());
                    }
                }
                this.update_entries(cx);
            })
            .log_err();
        }));
        self.update_entries(cx);
    }

    fn update_entries(&mut self, cx: &mut Context<Self>) {
        let selected_entry = self
            .selected
            .and_then(|index| self.entries.get(index).cloned());
        let mut entries = Vec::new();
        for (category_index, category) in self.categories.iter().enumerate() {
            entries.push(PanelEntry::Category(category_index));
            if !category.expanded {
                continue;
            }
            match &category.state {
                CategoryState::Idle | CategoryState::Loading => {
                    entries.push(PanelEntry::Message {
                        category: category_index,
                        text: "Loading…".into(),
                        is_error: false,
                    });
                }
                CategoryState::Failed(error) => {
                    entries.push(PanelEntry::Message {
                        category: category_index,
                        text: error.clone(),
                        is_error: true,
                    });
                }
                CategoryState::Loaded {
                    items,
                    has_next_page,
                    ..
                } => {
                    if items.is_empty() {
                        entries.push(PanelEntry::Message {
                            category: category_index,
                            text: "No pull requests".into(),
                            is_error: false,
                        });
                    }
                    for (index, item) in items.iter().enumerate() {
                        entries.push(PanelEntry::PullRequest {
                            category: category_index,
                            index,
                        });
                        let key = (item.repository.clone(), item.number);
                        if !self.expanded_pull_requests.contains(&key) {
                            continue;
                        }
                        entries.push(PanelEntry::Description {
                            category: category_index,
                            index,
                        });
                        entries.push(PanelEntry::AllChanges {
                            category: category_index,
                            index,
                        });
                        let files = self
                            .models
                            .get(&key)
                            .and_then(|(model, _)| model.read(cx).files());
                        let Some(files) = files else {
                            entries.push(PanelEntry::LoadingFiles {
                                category: category_index,
                                index,
                            });
                            continue;
                        };
                        let paths: Vec<&str> =
                            files.iter().map(|file| file.path.as_ref()).collect();
                        let is_collapsed = |path: &str| {
                            self.collapsed_directories
                                .contains(&(key.clone(), SharedString::from(path.to_string())))
                        };
                        entries.extend(
                            file_list_entries(&paths, self.tree_view, is_collapsed)
                                .into_iter()
                                .map(|entry| match entry {
                                    FileListEntry::Directory { path, name, depth } => {
                                        PanelEntry::Directory {
                                            category: category_index,
                                            index,
                                            path,
                                            name,
                                            depth,
                                        }
                                    }
                                    FileListEntry::File {
                                        index: file_index,
                                        depth,
                                    } => PanelEntry::File {
                                        category: category_index,
                                        index,
                                        file_index,
                                        depth,
                                    },
                                }),
                        );
                    }
                    if *has_next_page {
                        entries.push(PanelEntry::LoadMore(category_index));
                    }
                }
            }
        }
        self.entries = entries;
        self.selected = selected_entry
            .and_then(|selected| self.entries.iter().position(|entry| entry == &selected));
        cx.notify();
    }

    fn summary(&self, category: usize, index: usize) -> Option<&PullRequestSummary> {
        self.categories.get(category)?.items().get(index)
    }

    pub(crate) fn toggle_category(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(category) = self.categories.get_mut(index) else {
            return;
        };
        category.expanded = !category.expanded;
        let should_load = category.expanded && matches!(category.state, CategoryState::Idle);
        if should_load && self.is_ready(cx) {
            self.load_category(index, false, cx);
        }
        self.update_entries(cx);
    }

    pub fn toggle_pull_request(&mut self, category: usize, index: usize, cx: &mut Context<Self>) {
        let Some(summary) = self.summary(category, index).cloned() else {
            return;
        };
        let key = (summary.repository.clone(), summary.number);
        if !self.expanded_pull_requests.remove(&key) {
            self.expanded_pull_requests.insert(key.clone());
            self.ensure_model(&summary, cx);
        }
        self.update_entries(cx);
    }

    fn toggle_directory(
        &mut self,
        category: usize,
        index: usize,
        path: SharedString,
        cx: &mut Context<Self>,
    ) {
        let Some(summary) = self.summary(category, index) else {
            return;
        };
        let key = ((summary.repository.clone(), summary.number), path);
        if !self.collapsed_directories.remove(&key) {
            self.collapsed_directories.insert(key);
        }
        self.update_entries(cx);
    }

    fn toggle_tree_view(&mut self, _: &ToggleTreeView, _: &mut Window, cx: &mut Context<Self>) {
        let tree_view = PullRequestsSettings::get_global(cx).tree_view;
        let fs = self.project.read(cx).fs().clone();
        settings::update_settings_file(fs, cx, move |settings, _| {
            settings.pull_requests.get_or_insert_default().tree_view = Some(!tree_view);
        });
    }

    fn ensure_model(
        &mut self,
        summary: &PullRequestSummary,
        cx: &mut Context<Self>,
    ) -> Option<Entity<PullRequest>> {
        let key = (summary.repository.clone(), summary.number);
        if let Some((model, _)) = self.models.get(&key) {
            return Some(model.clone());
        }
        let store = self.store.clone()?;
        let model = store
            .update(cx, |store, cx| {
                store.pull_request(summary.repository.clone(), summary.number, cx)
            })
            .log_err()?;
        model.update(cx, |model, cx| model.ensure_files_loaded(cx));
        let subscription = cx.subscribe(&model, |this, model, event, cx| match event {
            PullRequestEvent::DetailsChanged => {
                model.update(cx, |model, cx| model.ensure_files_loaded(cx));
                this.update_entries(cx);
            }
            PullRequestEvent::FilesChanged => this.update_entries(cx),
            _ => {}
        });
        self.models.insert(key, (model.clone(), subscription));
        Some(model)
    }

    fn open_overview(
        &mut self,
        summary: &PullRequestSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let repository = summary.repository.clone();
        let number = summary.number;
        crate::defer_workspace_update(&self.workspace, window, cx, move |workspace, window, cx| {
            PullRequestOverview::open(workspace, store, repository, number, window, cx);
        });
    }

    fn open_changes(
        &mut self,
        summary: &PullRequestSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let repository = summary.repository.clone();
        let number = summary.number;
        crate::defer_workspace_update(&self.workspace, window, cx, move |workspace, window, cx| {
            PullRequestDiff::open(workspace, store, repository, number, None, window, cx);
        });
    }

    fn open_file_changes(
        &mut self,
        summary: &PullRequestSummary,
        path: SharedString,
        allow_preview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let repository = summary.repository.clone();
        let number = summary.number;
        crate::defer_workspace_update(&self.workspace, window, cx, move |workspace, window, cx| {
            PullRequestDiff::open_file(
                workspace,
                store,
                repository,
                number,
                path,
                allow_preview,
                None,
                window,
                cx,
            );
        });
    }

    fn model(&self, summary: &PullRequestSummary) -> Option<Entity<PullRequest>> {
        self.models
            .get(&(summary.repository.clone(), summary.number))
            .map(|(model, _)| model.clone())
    }

    fn set_files_viewed(
        &mut self,
        summary: &PullRequestSummary,
        paths: Vec<SharedString>,
        viewed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = self.model(summary) else {
            return;
        };
        let task = model.update(cx, |model, cx| model.set_files_viewed(paths, viewed, cx));
        task.detach_and_notify_err(self.workspace.clone(), window, cx);
    }

    /// Whether all, some or none of the files inside a folder are viewed.
    fn directory_viewed_state(
        &self,
        summary: &PullRequestSummary,
        directory: &str,
        cx: &App,
    ) -> ToggleState {
        let Some(model) = self.model(summary) else {
            return ToggleState::Unselected;
        };
        let (viewed, total) = model
            .read(cx)
            .files()
            .unwrap_or_default()
            .iter()
            .filter(|file| is_in_directory(&file.path, directory))
            .fold((0, 0), |(viewed, total), file| {
                let is_viewed = file.viewed_state == ViewedState::Viewed;
                (viewed + usize::from(is_viewed), total + 1)
            });
        if total > 0 && viewed == total {
            ToggleState::Selected
        } else if viewed == 0 {
            ToggleState::Unselected
        } else {
            ToggleState::Indeterminate
        }
    }

    /// Marks every file inside a folder as viewed or, when they all are, as not viewed.
    fn toggle_directory_viewed(
        &mut self,
        summary: &PullRequestSummary,
        directory: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let viewed = self.directory_viewed_state(summary, directory, cx) != ToggleState::Selected;
        let Some(model) = self.model(summary) else {
            return;
        };
        let paths: Vec<SharedString> = model
            .read(cx)
            .files()
            .unwrap_or_default()
            .iter()
            .filter(|file| {
                is_in_directory(&file.path, directory)
                    && (file.viewed_state == ViewedState::Viewed) != viewed
            })
            .map(|file| file.path.clone())
            .collect();
        if !paths.is_empty() {
            self.set_files_viewed(summary, paths, viewed, window, cx);
        }
    }

    fn checkout(
        &mut self,
        summary: &PullRequestSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = self.ensure_model(summary, cx) else {
            return;
        };
        crate::checkout_pull_request(model, self.workspace.clone(), window, cx);
    }

    /// Opens or toggles an entry. Files open in a preview tab unless `allow_preview` is unset,
    /// as when they are double-clicked.
    fn activate_entry(
        &mut self,
        entry: PanelEntry,
        allow_preview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match entry {
            PanelEntry::Category(index) => self.toggle_category(index, cx),
            PanelEntry::PullRequest { category, index } => {
                if let Some(summary) = self.summary(category, index).cloned() {
                    let key = (summary.repository.clone(), summary.number);
                    if !self.expanded_pull_requests.contains(&key) {
                        self.toggle_pull_request(category, index, cx);
                    }
                    self.open_overview(&summary, window, cx);
                }
            }
            PanelEntry::Description { category, index } => {
                if let Some(summary) = self.summary(category, index).cloned() {
                    self.open_overview(&summary, window, cx);
                }
            }
            PanelEntry::AllChanges { category, index } => {
                if let Some(summary) = self.summary(category, index).cloned() {
                    self.open_changes(&summary, window, cx);
                }
            }
            PanelEntry::Directory {
                category,
                index,
                path,
                ..
            } => self.toggle_directory(category, index, path, cx),
            PanelEntry::File {
                category,
                index,
                file_index,
                ..
            } => {
                if let Some(summary) = self.summary(category, index).cloned()
                    && let Some(path) = self.file(&summary, file_index, cx).map(|file| file.path)
                {
                    self.open_file_changes(&summary, path, allow_preview, window, cx);
                }
            }
            PanelEntry::LoadMore(category) => self.load_category(category, true, cx),
            PanelEntry::LoadingFiles { .. } | PanelEntry::Message { .. } => {}
        }
    }

    fn file(
        &self,
        summary: &PullRequestSummary,
        file_index: usize,
        cx: &App,
    ) -> Option<ChangedFile> {
        let (model, _) = self
            .models
            .get(&(summary.repository.clone(), summary.number))?;
        model.read(cx).files()?.get(file_index).cloned()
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

    pub(crate) fn submit_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.search_editor.read(cx).text(cx).trim().to_string();
        self.categories
            .retain(|category| !matches!(category.kind, CategoryKind::Search(_)));
        if text.is_empty() {
            self.update_entries(cx);
            return;
        }
        if let Some((repository, number)) = self.parse_pull_request_reference(&text, cx) {
            if let Some(store) = self.store.clone() {
                crate::defer_workspace_update(
                    &self.workspace,
                    window,
                    cx,
                    move |workspace, window, cx| {
                        PullRequestOverview::open(workspace, store, repository, number, window, cx);
                    },
                );
            }
            self.update_entries(cx);
            return;
        }
        let query = text
            .split_whitespace()
            .map(|term| {
                if term.contains(':') {
                    term.to_string()
                } else {
                    quote_search_term(term)
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        self.categories.insert(
            0,
            Category::new(
                &format!("Search: {text}"),
                CategoryKind::Search(query),
                true,
            ),
        );
        if self.is_ready(cx) {
            self.load_category(0, false, cx);
        }
        self.update_entries(cx);
    }

    fn parse_pull_request_reference(&self, text: &str, cx: &App) -> Option<PullRequestKey> {
        let store = self.store.as_ref()?.read(cx);
        let context = store.context()?;
        if let Ok(number) = text.trim_start_matches('#').parse::<u64>() {
            return Some((context.selected.clone(), number));
        }
        let url = url::Url::parse(text).ok()?;
        let mut segments = url.path_segments()?;
        let owner = segments.next()?;
        let name = segments.next()?;
        if segments.next()? != "pull" {
            return None;
        }
        let number = segments.next()?.parse().ok()?;
        Some((
            RepositoryName::new(owner.to_string(), name.to_string()),
            number,
        ))
    }

    fn deploy_context_menu(
        &mut self,
        position: Point<Pixels>,
        category: usize,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(summary) = self.summary(category, index).cloned() else {
            return;
        };
        let this = cx.entity().downgrade();
        let menu = ContextMenu::build(window, cx, move |menu, _, _| {
            let open_summary = summary.clone();
            let changes_summary = summary.clone();
            let checkout_summary = summary.clone();
            let url = summary.url.clone();
            let copy_url = summary.url.clone();
            let open_this = this.clone();
            let changes_this = this.clone();
            let checkout_this = this;
            menu.entry("Open Description", None, move |window, cx| {
                open_this
                    .update(cx, |this, cx| this.open_overview(&open_summary, window, cx))
                    .log_err();
            })
            .entry("View Changes", None, move |window, cx| {
                changes_this
                    .update(cx, |this, cx| {
                        this.open_changes(&changes_summary, window, cx)
                    })
                    .log_err();
            })
            .entry("Checkout", None, move |window, cx| {
                checkout_this
                    .update(cx, |this, cx| this.checkout(&checkout_summary, window, cx))
                    .log_err();
            })
            .separator()
            .entry("Open on GitHub", None, move |_, cx| cx.open_url(&url))
            .entry("Copy Link", None, move |_, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy_url.to_string()))
            })
        });
        window.focus(&menu.focus_handle(cx), cx);
        let subscription = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.context_menu.take();
            cx.notify();
        });
        self.context_menu = Some((menu, position, subscription));
        cx.notify();
    }

    fn render_entries(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        range
            .filter_map(|index| {
                let entry = self.entries.get(index)?.clone();
                Some(self.render_entry(index, entry, window, cx))
            })
            .collect()
    }

    fn render_entry(
        &mut self,
        index: usize,
        entry: PanelEntry,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = self.selected == Some(index);
        let base = ListItem::new(("pull-request-entry", index))
            .spacing(ListItemSpacing::Sparse)
            // Indentation is drawn with a spacer so long rows don't overflow the panel.
            .indent_step_size(px(0.))
            .toggle_state(selected)
            .on_click(cx.listener({
                let entry = entry.clone();
                move |this, event: &ClickEvent, window, cx| {
                    this.selected = Some(index);
                    this.activate_entry(entry.clone(), event.click_count() <= 1, window, cx);
                }
            }));

        match entry {
            PanelEntry::Category(category_index) => {
                let category = &self.categories[category_index];
                let count = match &category.state {
                    CategoryState::Loaded { total, .. } => Some(*total),
                    _ => None,
                };
                let is_loading = matches!(category.state, CategoryState::Loading);
                base.indent_level(0)
                    .child(indent_spacer(0))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1()
                            .child(
                                Disclosure::new(
                                    ("category-disclosure", category_index),
                                    category.expanded,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| this.toggle_category(category_index, cx),
                                )),
                            )
                            .child(
                                Label::new(category.title.clone())
                                    .size(LabelSize::Small)
                                    .weight(gpui::FontWeight::SEMIBOLD)
                                    .truncate(),
                            )
                            .child(div().flex_1())
                            .when(is_loading, |this| {
                                this.child(
                                    Icon::new(IconName::LoadCircle)
                                        .size(IconSize::XSmall)
                                        .color(Color::Muted),
                                )
                            })
                            .when_some(count, |this, count| {
                                this.child(
                                    Label::new(count.to_string())
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                            }),
                    )
                    .into_any_element()
            }
            PanelEntry::PullRequest { category, index } => {
                let Some(summary) = self.summary(category, index).cloned() else {
                    return div().into_any_element();
                };
                let key = (summary.repository.clone(), summary.number);
                let expanded = self.expanded_pull_requests.contains(&key);
                let is_current = self
                    .store
                    .as_ref()
                    .and_then(|store| store.read(cx).current_branch_pull_request().cloned())
                    .is_some_and(|current| {
                        current.number == summary.number && current.repository == summary.repository
                    });
                let (state_icon_name, state_color) = state_icon(summary.state, summary.is_draft);
                let tooltip_text: SharedString = format!(
                    "#{} {}\n{} wants to merge {} into {}\nUpdated {}",
                    summary.number,
                    summary.title,
                    summary.author.login,
                    summary.head_ref_name,
                    summary.base_ref_name,
                    format_timestamp(summary.updated_at)
                )
                .into();
                base.indent_level(1)
                    .child(indent_spacer(1))
                    .on_secondary_mouse_down(cx.listener(
                        move |this, event: &MouseDownEvent, window, cx| {
                            this.selected = Some(index);
                            this.deploy_context_menu(event.position, category, index, window, cx);
                            cx.stop_propagation();
                        },
                    ))
                    // The tooltip would cover the context menu deployed from this row.
                    .when(self.context_menu.is_none(), |item| {
                        item.tooltip(Tooltip::text(tooltip_text))
                    })
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1p5()
                            .child(
                                Disclosure::new(
                                    ("pull-request-disclosure", index * 1000 + category),
                                    expanded,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.toggle_pull_request(category, index, cx)
                                    },
                                )),
                            )
                            .child(avatar(summary.author.avatar_url.as_ref(), px(16.)))
                            .child(
                                Icon::new(state_icon_name)
                                    .size(IconSize::XSmall)
                                    .color(state_color),
                            )
                            .when(summary.is_draft, |this| {
                                this.child(
                                    Label::new("Draft")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                            })
                            .child(
                                div().flex_1().min_w_0().child(
                                    Label::new(summary.title.clone())
                                        .size(LabelSize::Small)
                                        .truncate(),
                                ),
                            )
                            .child(
                                h_flex()
                                    .flex_none()
                                    .gap_1()
                                    .when(is_current, |this| {
                                        this.child(
                                            Icon::new(IconName::GitBranch)
                                                .size(IconSize::XSmall)
                                                .color(Color::Accent),
                                        )
                                    })
                                    .when_some(
                                        summary.review_decision.and_then(review_decision_icon),
                                        |this, (icon, color, _)| {
                                            this.child(
                                                Icon::new(icon).size(IconSize::XSmall).color(color),
                                            )
                                        },
                                    )
                                    .when_some(summary.checks, |this, checks| {
                                        let (icon, color, _) = check_icon(checks);
                                        this.child(
                                            Icon::new(icon).size(IconSize::XSmall).color(color),
                                        )
                                    })
                                    .child(
                                        Label::new(format!("#{}", summary.number))
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
            PanelEntry::Description { .. } => base
                .indent_level(2)
                .child(indent_spacer(2))
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(
                            Icon::new(IconName::Info)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(Label::new("Description").size(LabelSize::Small)),
                )
                .into_any_element(),
            PanelEntry::AllChanges { category, index } => {
                let summary = self.summary(category, index);
                let label = summary
                    .map(|summary| {
                        format!(
                            "All Changes ({} {}, +{} −{})",
                            summary.changed_files,
                            if summary.changed_files == 1 {
                                "file"
                            } else {
                                "files"
                            },
                            summary.additions,
                            summary.deletions
                        )
                    })
                    .unwrap_or_else(|| "All Changes".to_string());
                base.indent_level(2)
                    .child(indent_spacer(2))
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::FileDiff)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(Label::new(label).size(LabelSize::Small)),
                    )
                    .into_any_element()
            }
            PanelEntry::Directory {
                category,
                index: pull_request_index,
                path,
                name,
                depth,
            } => {
                let Some(summary) = self.summary(category, pull_request_index).cloned() else {
                    return div().into_any_element();
                };
                let expanded = !self
                    .collapsed_directories
                    .contains(&((summary.repository.clone(), summary.number), path.clone()));
                let viewed_state = self.directory_viewed_state(&summary, &path, cx);
                let element_id = |kind: &str| {
                    SharedString::from(format!("{kind}-{category}-{pull_request_index}-{path}"))
                };
                let level = 3 + depth;
                base.indent_level(level)
                    .child(indent_spacer(level))
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1p5()
                            .child(
                                Disclosure::new(element_id("directory-disclosure"), expanded)
                                    .on_click(cx.listener({
                                        let path = path.clone();
                                        move |this, _, _, cx| {
                                            this.toggle_directory(
                                                category,
                                                pull_request_index,
                                                path.clone(),
                                                cx,
                                            )
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .id(element_id("directory-viewed"))
                                    .tooltip(Tooltip::text(
                                        if viewed_state == ToggleState::Selected {
                                            "Mark Folder as Not Viewed"
                                        } else {
                                            "Mark Folder as Viewed"
                                        },
                                    ))
                                    .child(
                                        Checkbox::new(
                                            element_id("directory-viewed-checkbox"),
                                            viewed_state,
                                        )
                                        .on_click(
                                            cx.listener(
                                                move |this, _: &ToggleState, window, cx| {
                                                    this.toggle_directory_viewed(
                                                        &summary, &path, window, cx,
                                                    );
                                                    cx.stop_propagation();
                                                },
                                            ),
                                        ),
                                    ),
                            )
                            .child(
                                Icon::new(if expanded {
                                    IconName::FolderOpen
                                } else {
                                    IconName::Folder
                                })
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                            )
                            .child(Label::new(name).size(LabelSize::Small).truncate()),
                    )
                    .into_any_element()
            }
            PanelEntry::File {
                category,
                index,
                file_index,
                depth,
            } => {
                let Some(summary) = self.summary(category, index).cloned() else {
                    return div().into_any_element();
                };
                let Some(file) = self.file(&summary, file_index, cx) else {
                    return div().into_any_element();
                };
                let path = Path::new(file.path.as_ref());
                let file_name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| file.path.to_string());
                // The tree shows each file below its folder instead.
                let directory = path
                    .parent()
                    .map(|parent| parent.to_string_lossy().to_string())
                    .filter(|parent| !self.tree_view && !parent.is_empty());
                let (status_label, status_color) = match file.status {
                    FileChangeStatus::Added | FileChangeStatus::Copied => ("A", Color::Created),
                    FileChangeStatus::Removed => ("D", Color::Deleted),
                    FileChangeStatus::Renamed => ("R", Color::Info),
                    _ => ("M", Color::Modified),
                };
                let viewed = file.viewed_state == ViewedState::Viewed;
                let level = 3 + depth;
                let checkbox_path = file.path.clone();
                base.indent_level(level)
                    .child(indent_spacer(level))
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex_none()
                                    .id(SharedString::from(format!(
                                        "viewed-{category}-{index}-{}",
                                        file.path
                                    )))
                                    .tooltip(Tooltip::text(if viewed {
                                        "Mark as Not Viewed"
                                    } else {
                                        "Mark as Viewed"
                                    }))
                                    .child(
                                        Checkbox::new(
                                            SharedString::from(format!(
                                                "viewed-checkbox-{category}-{index}-{}",
                                                file.path
                                            )),
                                            ToggleState::from(viewed),
                                        )
                                        .on_click(
                                            cx.listener(
                                                move |this, state: &ToggleState, window, cx| {
                                                    this.set_files_viewed(
                                                        &summary,
                                                        vec![checkbox_path.clone()],
                                                        state.selected(),
                                                        window,
                                                        cx,
                                                    );
                                                    cx.stop_propagation();
                                                },
                                            ),
                                        ),
                                    ),
                            )
                            .child(
                                Label::new(status_label)
                                    .size(LabelSize::XSmall)
                                    .color(status_color),
                            )
                            .child(
                                Label::new(file_name)
                                    .size(LabelSize::Small)
                                    .when(viewed, |label| label.color(Color::Muted))
                                    .truncate(),
                            )
                            .when_some(directory, |this, directory| {
                                this.child(
                                    Label::new(directory)
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted)
                                        .truncate(),
                                )
                            }),
                    )
                    .into_any_element()
            }
            PanelEntry::LoadingFiles { .. } => base
                .indent_level(3)
                .child(indent_spacer(3))
                .child(
                    Label::new("Loading files…")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element(),
            PanelEntry::LoadMore(category) => {
                let loading = matches!(
                    self.categories
                        .get(category)
                        .map(|category| &category.state),
                    Some(CategoryState::Loaded {
                        loading_more: true,
                        ..
                    })
                );
                base.indent_level(1)
                    .child(indent_spacer(1))
                    .child(
                        Label::new(if loading {
                            "Loading…"
                        } else {
                            "Load More…"
                        })
                        .size(LabelSize::Small)
                        .color(Color::Accent),
                    )
                    .into_any_element()
            }
            PanelEntry::Message { text, is_error, .. } => base
                .indent_level(1)
                .child(indent_spacer(1))
                .selectable(false)
                .child(
                    Label::new(text)
                        .size(LabelSize::Small)
                        .color(if is_error { Color::Error } else { Color::Muted })
                        .truncate(),
                )
                .into_any_element(),
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.as_ref().map(|store| store.read(cx));
        let context = store.and_then(|store| store.context().cloned());
        let session = store.and_then(|store| store.session(cx));
        let repositories: Vec<RepositoryName> = context
            .as_ref()
            .map(|context| {
                context
                    .remotes
                    .iter()
                    .map(|remote| remote.repository.clone())
                    .collect()
            })
            .unwrap_or_default();
        let selected = context.as_ref().map(|context| context.selected.clone());
        let store_handle = self.store.clone();

        let repository_label: AnyElement = match (&selected, repositories.len()) {
            (Some(selected), count) if count > 1 => PopoverMenu::new("repository-menu")
                .trigger(
                    Button::new("repository-button", selected.to_string())
                        .style(ButtonStyle::Subtle)
                        .label_size(LabelSize::Small)
                        .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                )
                .menu(move |window, cx| {
                    let repositories = repositories.clone();
                    let store_handle = store_handle.clone();
                    Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                        for repository in repositories {
                            let store_handle = store_handle.clone();
                            menu = menu.entry(repository.to_string(), None, move |_, cx| {
                                if let Some(store) = &store_handle {
                                    store.update(cx, |store, cx| {
                                        store.select_repository(repository.clone(), cx)
                                    });
                                }
                            });
                        }
                        menu
                    }))
                })
                .into_any_element(),
            (Some(selected), _) => Label::new(selected.to_string())
                .size(LabelSize::Small)
                .weight(gpui::FontWeight::SEMIBOLD)
                .truncate()
                .into_any_element(),
            (None, _) => Label::new("Pull Requests")
                .size(LabelSize::Small)
                .into_any_element(),
        };

        h_flex()
            .h(px(32.))
            .px_2()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Icon::new(IconName::Github)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(repository_label)
            .child(div().flex_1())
            .when(session.is_some(), |this| {
                this.child(
                    IconButton::new("toggle-tree-view", IconName::ListTree)
                        .icon_size(IconSize::Small)
                        .toggle_state(self.tree_view)
                        .tooltip(Tooltip::for_action_title(
                            if self.tree_view {
                                "View Files as List"
                            } else {
                                "View Files as Tree"
                            },
                            &ToggleTreeView,
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_tree_view(&ToggleTreeView, window, cx)
                        })),
                )
                .child(
                    IconButton::new("refresh", IconName::RotateCw)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::for_action_title("Refresh", &Refresh))
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                )
                .child(
                    IconButton::new("create-pull-request", IconName::Plus)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::for_action_title(
                            "Create Pull Request",
                            &CreatePullRequest,
                        ))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(CreatePullRequest.boxed_clone(), cx)
                        }),
                )
            })
            .when_some(session, |this, session| {
                let login = session.viewer.login.clone();
                let source = session.source.description();
                this.child(
                    PopoverMenu::new("account-menu")
                        .trigger_with_tooltip(
                            IconButton::new("account", IconName::Ellipsis)
                                .icon_size(IconSize::Small),
                            Tooltip::text(format!("Signed in as {login}")),
                        )
                        .menu(move |window, cx| {
                            let login = login.clone();
                            let source = source.clone();
                            Some(ContextMenu::build(window, cx, move |menu, _, _| {
                                menu.header(format!("Signed in as {login}"))
                                    .label(format!("Using {source}"))
                                    .separator()
                                    .action(
                                        "Open Pull Request for Current Branch",
                                        OpenCurrentBranchPullRequest.boxed_clone(),
                                    )
                                    .action(
                                        "Checkout Default Branch",
                                        CheckoutDefaultBranch.boxed_clone(),
                                    )
                                    .separator()
                                    .action("Sign In With a Different Token…", SignIn.boxed_clone())
                                    .action("Sign Out", SignOut.boxed_clone())
                            }))
                        }),
                )
            })
    }

    fn render_search(&self, cx: &App) -> impl IntoElement {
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
            .key_context("PullRequestsSearch")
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
                &self.search_editor,
                EditorStyle {
                    background: cx.theme().colors().panel_background,
                    local_player: cx.theme().players().local(),
                    text: text_style,
                    ..Default::default()
                },
            )))
    }

    fn render_message(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Some(store) = &self.store else {
            return Some(self.render_notice(
                "GitHub pull requests are unavailable in this window.",
                None,
                cx,
            ));
        };
        let store = store.read(cx);
        if store.context().is_none() {
            let has_repository = self.project.read(cx).active_repository(cx).is_some();
            let message = if has_repository {
                "The active repository has no GitHub remote. Add an `origin` or `upstream` remote that points at GitHub to browse its pull requests."
            } else {
                "Open a folder that contains a Git repository hosted on GitHub to review its pull requests."
            };
            return Some(self.render_notice(message, None, cx));
        }
        match store.auth_state(cx) {
            None | Some(AuthState::Loading) => {
                Some(self.render_notice("Connecting to GitHub…", None, cx))
            }
            Some(AuthState::SignedOut { error }) => Some(self.render_sign_in(error, cx)),
            Some(AuthState::SignedIn(_)) => None,
        }
    }

    fn render_notice(
        &self,
        message: &str,
        extra: Option<AnyElement>,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        v_flex()
            .p_4()
            .gap_2()
            .child(
                Label::new(message.to_string())
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .children(extra)
            .into_any_element()
    }

    fn render_sign_in(&self, error: Option<SharedString>, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .p_4()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(IconName::Github).size(IconSize::Medium))
                    .child(Label::new("Sign in to GitHub").weight(gpui::FontWeight::SEMIBOLD)),
            )
            .child(
                Label::new(
                    "Review, comment on, check out and merge pull requests without leaving Zed.",
                )
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .when_some(error, |this, error| {
                this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .child(
                Button::new("sign-in-with-token", "Sign In With a Personal Access Token")
                    .style(ButtonStyle::Filled)
                    .full_width()
                    .on_click(|_, window, cx| window.dispatch_action(SignIn.boxed_clone(), cx)),
            )
            .child(
                Button::new("retry-sign-in", "Retry Automatic Sign In")
                    .style(ButtonStyle::Subtle)
                    .full_width()
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(store) = &this.store {
                            let store = store.read(cx);
                            if let Some(context) = store.context() {
                                let host = context.host.clone();
                                store
                                    .auth()
                                    .clone()
                                    .update(cx, |auth, cx| auth.authenticate(host, cx));
                            }
                        }
                    })),
            )
            .child(
                Label::new(
                    "Zed also signs in automatically using the GITHUB_TOKEN or GH_TOKEN environment variables, or the GitHub CLI (`gh auth login`).",
                )
                .size(LabelSize::XSmall)
                .color(Color::Muted),
            )
            .into_any_element()
    }

    fn render_current_branch(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let store = self.store.as_ref()?.read(cx);
        store.session(cx)?;
        let context = store.context()?;
        let branch = context.current_branch.clone()?;
        let current = store.current_branch_pull_request().cloned();
        let default_branch = context
            .git_repository
            .read(cx)
            .snapshot()
            .remote_default_branch;
        let on_default_branch =
            crate::store::is_default_branch_name(&branch, default_branch.as_deref());
        let checking_out = store.checking_out();
        Some(
            h_flex()
                .px_2()
                .py_1()
                .gap_1p5()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Icon::new(IconName::GitBranch)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .child(
                    Label::new(branch)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted)
                        .truncate(),
                )
                .child(div().flex_1())
                .when_some(checking_out, |this, number| {
                    this.child(
                        Label::new(format!("Checking out #{number}…"))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                })
                .map(|this| match current {
                    Some(current) => this.child(
                        Button::new(
                            "current-branch-pull-request",
                            format!("#{}", current.number),
                        )
                        .style(ButtonStyle::Subtle)
                        .label_size(LabelSize::XSmall)
                        .tooltip(Tooltip::text(current.title.clone()))
                        .on_click(cx.listener(
                            move |this, _, window, cx| this.open_overview(&current, window, cx),
                        )),
                    ),
                    None if on_default_branch => this,
                    None => this.child(
                        Button::new("create-for-branch", "Create Pull Request")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(|_, window, cx| {
                                window.dispatch_action(CreatePullRequest.boxed_clone(), cx)
                            }),
                    ),
                })
                .into_any_element(),
        )
    }
}

#[cfg(test)]
impl PullRequestsPanel {
    /// Describes the rows of the expanded pull requests' changed files, indented by depth.
    pub(crate) fn file_rows(&self, cx: &App) -> Vec<String> {
        self.entries
            .iter()
            .filter_map(|entry| self.describe_file_row(entry, cx))
            .collect()
    }

    fn describe_file_row(&self, entry: &PanelEntry, cx: &App) -> Option<String> {
        match entry {
            PanelEntry::Directory {
                category,
                index,
                path,
                name,
                depth,
            } => {
                let summary = self.summary(*category, *index)?;
                let checkbox = match self.directory_viewed_state(summary, path, cx) {
                    ToggleState::Selected => "[x]",
                    ToggleState::Indeterminate => "[-]",
                    ToggleState::Unselected => "[ ]",
                };
                Some(format!("{}{checkbox} {name}/", "  ".repeat(*depth)))
            }
            PanelEntry::File {
                category,
                index,
                file_index,
                depth,
            } => {
                let summary = self.summary(*category, *index)?;
                let file = self.file(summary, *file_index, cx)?;
                let checkbox = if file.viewed_state == ViewedState::Viewed {
                    "[x]"
                } else {
                    "[ ]"
                };
                let name = if self.tree_view {
                    file.path.rsplit('/').next().unwrap_or_default().to_string()
                } else {
                    file.path.to_string()
                };
                Some(format!("{}{checkbox} {name}", "  ".repeat(*depth)))
            }
            _ => None,
        }
    }

    fn file_row(&self, row: &str, cx: &App) -> Option<PanelEntry> {
        self.entries
            .iter()
            .find(|entry| self.describe_file_row(entry, cx).as_deref() == Some(row))
            .cloned()
    }

    /// Clicks a row described by [`Self::file_rows`].
    pub(crate) fn click_file_row(
        &mut self,
        row: &str,
        allow_preview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry = self
            .file_row(row, cx)
            .unwrap_or_else(|| panic!("no row {row:?} in {:?}", self.file_rows(cx)));
        self.activate_entry(entry, allow_preview, window, cx);
    }

    /// Clicks the Viewed checkbox of a row described by [`Self::file_rows`].
    pub(crate) fn toggle_viewed_row(
        &mut self,
        row: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.file_row(row, cx) {
            Some(PanelEntry::File {
                category,
                index,
                file_index,
                ..
            }) => {
                let summary = self.summary(category, index).cloned();
                let file = summary
                    .as_ref()
                    .and_then(|summary| self.file(summary, file_index, cx));
                if let (Some(summary), Some(file)) = (summary, file) {
                    let viewed = file.viewed_state != ViewedState::Viewed;
                    self.set_files_viewed(&summary, vec![file.path], viewed, window, cx);
                }
            }
            Some(PanelEntry::Directory {
                category,
                index,
                path,
                ..
            }) => {
                if let Some(summary) = self.summary(category, index).cloned() {
                    self.toggle_directory_viewed(&summary, &path, window, cx);
                }
            }
            _ => panic!("no file or folder row {row:?} in {:?}", self.file_rows(cx)),
        }
    }
}

impl Render for PullRequestsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("PullRequestsPanel");
        key_context.add("menu");

        let message = self.render_message(cx);
        let content: AnyElement = match message {
            Some(message) => message,
            None => v_flex()
                .size_full()
                .child(self.render_search(cx))
                .children(self.render_current_branch(cx))
                .child(
                    uniform_list(
                        "pull-request-entries",
                        self.entries.len(),
                        cx.processor(|this, range: Range<usize>, window, cx| {
                            this.render_entries(range, window, cx)
                        }),
                    )
                    .flex_1()
                    .size_full()
                    .track_scroll(&self.scroll_handle),
                )
                .into_any_element(),
        };

        v_flex()
            .id("pull-requests-panel")
            .key_context(key_context)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(|this, _: &Refresh, _, cx| this.refresh(cx)))
            .on_action(cx.listener(Self::toggle_tree_view))
            .on_action(
                cx.listener(|this, _: &editor::actions::Newline, window, cx| {
                    this.submit_search(window, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if !this.search_editor.focus_handle(cx).is_focused(window) {
                        window.focus(&this.focus_handle, cx);
                    }
                }),
            )
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .child(self.render_header(cx))
            .child(content)
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(gpui::Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

impl Panel for PullRequestsPanel {
    fn persistent_name() -> &'static str {
        "PullRequestsPanel"
    }

    fn panel_key() -> &'static str {
        "PullRequestsPanel"
    }

    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        PullRequestsSettings::get_global(cx).dock
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        let fs = self.project.read(cx).fs().clone();
        settings::update_settings_file(fs, cx, move |settings, _| {
            settings.pull_requests.get_or_insert_default().dock = Some(position.into())
        });
    }

    fn default_size(&self, _: &Window, cx: &App) -> Pixels {
        PullRequestsSettings::get_global(cx).default_width
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        PullRequestsSettings::get_global(cx)
            .button
            .then_some(IconName::PullRequest)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("GitHub Pull Requests")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn hide_button_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings.pull_requests.get_or_insert_default().button = Some(false);
        }))
    }

    fn activation_priority(&self) -> u32 {
        8
    }
}
