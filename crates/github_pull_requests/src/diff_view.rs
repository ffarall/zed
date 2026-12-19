use std::{
    any::{Any, TypeId},
    cell::RefCell,
    mem,
    ops::Range,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result};
use buffer_diff::BufferDiff;
use collections::{HashMap, HashSet};
use editor::{
    Addon, Anchor, DiffStyleControls, Direction, Editor, EditorEvent, EditorSettings, MultiBuffer, RowInfo,
    SelectionEffects, SplittableEditor,
    display_map::{BlockPlacement, BlockProperties, BlockStyle, CustomBlockId},
    scroll::Autoscroll,
};
use gpui::{
    AnyElement, App, AppContext as _, AsyncWindowContext, ClipboardItem, Context, Entity, EntityId,
    EventEmitter, FocusHandle, Focusable, FontWeight, Render, SharedString, Subscription, Task,
    WeakEntity, Window, actions,
};
use language::{
    Buffer, BufferEvent, Capability, DiskState, LanguageRegistry, LineEnding, Point, ReplicaId,
    Rope, TextBuffer,
};
use multi_buffer::{MultiBufferRow, PathKey, ToPoint as _};
use project::{Project, ProjectItem, ProjectPath, WorktreeId, git_store::Repository};
use settings::Settings as _;
use ui::{Checkbox, IconButtonShape, ToggleState, Tooltip, prelude::*};
use util::{ResultExt as _, paths::PathStyle, rel_path::RelPath};
use workspace::{
    Item, ItemHandle as _, ItemNavHistory, Workspace,
    item::{ItemEvent, SaveOptions, TabContentParams},
    notifications::NotifyTaskExt as _,
    searchable::SearchableItemHandle,
};

use crate::{
    PullRequestsSettings,
    api::{
        ChangedFile, DiffSide, NewReviewThread, ReactionContent, RepositoryName, ReviewEvent,
        ReviewThread, ViewedState,
    },
    components::{
        CommentAction, CommentCard, MarkdownCache, new_comment_editor, render_comment_editor,
        suggestion_from_body,
    },
    file_tree::file_order,
    overview::PullRequestOverview,
    pull_request::{FileContents, PullRequest, PullRequestEvent},
    store::{PullRequestStore, PullRequestStoreEvent},
};

const FILE_SORT_PREFIX: u64 = 1;

const DIFF_UPDATE_DEBOUNCE: Duration = Duration::from_millis(250);

actions!(
    pull_requests,
    [
        /// Moves to the next review thread in the pull request's changes.
        GoToNextThread,
        /// Moves to the previous review thread in the pull request's changes.
        GoToPreviousThread,
        /// Moves to the next change in the pull request's diff.
        GoToNextChange,
        /// Moves to the previous change in the pull request's diff.
        GoToPreviousChange,
        /// Moves to the next changed file of the pull request.
        GoToNextFile,
        /// Moves to the previous changed file of the pull request.
        GoToPreviousFile,
    ]
);

struct PullRequestFile {
    path: Arc<RelPath>,
    worktree_id: WorktreeId,
    is_deleted: bool,
}

impl language::File for PullRequestFile {
    fn as_local(&self) -> Option<&dyn language::LocalFile> {
        None
    }

    fn disk_state(&self) -> DiskState {
        DiskState::Historic {
            was_deleted: self.is_deleted,
        }
    }

    fn path_style(&self, _: &App) -> PathStyle {
        PathStyle::Unix
    }

    fn path(&self) -> &Arc<RelPath> {
        &self.path
    }

    fn full_path(&self, _: &App) -> PathBuf {
        self.path.as_std_path().to_path_buf()
    }

    fn file_name<'a>(&'a self, _: &'a App) -> &'a str {
        self.path.file_name().unwrap_or_default()
    }

    fn worktree_id(&self, _: &App) -> WorktreeId {
        self.worktree_id
    }

    fn to_proto(&self, _: &App) -> language::proto::File {
        language::proto::File {
            worktree_id: self.worktree_id.to_proto(),
            entry_id: None,
            path: self.path.as_unix_str().to_string(),
            mtime: None,
            is_deleted: self.is_deleted,
            is_historic: true,
            is_private: false,
        }
    }

    fn is_private(&self) -> bool {
        false
    }

    fn can_open(&self) -> bool {
        false
    }
}

pub(crate) struct LoadedFile {
    pub(crate) file: ChangedFile,
    pub(crate) buffer: Entity<Buffer>,
    pub(crate) diff: Entity<BufferDiff>,
    base_text: Option<Arc<str>>,
    /// Whether `buffer` is the project's editable buffer for the file, rather than a read-only
    /// copy of the pull request's version.
    pub(crate) is_working_copy: bool,
}

/// Where the files of a checked out pull request are opened from, so they can be edited.
struct WorkingCopy {
    project: Entity<Project>,
    repository: Entity<Repository>,
}

impl WorkingCopy {
    async fn open_buffer(
        &self,
        path: &str,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<Entity<Buffer>>> {
        let open_buffer = cx.update(|_, cx| {
            let path = RelPath::from_unix_str(path).ok()?;
            let repo_path = git::repository::RepoPath::from_rel_path(path);
            let project_path = self
                .repository
                .read(cx)
                .repo_path_to_project_path(&repo_path, cx)?;
            Some(
                self.project
                    .update(cx, |project, cx| project.open_buffer(project_path, cx)),
            )
        })?;
        match open_buffer {
            Some(open_buffer) => Ok(Some(open_buffer.await?)),
            None => Ok(None),
        }
    }
}

/// A review thread to move to once a diff is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevealThread {
    pub thread_id: SharedString,
    /// Whether to also focus a reply to the thread.
    pub reply: bool,
}

/// The two editors of the split view. The unified view only has [`EditorSide::Rhs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EditorSide {
    Lhs,
    Rhs,
}

/// Maps the rows of one of the view's multibuffers to lines of the pull request's files.
#[derive(Default)]
pub(crate) struct RowMap {
    pub(crate) by_row: HashMap<u32, (language::BufferId, DiffSide, u32)>,
    pub(crate) right: HashMap<(language::BufferId, u32), u32>,
    pub(crate) left: HashMap<(language::BufferId, u32), u32>,
}

struct DiffLayout {
    rhs: RowMap,
    lhs: Option<RowMap>,
}

pub(crate) struct ThreadBlock {
    block_id: CustomBlockId,
    editor: WeakEntity<Editor>,
    pub(crate) view: Entity<ThreadView>,
    pub(crate) side: EditorSide,
    pub(crate) row: u32,
}

pub(crate) struct DraftBlock {
    block_id: CustomBlockId,
    pub(crate) editor: WeakEntity<Editor>,
    pub(crate) view: Entity<DraftView>,
}

/// The rows GitHub accepts review comments on, keyed by the buffer displaying them: a file's
/// buffer for its new version and its diff's base text buffer for its old version.
type CommentableRows = Rc<RefCell<HashMap<language::BufferId, Vec<Range<u32>>>>>;

/// GitHub only accepts review comments on the lines of a diff's hunks, which include this
/// many unchanged lines around each change.
const DIFF_CONTEXT_LINES: u32 = 3;

pub struct PullRequestDiff {
    workspace: WeakEntity<Workspace>,
    store: Entity<PullRequestStore>,
    pull_request: Entity<PullRequest>,
    project: Entity<Project>,
    language_registry: Arc<LanguageRegistry>,
    splittable: Entity<SplittableEditor>,
    /// The only file shown, when the view shows one file rather than all of the changes.
    single_file: Option<SharedString>,
    configured_lhs_editor: Option<WeakEntity<Editor>>,
    commentable_rows: CommentableRows,
    pub(crate) files: Vec<LoadedFile>,
    loaded_head: Option<SharedString>,
    loaded_from_working_copy: bool,
    working_copy_subscriptions: Vec<Subscription>,
    diff_updates: HashMap<language::BufferId, Task<()>>,
    loading: bool,
    load_error: Option<SharedString>,
    reveal_path: Option<SharedString>,
    pending_thread_reveal: Option<RevealThread>,
    pub(crate) thread_blocks: HashMap<SharedString, ThreadBlock>,
    pub(crate) drafts: Vec<DraftBlock>,
    hide_resolved: bool,
    review_composer: Option<Entity<Editor>>,
    _load_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<EditorEvent> for PullRequestDiff {}

impl Focusable for PullRequestDiff {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.splittable.focus_handle(cx)
    }
}

struct ReviewAddon {
    diff_view: WeakEntity<PullRequestDiff>,
}

impl Addon for ReviewAddon {
    fn to_any(&self) -> &dyn Any {
        self
    }

    fn render_buffer_header_controls(
        &self,
        _: &multi_buffer::ExcerptBoundaryInfo,
        buffer: &language::BufferSnapshot,
        _: &Window,
        cx: &App,
    ) -> Option<AnyElement> {
        let diff_view = self.diff_view.upgrade()?;
        diff_view
            .read(cx)
            .render_file_controls(&diff_view, buffer.remote_id(), cx)
    }
}

impl PullRequestDiff {
    /// Opens all of a pull request's changes, scrolled to a file when `reveal_path` is set.
    pub fn open(
        workspace: &mut Workspace,
        store: Entity<PullRequestStore>,
        repository: RepositoryName,
        number: u64,
        reveal_path: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if let Some(existing) = Self::find_open(workspace, &repository, number, None, cx) {
            workspace.activate_item(&existing, true, true, window, cx);
            if let Some(path) = reveal_path {
                existing.update(cx, |diff, cx| diff.reveal(path, window, cx));
            }
            return;
        }
        let Some(diff) = Self::create(
            workspace,
            store,
            repository,
            number,
            None,
            reveal_path,
            None,
            window,
            cx,
        ) else {
            return;
        };
        workspace.add_item_to_active_pane(Box::new(diff), None, true, window, cx);
    }

    /// Opens the changes of one file in their own tab, moved to `reveal_thread` when it's set.
    /// Like files opened from the project panel, the tab is a preview tab, replaced by the next
    /// one opened, when `allow_preview` is set.
    pub fn open_file(
        workspace: &mut Workspace,
        store: Entity<PullRequestStore>,
        repository: RepositoryName,
        number: u64,
        path: SharedString,
        allow_preview: bool,
        reveal_thread: Option<RevealThread>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if let Some(existing) = Self::find_open(workspace, &repository, number, Some(&path), cx) {
            if !allow_preview && let Some(pane) = workspace.pane_for(&existing) {
                pane.update(cx, |pane, cx| {
                    pane.unpreview_item_if_preview(existing.entity_id());
                    cx.notify();
                });
            }
            workspace.activate_item(&existing, true, true, window, cx);
            if let Some(target) = reveal_thread {
                existing.update(cx, |diff, cx| diff.reveal_thread(target, window, cx));
            }
            return;
        }
        let Some(diff) = Self::create(
            workspace,
            store,
            repository,
            number,
            Some(path),
            None,
            reveal_thread,
            window,
            cx,
        ) else {
            return;
        };
        let pane = workspace.active_pane().clone();
        pane.update(cx, |pane, cx| {
            let destination_index = if allow_preview {
                pane.replace_preview_item_id(diff.entity_id(), window, cx)
            } else {
                None
            };
            pane.add_item(Box::new(diff), true, true, destination_index, window, cx);
        });
    }

    fn find_open(
        workspace: &Workspace,
        repository: &RepositoryName,
        number: u64,
        single_file: Option<&SharedString>,
        cx: &App,
    ) -> Option<Entity<Self>> {
        workspace.items_of_type::<Self>(cx).find(|diff| {
            let diff = diff.read(cx);
            let pull_request = diff.pull_request.read(cx);
            pull_request.number() == number
                && pull_request.repository() == repository
                && diff.single_file.as_ref() == single_file
        })
    }

    fn create(
        workspace: &mut Workspace,
        store: Entity<PullRequestStore>,
        repository: RepositoryName,
        number: u64,
        single_file: Option<SharedString>,
        reveal_path: Option<SharedString>,
        reveal_thread: Option<RevealThread>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Option<Entity<Self>> {
        let pull_request =
            match store.update(cx, |store, cx| store.pull_request(repository, number, cx)) {
                Ok(pull_request) => pull_request,
                Err(error) => {
                    workspace.show_error(error, cx);
                    return None;
                }
            };
        let workspace_handle = cx.entity();
        let project = workspace.project().clone();
        Some(cx.new(|cx| {
            Self::new(
                workspace_handle,
                store,
                pull_request,
                project,
                single_file,
                reveal_path,
                reveal_thread,
                window,
                cx,
            )
        }))
    }

    fn new(
        workspace: Entity<Workspace>,
        store: Entity<PullRequestStore>,
        pull_request: Entity<PullRequest>,
        project: Entity<Project>,
        single_file: Option<SharedString>,
        reveal_path: Option<SharedString>,
        reveal_thread: Option<RevealThread>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let language_registry = project.read(cx).languages().clone();
        let multibuffer = cx.new(|cx| {
            // Read-only buffers stay read-only in a writable multibuffer, and the right editor
            // is read-only until the files are loaded from a checked out working copy.
            let mut multibuffer = MultiBuffer::new(Capability::ReadWrite);
            multibuffer.set_all_diff_hunks_expanded(cx);
            multibuffer
        });
        let splittable = cx.new(|cx| {
            let splittable = SplittableEditor::new(
                EditorSettings::get_global(cx).diff_view_style,
                multibuffer.clone(),
                project.clone(),
                workspace.clone(),
                window,
                cx,
            );
            splittable.set_diff_hunk_renderer(Some(Arc::new(editor::HiddenDiffHunkRenderer)), cx);
            splittable
        });
        let commentable_rows = CommentableRows::default();
        let rhs_editor = splittable.read(cx).rhs_editor().clone();
        let diff_view = cx.weak_entity();
        rhs_editor.update(cx, |editor, cx| {
            editor.set_read_only(true);
            editor.set_show_bookmarks(false, cx);
            editor.set_show_breakpoints(false, cx);
            editor.set_allow_git_diff_scrollbar_markers(true, cx);
            editor.register_addon(ReviewAddon {
                diff_view: diff_view.clone(),
            });
        });
        configure_review_gutter(
            &rhs_editor,
            EditorSide::Rhs,
            diff_view,
            commentable_rows.clone(),
            cx,
        );

        let subscriptions = vec![
            cx.subscribe_in(
                &pull_request,
                window,
                |this, _, event, window, cx| match event {
                    PullRequestEvent::DetailsChanged => {
                        this.ensure_loaded(window, cx);
                        this.sync_threads(cx);
                    }
                    PullRequestEvent::FilesChanged => this.ensure_loaded(window, cx),
                    PullRequestEvent::OperationStarted | PullRequestEvent::OperationFinished => {
                        cx.notify()
                    }
                },
            ),
            // Checking the pull request out, or switching away from it, changes whether its
            // files are loaded from the working copy.
            cx.subscribe_in(&store, window, |this, _, event, window, cx| {
                if matches!(
                    event,
                    PullRequestStoreEvent::ContextChanged
                        | PullRequestStoreEvent::CurrentBranchPullRequestChanged
                ) {
                    this.ensure_loaded(window, cx);
                }
            }),
            cx.subscribe(&splittable, |_, _, event: &EditorEvent, cx| {
                cx.emit(event.clone());
            }),
            // Splitting creates a new left editor, and unsplitting drops it.
            cx.observe(&splittable, |this, _, cx| this.sync_split_layout(cx)),
        ];

        let mut this = Self {
            workspace: workspace.downgrade(),
            store,
            pull_request,
            project,
            language_registry,
            splittable,
            single_file,
            configured_lhs_editor: None,
            commentable_rows,
            files: Vec::new(),
            loaded_head: None,
            loaded_from_working_copy: false,
            working_copy_subscriptions: Vec::new(),
            diff_updates: HashMap::default(),
            loading: false,
            load_error: None,
            reveal_path,
            pending_thread_reveal: reveal_thread,
            thread_blocks: HashMap::default(),
            drafts: Vec::new(),
            hide_resolved: false,
            review_composer: None,
            _load_task: None,
            _subscriptions: subscriptions,
        };
        this.ensure_loaded(window, cx);
        this
    }

    pub fn pull_request(&self) -> &Entity<PullRequest> {
        &self.pull_request
    }

    /// The only file shown, when the view shows one file rather than all of the changes.
    pub fn single_file(&self) -> Option<&SharedString> {
        self.single_file.as_ref()
    }

    /// The editor showing the new version of the files, or the whole diff when unified.
    pub fn rhs_editor(&self, cx: &App) -> Entity<Editor> {
        self.splittable.read(cx).rhs_editor().clone()
    }

    /// The editor showing the old version of the files, while the diff is split.
    pub fn lhs_editor(&self, cx: &App) -> Option<Entity<Editor>> {
        self.splittable.read(cx).lhs_editor().cloned()
    }

    fn side_editor(&self, side: EditorSide, cx: &App) -> Option<Entity<Editor>> {
        match side {
            EditorSide::Lhs => self.lhs_editor(cx),
            EditorSide::Rhs => Some(self.rhs_editor(cx)),
        }
    }

    fn ensure_loaded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pull_request = self.pull_request.read(cx);
        let Some(details) = pull_request.details() else {
            return;
        };
        let head = details.head_ref_oid.clone();
        let from_working_copy = self.store.read(cx).is_checked_out(details);
        if self.loading
            || (self.loaded_head.as_ref() == Some(&head)
                && self.loaded_from_working_copy == from_working_copy)
        {
            return;
        }
        let Some(files) = pull_request.files().map(|files| {
            files
                .iter()
                .filter(|file| {
                    self.single_file
                        .as_ref()
                        .is_none_or(|single_file| &file.path == single_file)
                })
                .cloned()
                .collect::<Vec<_>>()
        }) else {
            self.pull_request
                .update(cx, |pull_request, cx| pull_request.ensure_files_loaded(cx));
            return;
        };
        if pull_request.merge_base().is_none() {
            return;
        }

        self.loading = true;
        self.load_error = None;
        let contents = self.pull_request.update(cx, |pull_request, cx| {
            pull_request.load_file_contents(files, cx)
        });
        let worktree_id = self.worktree_id(cx);
        let working_copy = if from_working_copy {
            self.store.read(cx).context().map(|context| WorkingCopy {
                project: self.project.clone(),
                repository: context.git_repository.clone(),
            })
        } else {
            None
        };
        let language_registry = self.language_registry.clone();
        self._load_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let contents = contents.await?;
                let worktree_id = worktree_id.context("the project has no worktree")?;
                let mut loaded = Vec::with_capacity(contents.len());
                for content in contents {
                    loaded.push(
                        build_file(
                            content,
                            worktree_id,
                            working_copy.as_ref(),
                            &language_registry,
                            cx,
                        )
                        .await?,
                    );
                }
                anyhow::Ok(loaded)
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok(files) => {
                        this.loaded_head = Some(head);
                        this.loaded_from_working_copy = from_working_copy;
                        this.set_files(files, window, cx);
                        // The pull request may have been checked out or updated while loading.
                        this.ensure_loaded(window, cx);
                    }
                    Err(error) => {
                        this.load_error = Some(format!("{error:#}").into());
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn worktree_id(&self, cx: &App) -> Option<WorktreeId> {
        let store = self.store.read(cx);
        let project = self.project.read(cx);
        store
            .context()
            .and_then(|context| {
                project
                    .find_worktree(&context.work_directory, cx)
                    .map(|(worktree, _)| worktree.read(cx).id())
            })
            .or_else(|| {
                project
                    .worktrees(cx)
                    .next()
                    .map(|worktree| worktree.read(cx).id())
            })
    }

    fn set_files(&mut self, files: Vec<LoadedFile>, window: &mut Window, cx: &mut Context<Self>) {
        let blocks: Vec<_> = self
            .thread_blocks
            .drain()
            .map(|(_, block)| (block.editor, block.block_id))
            .chain(
                self.drafts
                    .drain(..)
                    .map(|draft| (draft.editor, draft.block_id)),
            )
            .collect();
        remove_editor_blocks(blocks, cx);
        let old_paths: Vec<PathKey> = self
            .files
            .iter()
            .map(|loaded| path_key(&loaded.file.path))
            .collect();
        let is_first_load = self.files.is_empty();
        for loaded in files.iter().filter(|loaded| loaded.is_working_copy) {
            // Edits made before the file was shown here shouldn't turn a preview tab into a
            // regular one.
            loaded
                .buffer
                .update(cx, |buffer, _| buffer.refresh_preview());
        }
        self.splittable.update(cx, |splittable, cx| {
            for path in old_paths {
                splittable.remove_excerpts_for_path(path, cx);
            }
            for loaded in &files {
                // Whole files are shown, like in VS Code, rather than only the changed hunks.
                let max_point = loaded.buffer.read(cx).max_point();
                splittable.update_excerpts_for_path(
                    path_key(&loaded.file.path),
                    loaded.buffer.clone(),
                    [Point::zero()..max_point],
                    0,
                    loaded.diff.clone(),
                    cx,
                );
            }
        });
        self.files = files;
        self.refresh_commentable_rows(cx);
        let from_working_copy = self.loaded_from_working_copy;
        self.rhs_editor(cx)
            .update(cx, |editor, _| editor.set_read_only(!from_working_copy));
        self.diff_updates.clear();
        self.working_copy_subscriptions = self
            .files
            .iter()
            .filter(|loaded| loaded.is_working_copy)
            .map(|loaded| {
                cx.subscribe(&loaded.buffer, |this, buffer, event, cx| {
                    if matches!(event, BufferEvent::Edited { .. } | BufferEvent::Reloaded) {
                        this.schedule_diff_update(buffer, cx);
                    }
                })
            })
            .collect();
        // Files edited while they were loading are diffed again.
        let stale_buffers: Vec<_> = self
            .files
            .iter()
            .filter(|loaded| {
                loaded.is_working_copy
                    && loaded.diff.read(cx).snapshot(cx).buffer_version()
                        != &loaded.buffer.read(cx).version()
            })
            .map(|loaded| loaded.buffer.clone())
            .collect();
        for buffer in stale_buffers {
            self.schedule_diff_update(buffer, cx);
        }
        if is_first_load {
            // Excerpts inserted into an empty multibuffer leave its cursor at the end, where
            // there would be no next thread or file to move to. The split view's left editor
            // follows the right one's cursor once this update completes, so moving its cursor
            // too would undo the moves to a revealed file or thread below.
            self.rhs_editor(cx).update(cx, |editor, cx| {
                let start = editor
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .anchor_before(Point::zero());
                editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                    selections.select_anchor_ranges([start..start])
                });
            });
        }
        self.sync_threads(cx);
        if let Some(path) = self.reveal_path.take() {
            self.reveal(path, window, cx);
        }
        if let Some(target) = self.pending_thread_reveal.take() {
            self.reveal_thread(target, window, cx);
        }
        cx.notify();
    }

    fn refresh_commentable_rows(&self, cx: &App) {
        let mut commentable_rows = HashMap::default();
        for loaded in &self.files {
            commentable_rows.extend(commentable_rows_for(&loaded.buffer, &loaded.diff, cx));
        }
        *self.commentable_rows.borrow_mut() = commentable_rows;
    }

    /// Recomputes a working copy file's diff after it's edited. Each update replaces the
    /// previous one, so only the latest edits are diffed.
    fn schedule_diff_update(&mut self, buffer: Entity<Buffer>, cx: &mut Context<Self>) {
        let buffer_id = buffer.read(cx).remote_id();
        let Some(loaded) = self.file_for_buffer(buffer_id, cx) else {
            return;
        };
        let diff = loaded.diff.clone();
        let base_text = loaded.base_text.clone();
        let update = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DIFF_UPDATE_DEBOUNCE).await;
            let update = diff.update(cx, |diff, cx| {
                let base_text_snapshot = diff.base_text(cx);
                diff.update_diff(
                    buffer.read(cx).text_snapshot(),
                    &base_text_snapshot,
                    base_text,
                    cx,
                )
            });
            let update = update.await;
            diff.update(cx, |diff, cx| {
                diff.set_snapshot(update, cx);
            });
            this.update(cx, |this, cx| {
                this.refresh_commentable_rows(cx);
                cx.notify();
            })
            .log_err();
        });
        self.diff_updates.insert(buffer_id, update);
    }

    fn reveal(&mut self, path: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let Some(loaded) = self.files.iter().find(|loaded| loaded.file.path == path) else {
            self.reveal_path = Some(path);
            return;
        };
        let buffer_id = loaded.buffer.read(cx).remote_id();
        let first_row = self
            .row_map(EditorSide::Rhs, cx)
            .by_row
            .iter()
            .filter(|(_, (id, _, _))| *id == buffer_id)
            .map(|(row, _)| *row)
            .min();
        if let Some(row) = first_row {
            self.select_row(
                EditorSide::Rhs,
                row,
                Autoscroll::top_relative(2.),
                window,
                cx,
            );
        }
    }

    /// Moves to a review thread and expands it. Threads that have no position in the diff,
    /// like outdated ones, leave the view where it is.
    pub(crate) fn reveal_thread(
        &mut self,
        target: RevealThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.loaded_head.is_none() {
            self.pending_thread_reveal = Some(target);
            return;
        }
        let is_resolved = self.pull_request.read(cx).details().is_some_and(|details| {
            details
                .review_threads
                .iter()
                .any(|thread| thread.id == target.thread_id && thread.is_resolved)
        });
        if self.hide_resolved && is_resolved {
            self.set_hide_resolved(false, cx);
        }
        let Some(block) = self.thread_blocks.get(&target.thread_id) else {
            return;
        };
        let (side, row, view) = (block.side, block.row, block.view.clone());
        self.select_row(side, row, Autoscroll::top_relative(4.), window, cx);
        view.update(cx, |view, cx| {
            if target.reply {
                view.start_reply(window, cx);
            } else {
                view.expand(cx);
            }
        });
    }

    fn select_row(
        &self,
        side: EditorSide,
        row: u32,
        autoscroll: Autoscroll,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(editor) = self.side_editor(side, cx) else {
            return;
        };
        editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let anchor = snapshot.anchor_before(Point::new(row, 0));
            editor.change_selections(
                SelectionEffects::scroll(autoscroll),
                window,
                cx,
                |selections| selections.select_anchor_ranges([anchor..anchor]),
            );
        });
        window.focus(&editor.focus_handle(cx), cx);
    }

    fn file_for_buffer(&self, buffer_id: language::BufferId, cx: &App) -> Option<&LoadedFile> {
        self.files
            .iter()
            .find(|loaded| loaded.buffer.read(cx).remote_id() == buffer_id)
    }

    pub(crate) fn row_map(&self, side: EditorSide, cx: &App) -> RowMap {
        let mut map = RowMap::default();
        let Some(editor) = self.side_editor(side, cx) else {
            return map;
        };
        let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
        // Lines of a file's old version are displayed from its diff's base text buffer.
        let mut displayed_by: HashMap<language::BufferId, (language::BufferId, DiffSide)> =
            HashMap::default();
        for loaded in &self.files {
            let buffer_id = loaded.buffer.read(cx).remote_id();
            let base_buffer_id = loaded.diff.read(cx).base_text_buffer().read(cx).remote_id();
            displayed_by.insert(buffer_id, (buffer_id, DiffSide::Right));
            displayed_by.insert(base_buffer_id, (buffer_id, DiffSide::Left));
        }
        for info in snapshot.row_infos(MultiBufferRow(0)) {
            let (Some(displayed_buffer_id), Some(line), Some(row)) =
                (info.buffer_id, info.buffer_row, info.multibuffer_row)
            else {
                continue;
            };
            let Some(&(buffer_id, diff_side)) = displayed_by.get(&displayed_buffer_id) else {
                continue;
            };
            let lookup = match diff_side {
                DiffSide::Left => &mut map.left,
                DiffSide::Right => &mut map.right,
            };
            if lookup.contains_key(&(buffer_id, line)) {
                continue;
            }
            lookup.insert((buffer_id, line), row.0);
            map.by_row.insert(row.0, (buffer_id, diff_side, line));
        }
        map
    }

    fn layout(&self, cx: &App) -> DiffLayout {
        DiffLayout {
            rhs: self.row_map(EditorSide::Rhs, cx),
            lhs: self
                .lhs_editor(cx)
                .map(|_| self.row_map(EditorSide::Lhs, cx)),
        }
    }

    /// Finds the editor and row displaying a zero-based line of a file.
    fn place(
        &self,
        layout: &DiffLayout,
        path: &str,
        side: DiffSide,
        line: u32,
        cx: &App,
    ) -> Option<(EditorSide, u32)> {
        let loaded = self
            .files
            .iter()
            .find(|loaded| loaded.file.path.as_ref() == path)?;
        let buffer_id = loaded.buffer.read(cx).remote_id();
        match (side, &layout.lhs) {
            (DiffSide::Right, _) => layout
                .rhs
                .right
                .get(&(buffer_id, line))
                .map(|row| (EditorSide::Rhs, *row)),
            (DiffSide::Left, Some(lhs)) => lhs
                .left
                .get(&(buffer_id, line))
                .map(|row| (EditorSide::Lhs, *row)),
            // The unified view only shows unchanged lines once, as lines of the new version.
            (DiffSide::Left, None) => layout
                .rhs
                .left
                .get(&(buffer_id, line))
                .or_else(|| {
                    let buffer = loaded.buffer.read(cx).text_snapshot();
                    let point = loaded
                        .diff
                        .read(cx)
                        .snapshot(cx)
                        .base_text_point_to_buffer_point(Point::new(line, 0), &buffer);
                    layout.rhs.right.get(&(buffer_id, point.row))
                })
                .map(|row| (EditorSide::Rhs, *row)),
        }
    }

    /// The row of the right editor aligned with a row of either editor, so that positions on
    /// both sides of the split view can be compared.
    fn aligned_rhs_row(
        &self,
        layout: &DiffLayout,
        side: EditorSide,
        row: u32,
        cx: &App,
    ) -> Option<u32> {
        match side {
            EditorSide::Rhs => Some(row),
            EditorSide::Lhs => {
                let &(buffer_id, _, line) = layout.lhs.as_ref()?.by_row.get(&row)?;
                let loaded = self.file_for_buffer(buffer_id, cx)?;
                let buffer = loaded.buffer.read(cx).text_snapshot();
                let point = loaded
                    .diff
                    .read(cx)
                    .snapshot(cx)
                    .base_text_point_to_buffer_point(Point::new(line, 0), &buffer);
                layout.rhs.right.get(&(buffer_id, point.row)).copied()
            }
        }
    }

    fn is_commentable(&self, loaded: &LoadedFile, side: DiffSide, line: u32, cx: &App) -> bool {
        let displayed_buffer_id = match side {
            DiffSide::Right => loaded.buffer.read(cx).remote_id(),
            DiffSide::Left => loaded.diff.read(cx).base_text_buffer().read(cx).remote_id(),
        };
        rows_contain(&self.commentable_rows, displayed_buffer_id, line)
    }

    fn sync_split_layout(&mut self, cx: &mut Context<Self>) {
        let lhs_editor = self.lhs_editor(cx);
        let lhs_editor_id = lhs_editor.as_ref().map(|editor| editor.entity_id());
        let configured_id = self
            .configured_lhs_editor
            .as_ref()
            .map(|editor| editor.entity_id());
        if lhs_editor_id == configured_id {
            return;
        }
        self.configured_lhs_editor = lhs_editor.as_ref().map(|editor| editor.downgrade());
        if let Some(lhs_editor) = &lhs_editor {
            lhs_editor.update(cx, |editor, cx| {
                editor.set_allow_git_diff_scrollbar_markers(true, cx)
            });
            configure_review_gutter(
                lhs_editor,
                EditorSide::Lhs,
                cx.weak_entity(),
                self.commentable_rows.clone(),
                cx,
            );
        }
        self.relayout_blocks(cx);
    }

    /// Moves threads and drafts to the editor displaying their lines in the current layout.
    fn relayout_blocks(&mut self, cx: &mut Context<Self>) {
        let drafts = mem::take(&mut self.drafts);
        let blocks: Vec<_> = self
            .thread_blocks
            .drain()
            .map(|(_, block)| (block.editor, block.block_id))
            .chain(
                drafts
                    .iter()
                    .map(|draft| (draft.editor.clone(), draft.block_id)),
            )
            .collect();
        remove_editor_blocks(blocks, cx);
        self.sync_threads(cx);
        for draft in drafts {
            self.insert_draft_block(draft.view, cx);
        }
    }

    fn sync_threads(&mut self, cx: &mut Context<Self>) {
        if self.files.is_empty() {
            return;
        }
        let Some(details) = self.pull_request.read(cx).details().cloned() else {
            return;
        };
        let layout = self.layout(cx);
        let mut desired = Vec::new();
        for thread in &details.review_threads {
            if self.hide_resolved && thread.is_resolved {
                continue;
            }
            // Outdated threads refer to an older version of the file, so like GitHub's file
            // view they are only listed in the description.
            let Some(line) = thread.line.and_then(|line| line.checked_sub(1)) else {
                continue;
            };
            if let Some((side, row)) = self.place(&layout, &thread.path, thread.diff_side, line, cx)
            {
                desired.push((thread.clone(), side, row));
            }
        }

        let rhs_editor_id = self.rhs_editor(cx).entity_id();
        let lhs_editor_id = self.lhs_editor(cx).map(|editor| editor.entity_id());
        let editor_id = |side: EditorSide| match side {
            EditorSide::Rhs => Some(rhs_editor_id),
            EditorSide::Lhs => lhs_editor_id,
        };
        let mut removed = Vec::new();
        self.thread_blocks.retain(|id, block| {
            let keep = desired.iter().any(|(thread, side, row)| {
                &thread.id == id
                    && *side == block.side
                    && *row == block.row
                    && editor_id(*side) == Some(block.editor.entity_id())
            });
            if !keep {
                removed.push((block.editor.clone(), block.block_id));
            }
            keep
        });
        remove_editor_blocks(removed, cx);

        for (thread, side, row) in desired {
            if let Some(block) = self.thread_blocks.get(&thread.id) {
                block
                    .view
                    .update(cx, |view, cx| view.set_thread(thread, cx));
                continue;
            }
            let Some(editor) = self.side_editor(side, cx) else {
                continue;
            };
            let id = thread.id.clone();
            let view = cx.new(|cx| {
                ThreadView::new(
                    thread,
                    self.pull_request.clone(),
                    self.workspace.clone(),
                    self.language_registry.clone(),
                    cx,
                )
            });
            let Some(block_id) = insert_block_below_row(&editor, row, view.clone(), cx) else {
                continue;
            };
            self.thread_blocks.insert(
                id,
                ThreadBlock {
                    block_id,
                    editor: editor.downgrade(),
                    view,
                    side,
                    row,
                },
            );
        }
    }

    pub(crate) fn start_draft(
        &mut self,
        side: EditorSide,
        range: Range<Anchor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pull_request.read(cx).details().is_none() {
            return;
        }
        let Some(editor) = self.side_editor(side, cx) else {
            return;
        };
        let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
        let start_row = range.start.to_point(&snapshot).row;
        let end_row = range.end.to_point(&snapshot).row;
        let row_map = self.row_map(side, cx);
        let Some(&(buffer_id, end_side, end_line)) = row_map.by_row.get(&end_row) else {
            return;
        };
        let Some(loaded) = self.file_for_buffer(buffer_id, cx) else {
            return;
        };
        if !self.is_commentable(loaded, end_side, end_line, cx) {
            return;
        }
        let (start_side, start_line) = (start_row..=end_row)
            .filter_map(|row| row_map.by_row.get(&row))
            .find(|(id, side, line)| {
                *id == buffer_id && self.is_commentable(loaded, *side, *line, cx)
            })
            .map(|(_, side, line)| (*side, *line))
            .unwrap_or((end_side, end_line));
        let target = NewReviewThread {
            path: loaded.file.path.to_string(),
            body: String::new(),
            line: end_line + 1,
            side: end_side,
            start_line: Some(start_line + 1),
            start_side: Some(start_side),
        };
        let suggestion =
            (start_side == DiffSide::Right && end_side == DiffSide::Right).then(|| {
                let buffer = loaded.buffer.read(cx).snapshot();
                let end = Point::new(end_line, buffer.line_len(end_line));
                buffer
                    .text_for_range(Point::new(start_line.min(end_line), 0)..end)
                    .collect::<String>()
            });
        let diff_view = cx.weak_entity();
        let on_close: Rc<dyn Fn(&Entity<DraftView>, &mut App)> = Rc::new(move |draft, cx| {
            diff_view
                .update(cx, |diff_view, cx| diff_view.remove_draft(draft, cx))
                .log_err();
        });
        let pull_request = self.pull_request.clone();
        let workspace = self.workspace.clone();
        let view = cx.new(|cx| {
            DraftView::new(
                target,
                suggestion,
                pull_request,
                workspace,
                on_close,
                window,
                cx,
            )
        });
        if self.insert_draft_block(view.clone(), cx) {
            let focus_handle = view.read(cx).editor.focus_handle(cx);
            window.focus(&focus_handle, cx);
            self.keep_tab_open(cx);
        }
    }

    /// Turns a preview tab into a regular one, so that an unsent comment isn't lost when
    /// another file is opened.
    fn keep_tab_open(&self, cx: &mut Context<Self>) {
        let item_id = cx.entity_id();
        let workspace = self.workspace.clone();
        // Updating the workspace directly would panic when a draft is started from within a
        // workspace update.
        cx.defer(move |cx| {
            workspace
                .update(cx, |workspace, cx| {
                    if let Some(pane) = workspace.pane_for_item_id(item_id) {
                        pane.update(cx, |pane, cx| {
                            pane.unpreview_item_if_preview(item_id);
                            cx.notify();
                        });
                    }
                })
                .log_err();
        });
    }

    fn insert_draft_block(&mut self, view: Entity<DraftView>, cx: &mut Context<Self>) -> bool {
        let target = &view.read(cx).target;
        let (path, side, line) = (
            target.path.clone(),
            target.side,
            target.line.saturating_sub(1),
        );
        let layout = self.layout(cx);
        let Some((editor_side, row)) = self.place(&layout, &path, side, line, cx) else {
            return false;
        };
        let Some(editor) = self.side_editor(editor_side, cx) else {
            return false;
        };
        let Some(block_id) = insert_block_below_row(&editor, row, view.clone(), cx) else {
            return false;
        };
        self.drafts.push(DraftBlock {
            block_id,
            editor: editor.downgrade(),
            view,
        });
        true
    }

    /// The cursor's row in the focused editor, preceded by the aligned row of the right editor
    /// so that it can be compared with positions on both sides of the split view.
    fn cursor_position(&self, layout: &DiffLayout, cx: &App) -> Option<(u32, EditorSide, u32)> {
        let focused_editor_id = self.splittable.read(cx).focused_editor().entity_id();
        let side = if self
            .lhs_editor(cx)
            .is_some_and(|editor| editor.entity_id() == focused_editor_id)
        {
            EditorSide::Lhs
        } else {
            EditorSide::Rhs
        };
        let editor = self.side_editor(side, cx)?;
        let editor = editor.read(cx);
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let row = editor
            .selections
            .newest_anchor()
            .head()
            .to_point(&snapshot)
            .row;
        let aligned_row = self.aligned_rhs_row(layout, side, row, cx)?;
        Some((aligned_row, side, row))
    }

    /// Moves to the next or previous review thread. Like VS Code, navigation stops at the
    /// first and last threads rather than wrapping around.
    pub(crate) fn go_to_thread(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let layout = self.layout(cx);
        let mut targets: Vec<(u32, EditorSide, u32)> = self
            .thread_blocks
            .values()
            .filter_map(|block| {
                let aligned_row = self.aligned_rhs_row(&layout, block.side, block.row, cx)?;
                Some((aligned_row, block.side, block.row))
            })
            .collect();
        targets.sort_unstable();
        targets.dedup();

        let target = match self.cursor_position(&layout, cx) {
            Some(cursor) if forward => targets.iter().find(|target| **target > cursor),
            Some(cursor) => targets.iter().rev().find(|target| **target < cursor),
            None if forward => targets.first(),
            None => targets.last(),
        };
        let Some(&(_, side, row)) = target else {
            return;
        };
        self.select_row(side, row, Autoscroll::top_relative(4.), window, cx);
    }

    /// Moves to the next or previous change. Like threads and files, navigation stops at the
    /// first and last changes.
    pub(crate) fn go_to_change(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The changes' hunks belong to the right editor, so a cursor on the left side is
        // compared through its aligned row.
        let Some(editor) = self.side_editor(EditorSide::Rhs, cx) else {
            return;
        };
        let layout = self.layout(cx);
        let row = self
            .cursor_position(&layout, cx)
            .map_or(0, |(aligned_row, _, _)| aligned_row);
        let direction = if forward {
            Direction::Next
        } else {
            Direction::Prev
        };
        editor.update(cx, |editor, cx| {
            let snapshot = editor.snapshot(window, cx);
            editor.go_to_hunk_before_or_after_position(
                &snapshot,
                Point::new(row, 0),
                direction,
                false,
                window,
                cx,
            );
        });
        window.focus(&editor.focus_handle(cx), cx);
    }

    /// The paths of the pull request's changed files, in the order of the file list.
    fn ordered_paths(&self, cx: &App) -> Vec<SharedString> {
        let Some(files) = self.pull_request.read(cx).files() else {
            return Vec::new();
        };
        let paths: Vec<&str> = files.iter().map(|file| file.path.as_ref()).collect();
        file_order(&paths, PullRequestsSettings::get_global(cx).tree_view)
            .into_iter()
            .filter_map(|index| files.get(index).map(|file| file.path.clone()))
            .collect()
    }

    /// The file before or after the one shown by this single file view.
    fn adjacent_file(&self, forward: bool, cx: &App) -> Option<SharedString> {
        let single_file = self.single_file.as_ref()?;
        let paths = self.ordered_paths(cx);
        let position = paths.iter().position(|path| path == single_file)?;
        let adjacent = if forward {
            position + 1
        } else {
            position.checked_sub(1)?
        };
        paths.get(adjacent).cloned()
    }

    /// Opens the next or previous file's changes or, when showing all of the changes, moves
    /// to that file. Navigation stops at the first and last files.
    pub(crate) fn go_to_file(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.single_file.is_some() {
            let Some(path) = self.adjacent_file(forward, cx) else {
                return;
            };
            let store = self.store.clone();
            let repository = self.pull_request.read(cx).repository().clone();
            let number = self.pull_request.read(cx).number();
            crate::defer_workspace_update(
                &self.workspace,
                window,
                cx,
                move |workspace, window, cx| {
                    Self::open_file(
                        workspace, store, repository, number, path, true, None, window, cx,
                    )
                },
            );
            return;
        }

        let layout = self.layout(cx);
        let mut file_starts: HashMap<language::BufferId, u32> = HashMap::default();
        for (row, (buffer_id, _, _)) in &layout.rhs.by_row {
            file_starts
                .entry(*buffer_id)
                .and_modify(|start| *start = (*start).min(*row))
                .or_insert(*row);
        }
        let mut starts: Vec<u32> = file_starts.into_values().collect();
        starts.sort_unstable();
        let cursor_row = self.cursor_position(&layout, cx).map(|(row, _, _)| row);
        let target = match cursor_row {
            Some(row) if forward => starts.iter().find(|start| **start > row),
            Some(row) => starts
                .iter()
                .rposition(|start| *start <= row)
                .and_then(|current| current.checked_sub(1))
                .and_then(|previous| starts.get(previous)),
            None if forward => starts.first(),
            None => None,
        };
        if let Some(&row) = target {
            self.select_row(
                EditorSide::Rhs,
                row,
                Autoscroll::top_relative(2.),
                window,
                cx,
            );
        }
    }

    pub(crate) fn open_all_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let repository = self.pull_request.read(cx).repository().clone();
        let number = self.pull_request.read(cx).number();
        let reveal_path = self.single_file.clone();
        crate::defer_workspace_update(&self.workspace, window, cx, move |workspace, window, cx| {
            Self::open(
                workspace,
                store,
                repository,
                number,
                reveal_path,
                window,
                cx,
            )
        });
    }

    /// The number of review threads displayed inline.
    #[cfg(any(test, feature = "test-support"))]
    pub fn displayed_thread_count(&self) -> usize {
        self.thread_blocks.len()
    }

    /// Opens a comment composer below a line of a file, as the gutter button does.
    #[cfg(any(test, feature = "test-support"))]
    pub fn start_draft_at_line(
        &mut self,
        path: &str,
        side: DiffSide,
        line: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let layout = self.layout(cx);
        let Some((editor_side, row)) = line
            .checked_sub(1)
            .and_then(|line| self.place(&layout, path, side, line, cx))
        else {
            return;
        };
        let Some(editor) = self.side_editor(editor_side, cx) else {
            return;
        };
        let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
        let start = snapshot.anchor_after(Point::new(row, 0));
        let end = snapshot.anchor_before(Point::new(row, snapshot.line_len(MultiBufferRow(row))));
        self.start_draft(editor_side, start..end, window, cx);
    }

    fn remove_draft(&mut self, view: &Entity<DraftView>, cx: &mut Context<Self>) {
        let mut removed = Vec::new();
        self.drafts.retain(|draft| {
            if &draft.view == view {
                removed.push((draft.editor.clone(), draft.block_id));
                false
            } else {
                true
            }
        });
        remove_editor_blocks(removed, cx);
    }

    fn set_hide_resolved(&mut self, hide: bool, cx: &mut Context<Self>) {
        self.hide_resolved = hide;
        self.sync_threads(cx);
        cx.notify();
    }

    fn open_local_file(&mut self, path: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let Some(context) = self.store.read(cx).context().cloned() else {
            return;
        };
        let Ok(rel_path) = RelPath::from_unix_str(path.as_ref()) else {
            return;
        };
        let repo_path = git::repository::RepoPath::from_rel_path(rel_path);
        let project_path: Option<ProjectPath> = context
            .git_repository
            .read(cx)
            .repo_path_to_project_path(&repo_path, cx);
        let Some(project_path) = project_path else {
            return;
        };
        crate::defer_workspace_update(&self.workspace, window, cx, move |workspace, window, cx| {
            workspace
                .open_path(project_path, None, true, window, cx)
                .detach_and_log_err(cx);
        });
    }

    fn render_file_controls(
        &self,
        entity: &Entity<Self>,
        buffer_id: language::BufferId,
        cx: &App,
    ) -> Option<AnyElement> {
        let loaded = self.file_for_buffer(buffer_id, cx)?;
        let path = loaded.file.path.clone();
        let viewed = loaded.file.viewed_state == ViewedState::Viewed;
        let current_viewed = self
            .pull_request
            .read(cx)
            .files()
            .and_then(|files| files.iter().find(|file| file.path == path))
            .map(|file| file.viewed_state == ViewedState::Viewed)
            .unwrap_or(viewed);
        let thread_count = self
            .pull_request
            .read(cx)
            .details()
            .map(|details| {
                details
                    .review_threads
                    .iter()
                    .filter(|thread| thread.path == path && !thread.is_resolved)
                    .count()
            })
            .unwrap_or(0);
        let toggle_entity = entity.downgrade();
        let open_entity = entity.downgrade();
        let toggle_path = path.clone();
        let open_path = path.clone();
        let can_open_locally = !matches!(loaded.file.status, crate::api::FileChangeStatus::Removed);
        Some(
            h_flex()
                .gap_1()
                .when(thread_count > 0, |this| {
                    this.child(
                        h_flex()
                            .gap_0p5()
                            .child(
                                Icon::new(IconName::Chat)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new(thread_count.to_string())
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                })
                .when(can_open_locally, |this| {
                    this.child(
                        IconButton::new(
                            SharedString::from(format!("open-local-{path}")),
                            IconName::FileCode,
                        )
                        .shape(IconButtonShape::Square)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tooltip(Tooltip::text("Open File in Working Tree"))
                        .on_click(move |_, window, cx| {
                            open_entity
                                .update(cx, |this, cx| {
                                    this.open_local_file(open_path.clone(), window, cx)
                                })
                                .log_err();
                        }),
                    )
                })
                .child(
                    Checkbox::new(
                        SharedString::from(format!("viewed-{path}")),
                        ToggleState::from(current_viewed),
                    )
                    .label("Viewed")
                    .label_size(LabelSize::Small)
                    .on_click(move |state: &ToggleState, window, cx| {
                        let viewed = state.selected();
                        toggle_entity
                            .update(cx, |this, cx| {
                                let task = this.pull_request.update(cx, |pull_request, cx| {
                                    pull_request.set_file_viewed(toggle_path.clone(), viewed, cx)
                                });
                                task.detach_and_notify_err(this.workspace.clone(), window, cx);
                                // Folding the only file of a single file view would hide it.
                                if viewed
                                    && this.single_file.is_none()
                                    && let Some(buffer_id) = this
                                        .files
                                        .iter()
                                        .find(|loaded| loaded.file.path == toggle_path)
                                        .map(|loaded| loaded.buffer.read(cx).remote_id())
                                {
                                    this.rhs_editor(cx)
                                        .update(cx, |editor, cx| editor.fold_buffer(buffer_id, cx));
                                }
                            })
                            .log_err();
                    }),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn submit_review(
        &mut self,
        event: ReviewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let body = self
            .review_composer
            .as_ref()
            .map(|editor| editor.read(cx).text(cx).trim().to_string())
            .unwrap_or_default();
        let task = self.pull_request.update(cx, |pull_request, cx| {
            pull_request.submit_review(event, body, cx)
        });
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| match task.await {
            Ok(()) => {
                this.update(cx, |this, cx| {
                    this.review_composer = None;
                    cx.notify();
                })
                .log_err();
            }
            Err(error) => {
                workspace
                    .update(cx, |workspace, cx| workspace.show_error(error, cx))
                    .log_err();
            }
        })
        .detach();
    }

    fn render_review_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pull_request = self.pull_request.read(cx);
        let busy = pull_request.is_busy();
        let details = pull_request.details();
        let pending = details.and_then(|details| details.pending_review.clone());
        let can_approve = details.is_some_and(|details| !details.viewer_did_author);
        let thread_count = details
            .map(|details| details.review_threads.len())
            .unwrap_or(0);
        let unresolved = details
            .map(|details| {
                details
                    .review_threads
                    .iter()
                    .filter(|thread| !thread.is_resolved)
                    .count()
            })
            .unwrap_or(0);
        let viewed = pull_request.files().map(|files| {
            (
                files
                    .iter()
                    .filter(|file| file.viewed_state == ViewedState::Viewed)
                    .count(),
                files.len(),
            )
        });
        let title = details
            .map(|details| format!("#{} {}", details.number, details.title))
            .unwrap_or_else(|| format!("#{}", pull_request.number()));
        let outdated = details
            .map(|details| {
                details
                    .review_threads
                    .iter()
                    .filter(|thread| thread.line.is_none())
                    .count()
            })
            .unwrap_or(0);
        let (has_previous_file, has_next_file) = if self.single_file.is_some() {
            (
                self.adjacent_file(false, cx).is_some(),
                self.adjacent_file(true, cx).is_some(),
            )
        } else {
            (true, true)
        };

        v_flex()
            .w_full()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().toolbar_background)
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .child(
                        Icon::new(IconName::PullRequest)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(title)
                            .size(LabelSize::Small)
                            .weight(FontWeight::SEMIBOLD)
                            .truncate(),
                    )
                    .when_some(viewed, |this, (viewed, total)| {
                        this.child(
                            Label::new(format!("{viewed}/{total} viewed"))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .child(
                        Label::new(format!("{unresolved} unresolved of {thread_count} threads"))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .when(outdated > 0, |this| {
                        this.child(
                            Label::new(format!("{outdated} outdated, shown in the description"))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .when(self.loading, |this| {
                        this.child(
                            Label::new("Loading files…")
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .child(div().flex_1())
                    .when(self.single_file.is_some(), |this| {
                        this.child(
                            Button::new("all-changes", "All Changes")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::Small)
                                .tooltip(Tooltip::text("Show the Changes of Every File"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_all_changes(window, cx)
                                })),
                        )
                    })
                    .child(DiffStyleControls::new(self.splittable.clone()))
                    .child(
                        Checkbox::new("hide-resolved", ToggleState::from(self.hide_resolved))
                            .label("Hide Resolved")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                                this.set_hide_resolved(state.selected(), cx)
                            })),
                    )
                    .child(
                        IconButton::new("previous-file", IconName::ChevronLeft)
                            .icon_size(IconSize::Small)
                            .disabled(!has_previous_file)
                            .tooltip(Tooltip::for_action_title(
                                "Previous File",
                                &GoToPreviousFile,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.go_to_file(false, window, cx)
                            })),
                    )
                    .child(
                        IconButton::new("next-file", IconName::ChevronRight)
                            .icon_size(IconSize::Small)
                            .disabled(!has_next_file)
                            .tooltip(Tooltip::for_action_title("Next File", &GoToNextFile))
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.go_to_file(true, window, cx)
                                }),
                            ),
                    )
                    .child(
                        IconButton::new("previous-change", IconName::ArrowUp)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::for_action_title(
                                "Previous Change",
                                &GoToPreviousChange,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.go_to_change(false, window, cx)
                            })),
                    )
                    .child(
                        IconButton::new("next-change", IconName::ArrowDown)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::for_action_title("Next Change", &GoToNextChange))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.go_to_change(true, window, cx)
                            })),
                    )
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
                        IconButton::new("open-overview", IconName::Info)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Open Description"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                let store = this.store.clone();
                                let repository = this.pull_request.read(cx).repository().clone();
                                let number = this.pull_request.read(cx).number();
                                crate::defer_workspace_update(
                                    &this.workspace,
                                    window,
                                    cx,
                                    move |workspace, window, cx| {
                                        PullRequestOverview::open(
                                            workspace, store, repository, number, window, cx,
                                        )
                                    },
                                );
                            })),
                    )
                    .child(
                        Button::new(
                            "finish-review",
                            match &pending {
                                Some(review) => format!("Finish Review ({})", review.comment_count),
                                None => "Review Changes".to_string(),
                            },
                        )
                        .style(if pending.is_some() {
                            ButtonStyle::Filled
                        } else {
                            ButtonStyle::Outlined
                        })
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.review_composer.take().is_none() {
                                let editor = new_comment_editor(
                                    "Leave a review summary (optional)…",
                                    window,
                                    cx,
                                );
                                window.focus(&editor.focus_handle(cx), cx);
                                this.review_composer = Some(editor);
                            }
                            cx.notify();
                        })),
                    ),
            )
            .when_some(self.review_composer.clone(), |this, editor| {
                this.child(
                    v_flex()
                        .px_2()
                        .pb_2()
                        .gap_1()
                        .child(render_comment_editor(&editor, cx))
                        .child(
                            h_flex()
                                .gap_1()
                                .when(pending.is_some(), |this| {
                                    this.child(
                                        Button::new(
                                            "discard-pending-review",
                                            "Discard Pending Review",
                                        )
                                        .style(ButtonStyle::Subtle)
                                        .disabled(busy)
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                let task = this.pull_request.update(
                                                    cx,
                                                    |pull_request, cx| {
                                                        pull_request.discard_pending_review(cx)
                                                    },
                                                );
                                                task.detach_and_notify_err(
                                                    this.workspace.clone(),
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                })
                                .child(div().flex_1())
                                .child(
                                    Button::new("review-comment", "Comment")
                                        .style(ButtonStyle::Outlined)
                                        .disabled(busy)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_review(ReviewEvent::Comment, window, cx)
                                        })),
                                )
                                .when(can_approve, |this| {
                                    this.child(
                                        Button::new("review-request-changes", "Request Changes")
                                            .style(ButtonStyle::Outlined)
                                            .disabled(busy)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_review(
                                                    ReviewEvent::RequestChanges,
                                                    window,
                                                    cx,
                                                )
                                            })),
                                    )
                                    .child(
                                        Button::new("review-approve", "Approve")
                                            .style(ButtonStyle::Filled)
                                            .disabled(busy)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_review(ReviewEvent::Approve, window, cx)
                                            })),
                                    )
                                }),
                        ),
                )
            })
    }
}

pub(crate) fn thread_block_properties(
    anchor: Anchor,
    view: impl Into<gpui::AnyView>,
) -> BlockProperties<Anchor> {
    let view = view.into();
    BlockProperties {
        placement: BlockPlacement::Below(anchor),
        height: Some(1),
        style: BlockStyle::Sticky,
        render: Arc::new(move |cx| {
            div()
                .w_full()
                .pl(cx.margins.gutter.full_width())
                .pr_4()
                .py_0p5()
                .child(view.clone())
                .into_any_element()
        }),
        priority: 0,
    }
}

fn configure_review_gutter(
    editor: &Entity<Editor>,
    side: EditorSide,
    diff_view: WeakEntity<PullRequestDiff>,
    commentable_rows: CommentableRows,
    cx: &mut App,
) {
    editor.update(cx, |editor, cx| {
        editor.set_diff_review_handler(
            Some(Rc::new(move |range, window, cx| {
                diff_view
                    .update(cx, |this, cx| this.start_draft(side, range, window, cx))
                    .log_err();
            })),
            cx,
        );
        editor.set_diff_review_row_filter(
            Some(Rc::new(move |row_info: &RowInfo, _: &App| {
                match (row_info.buffer_id, row_info.buffer_row) {
                    (Some(buffer_id), Some(row)) => rows_contain(&commentable_rows, buffer_id, row),
                    _ => false,
                }
            })),
            cx,
        );
    });
}

fn rows_contain(rows: &CommentableRows, buffer_id: language::BufferId, row: u32) -> bool {
    rows.borrow()
        .get(&buffer_id)
        .is_some_and(|ranges| ranges.iter().any(|range| range.contains(&row)))
}

/// Computes the rows of a file's new and old versions that GitHub accepts comments on.
pub(crate) fn commentable_rows_for(
    buffer: &Entity<Buffer>,
    diff: &Entity<BufferDiff>,
    cx: &App,
) -> [(language::BufferId, Vec<Range<u32>>); 2] {
    let buffer = buffer.read(cx).text_snapshot();
    let diff = diff.read(cx).snapshot(cx);
    let base = diff.base_text();
    let with_context = |range: Range<Point>, max_row: u32| {
        let end_row = if range.end.column > 0 {
            range.end.row + 1
        } else {
            range.end.row
        };
        range.start.row.saturating_sub(DIFF_CONTEXT_LINES)
            ..(end_row + DIFF_CONTEXT_LINES).min(max_row + 1)
    };
    let mut new_rows = Vec::new();
    let mut old_rows = Vec::new();
    for hunk in diff.hunks(&buffer) {
        new_rows.push(with_context(hunk.range.clone(), buffer.max_point().row));
        let old_range = base.offset_to_point(hunk.diff_base_byte_range.start)
            ..base.offset_to_point(hunk.diff_base_byte_range.end);
        old_rows.push(with_context(old_range, base.max_point().row));
    }
    [(buffer.remote_id(), new_rows), (base.remote_id(), old_rows)]
}

fn path_key(path: &str) -> PathKey {
    PathKey::with_sort_prefix(
        FILE_SORT_PREFIX,
        RelPath::from_unix_str(path)
            .map(|path| path.into_arc())
            .unwrap_or_else(|_| RelPath::empty_arc()),
    )
}

fn insert_block_below_row(
    editor: &Entity<Editor>,
    row: u32,
    view: impl Into<gpui::AnyView>,
    cx: &mut App,
) -> Option<CustomBlockId> {
    editor.update(cx, |editor, cx| {
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let anchor = snapshot.anchor_after(Point::new(row, snapshot.line_len(MultiBufferRow(row))));
        editor
            .insert_blocks([thread_block_properties(anchor, view)], None, cx)
            .into_iter()
            .next()
    })
}

fn remove_editor_blocks(
    blocks: impl IntoIterator<Item = (WeakEntity<Editor>, CustomBlockId)>,
    cx: &mut App,
) {
    let mut by_editor: HashMap<EntityId, (WeakEntity<Editor>, HashSet<CustomBlockId>)> =
        HashMap::default();
    for (editor, block_id) in blocks {
        by_editor
            .entry(editor.entity_id())
            .or_insert_with(|| (editor, HashSet::default()))
            .1
            .insert(block_id);
    }
    for (editor, block_ids) in by_editor.into_values() {
        if let Some(editor) = editor.upgrade() {
            editor.update(cx, |editor, cx| editor.remove_blocks(block_ids, None, cx));
        }
    }
}

/// Builds a file's diff against the pull request's merge base. The new version is the
/// project's buffer when `working_copy` is given and has the file, so it can be edited, and a
/// read-only copy of the pull request's version otherwise.
async fn build_file(
    content: FileContents,
    worktree_id: WorktreeId,
    working_copy: Option<&WorkingCopy>,
    language_registry: &Arc<LanguageRegistry>,
    cx: &mut AsyncWindowContext,
) -> Result<LoadedFile> {
    let FileContents { file, base, head } = content;
    let is_binary = base.as_ref().is_some_and(|blob| blob.is_binary)
        || head.as_ref().is_some_and(|blob| blob.is_binary);
    let is_deleted = head.is_none();
    let working_copy_buffer = match working_copy {
        Some(working_copy) if !is_binary && !is_deleted => {
            // A file missing from the working copy is still shown, as on GitHub.
            working_copy
                .open_buffer(file.path.as_ref(), cx)
                .await
                .log_err()
                .flatten()
        }
        _ => None,
    };
    let mut new_text = if is_binary {
        "(binary or very large file not shown)".to_string()
    } else {
        head.and_then(|blob| blob.text).unwrap_or_default()
    };
    let mut old_text = if is_binary {
        None
    } else {
        base.and_then(|blob| blob.text)
    };

    let path = RelPath::from_unix_str(file.path.as_ref())
        .map(|path| path.into_arc())
        .unwrap_or_else(|_| RelPath::empty_arc());
    let blob = Arc::new(PullRequestFile {
        path,
        worktree_id,
        is_deleted,
    }) as Arc<dyn language::File>;

    let line_ending = LineEnding::detect(&new_text);
    LineEnding::normalize(&mut new_text);
    if let Some(old_text) = &mut old_text {
        LineEnding::normalize(old_text);
    }
    let text = Rope::from(new_text.as_str());
    let language =
        cx.update(|_, cx| language_registry.language_for_file(&blob, Some(&text), cx))?;
    let language = match language {
        Some(language) => language_registry
            .load_language(language)
            .await
            .ok()
            .and_then(|result| result.log_err()),
        None => None,
    };
    let is_working_copy = working_copy_buffer.is_some();
    let buffer = match working_copy_buffer {
        Some(buffer) => buffer,
        None => cx.new(|cx| {
            let text_buffer = TextBuffer::new_normalized(
                ReplicaId::LOCAL,
                cx.entity_id().as_non_zero_u64().into(),
                line_ending,
                text,
            );
            let mut buffer = Buffer::build(text_buffer, Some(blob), Capability::ReadOnly, cx);
            buffer.set_language_registry(language_registry.clone());
            buffer.set_language_async(language.clone(), cx);
            buffer
        }),
    };
    let buffer_snapshot = cx.update(|_, cx| buffer.read(cx).snapshot())?;
    let diff = cx.new(|cx| {
        BufferDiff::new(
            &buffer_snapshot.text,
            language,
            Some(language_registry.clone()),
            cx,
        )
    });
    let base_text = old_text.map(|text| Arc::from(text.as_str()));
    diff.update(cx, |diff, cx| {
        diff.set_base_text(base_text.clone(), buffer_snapshot.text.clone(), cx)
    })
    .await;
    Ok(LoadedFile {
        file,
        buffer,
        diff,
        base_text,
        is_working_copy,
    })
}

/// A review thread rendered below the line it comments on.
pub struct ThreadView {
    thread: ReviewThread,
    pull_request: Entity<PullRequest>,
    workspace: WeakEntity<Workspace>,
    language_registry: Arc<LanguageRegistry>,
    markdown: MarkdownCache,
    pub(crate) reply_editor: Option<Entity<Editor>>,
    editing: Option<(SharedString, Entity<Editor>)>,
    pub(crate) collapsed: bool,
}

impl ThreadView {
    pub(crate) fn new(
        thread: ReviewThread,
        pull_request: Entity<PullRequest>,
        workspace: WeakEntity<Workspace>,
        language_registry: Arc<LanguageRegistry>,
        cx: &mut Context<Self>,
    ) -> Self {
        let collapsed = thread.is_resolved;
        cx.observe(&pull_request, |_, _, cx| cx.notify()).detach();
        Self {
            thread,
            pull_request,
            workspace,
            language_registry,
            markdown: MarkdownCache::default(),
            reply_editor: None,
            editing: None,
            collapsed,
        }
    }

    pub fn thread(&self) -> &ReviewThread {
        &self.thread
    }

    pub(crate) fn set_thread(&mut self, thread: ReviewThread, cx: &mut Context<Self>) {
        if thread.is_resolved != self.thread.is_resolved {
            self.collapsed = thread.is_resolved;
        }
        self.thread = thread;
        cx.notify();
    }

    pub(crate) fn expand(&mut self, cx: &mut Context<Self>) {
        self.collapsed = false;
        cx.notify();
    }

    /// Expands the thread and focuses a reply to it.
    pub(crate) fn start_reply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.collapsed = false;
        if self.thread.viewer_can_reply {
            let editor = self
                .reply_editor
                .get_or_insert_with(|| new_comment_editor("Reply…", window, cx))
                .clone();
            window.focus(&editor.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn run(
        &mut self,
        task: Task<Result<()>>,
        on_success: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| match task.await {
            Ok(()) => {
                this.update(cx, |this, cx| on_success(this, cx)).log_err();
            }
            Err(error) => {
                workspace
                    .update(cx, |workspace, cx| workspace.show_error(error, cx))
                    .log_err();
            }
        })
        .detach();
    }

    pub(crate) fn reply(
        &mut self,
        start_review: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = &self.reply_editor else {
            return;
        };
        let body = editor.read(cx).text(cx).trim().to_string();
        if body.is_empty() {
            return;
        }
        let thread_id = self.thread.id.clone();
        let task = self.pull_request.update(cx, |pull_request, cx| {
            pull_request.reply_to_thread(thread_id, body, start_review, cx)
        });
        self.run(
            task,
            |this, cx| {
                this.reply_editor = None;
                cx.notify();
            },
            window,
            cx,
        );
    }

    pub(crate) fn set_resolved(
        &mut self,
        resolved: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread_id = self.thread.id.clone();
        let task = self.pull_request.update(cx, |pull_request, cx| {
            pull_request.set_thread_resolved(thread_id, resolved, cx)
        });
        self.run(task, |_, _| {}, window, cx);
    }

    fn handle_comment_action(
        &mut self,
        comment_id: SharedString,
        body: SharedString,
        url: SharedString,
        action: CommentAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            CommentAction::React(content, add) => self.react(comment_id, content, add, window, cx),
            CommentAction::Edit => {
                let editor = new_comment_editor("", window, cx);
                editor.update(cx, |editor, cx| editor.set_text(body.as_ref(), window, cx));
                window.focus(&editor.focus_handle(cx), cx);
                self.editing = Some((comment_id, editor));
                cx.notify();
            }
            CommentAction::SaveEdit => {
                let Some((comment_id, editor)) = self.editing.clone() else {
                    return;
                };
                let text = editor.read(cx).text(cx);
                let task = self.pull_request.update(cx, |pull_request, cx| {
                    pull_request.edit_review_comment(comment_id, text, cx)
                });
                self.run(
                    task,
                    |this, cx| {
                        this.editing = None;
                        cx.notify();
                    },
                    window,
                    cx,
                );
            }
            CommentAction::CancelEdit => {
                self.editing = None;
                cx.notify();
            }
            CommentAction::Delete => {
                let task = self.pull_request.update(cx, |pull_request, cx| {
                    pull_request.delete_review_comment(comment_id, cx)
                });
                self.run(task, |_, _| {}, window, cx);
            }
            CommentAction::CopyLink => {
                cx.write_to_clipboard(ClipboardItem::new_string(url.to_string()));
            }
        }
    }

    pub(crate) fn apply_suggestion(
        &mut self,
        suggestion: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = self.pull_request.read(cx).store().upgrade() else {
            return;
        };
        let Some(end_line) = self.thread.line else {
            return;
        };
        let start_line = self.thread.start_line.unwrap_or(end_line).min(end_line);
        let project_path = RelPath::from_unix_str(self.thread.path.as_ref())
            .ok()
            .and_then(|path| {
                let repo_path = git::repository::RepoPath::from_rel_path(path);
                store
                    .read(cx)
                    .context()?
                    .git_repository
                    .read(cx)
                    .repo_path_to_project_path(&repo_path, cx)
            });
        let Some(project_path) = project_path else {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace.show_error(
                        anyhow::anyhow!("{} is not part of this project", self.thread.path),
                        cx,
                    )
                })
                .log_err();
            return;
        };
        let project = store.read(cx).project().clone();
        let open_buffer = project.update(cx, |project, cx| {
            project.open_buffer(project_path.clone(), cx)
        });
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let buffer = open_buffer.await?;
            buffer.update(cx, |buffer, cx| {
                let snapshot = buffer.snapshot();
                let max_row = snapshot.max_point().row;
                let start_row = start_line.saturating_sub(1).min(max_row);
                let end_row = end_line.saturating_sub(1).min(max_row);
                let range =
                    Point::new(start_row, 0)..Point::new(end_row, snapshot.line_len(end_row));
                buffer.edit([(range, suggestion)], None, cx);
            });
            workspace.update_in(cx, |workspace, window, cx| {
                workspace
                    .open_path(project_path, None, true, window, cx)
                    .detach_and_log_err(cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_notify_err(self.workspace.clone(), window, cx);
    }

    fn react(
        &mut self,
        comment_id: SharedString,
        content: ReactionContent,
        add: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let task = self.pull_request.update(cx, |pull_request, cx| {
            pull_request.toggle_reaction(comment_id, content, add, cx)
        });
        task.detach_and_notify_err(self.workspace.clone(), window, cx);
    }
}

impl Render for ThreadView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let thread = self.thread.clone();
        let busy = self.pull_request.read(cx).is_busy();
        let has_pending_review = self
            .pull_request
            .read(cx)
            .details()
            .is_some_and(|details| details.pending_review.is_some());
        let comment_count = thread.comments.len();
        let first_author = thread
            .comments
            .first()
            .map(|comment| comment.author.login.clone())
            .unwrap_or_default();
        let line_label = match (
            thread.start_line.or(thread.original_start_line),
            thread.display_line(),
        ) {
            (Some(start), Some(end)) if start != end => format!("Lines {start}–{end}"),
            (_, Some(line)) => format!("Line {line}"),
            _ => "File".to_string(),
        };

        let entity = cx.entity().downgrade();
        let can_apply_suggestions = thread.diff_side == DiffSide::Right
            && thread.line.is_some()
            && self.pull_request.read(cx).details().is_some_and(|details| {
                self.pull_request
                    .read(cx)
                    .store()
                    .upgrade()
                    .is_some_and(|store| store.read(cx).is_checked_out(details))
            });
        let comments: Vec<AnyElement> = if self.collapsed {
            Vec::new()
        } else {
            thread
                .comments
                .iter()
                .map(|comment| {
                    let body = self.markdown.get(
                        &comment.id,
                        &comment.body,
                        Some(self.language_registry.clone()),
                        cx,
                    );
                    let editing = self
                        .editing
                        .as_ref()
                        .filter(|(id, _)| id == &comment.id)
                        .map(|(_, editor)| editor.clone());
                    let mut badges = Vec::new();
                    if comment.is_pending() {
                        badges.push((SharedString::from("Pending"), Color::Warning));
                    }
                    let comment_id = comment.id.clone();
                    let comment_body = comment.body.clone();
                    let comment_url = comment.url.clone();
                    let entity = entity.clone();
                    let handler: Rc<dyn Fn(CommentAction, &mut Window, &mut App)> =
                        Rc::new(move |action, window, cx| {
                            entity
                                .update(cx, |this, cx| {
                                    this.handle_comment_action(
                                        comment_id.clone(),
                                        comment_body.clone(),
                                        comment_url.clone(),
                                        action,
                                        window,
                                        cx,
                                    )
                                })
                                .log_err();
                        });
                    let card = CommentCard {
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
                        busy,
                        compact: true,
                    }
                    .render(handler, window, cx);
                    let suggestion = can_apply_suggestions
                        .then(|| suggestion_from_body(&comment.body))
                        .flatten();
                    match suggestion {
                        Some(suggestion) => v_flex()
                            .gap_1()
                            .child(card)
                            .child(
                                h_flex().pl(px(26.)).child(
                                    Button::new(
                                        SharedString::from(format!("apply-{}", comment.id)),
                                        "Apply Suggestion",
                                    )
                                    .style(ButtonStyle::Outlined)
                                    .label_size(LabelSize::Small)
                                    .start_icon(Icon::new(IconName::Check).size(IconSize::XSmall))
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            this.apply_suggestion(suggestion.clone(), window, cx)
                                        },
                                    )),
                                ),
                            )
                            .into_any_element(),
                        None => card,
                    }
                })
                .collect()
        };

        let border_color = if thread.is_pending() {
            cx.theme().status().warning_border
        } else if thread.is_resolved {
            cx.theme().colors().border_variant
        } else {
            cx.theme().colors().border_focused
        };

        v_flex()
            .id(SharedString::from(format!("thread-{}", thread.id)))
            .w_full()
            .max_w(px(900.))
            .rounded_md()
            .border_1()
            .border_color(border_color)
            .bg(cx.theme().colors().editor_background)
            .shadow_sm()
            .child(
                h_flex()
                    .id(SharedString::from(format!("thread-header-{}", thread.id)))
                    .px_2()
                    .py_0p5()
                    .gap_1p5()
                    .bg(cx.theme().colors().element_background)
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.collapsed = !this.collapsed;
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if self.collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(
                        Icon::new(IconName::Chat)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(line_label)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .when(self.collapsed, |this| {
                        this.child(
                            Label::new(format!(
                                "{first_author} · {comment_count} comment{}",
                                if comment_count == 1 { "" } else { "s" }
                            ))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                        )
                    })
                    .when(thread.diff_side == DiffSide::Left, |this| {
                        this.child(
                            Label::new("Original")
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .when(thread.is_outdated, |this| {
                        this.child(
                            Label::new("Outdated")
                                .size(LabelSize::XSmall)
                                .color(Color::Warning),
                        )
                    })
                    .when(thread.is_pending(), |this| {
                        this.child(
                            Label::new("Pending")
                                .size(LabelSize::XSmall)
                                .color(Color::Warning),
                        )
                    })
                    .when(thread.is_resolved, |this| {
                        this.child(
                            Label::new(match &thread.resolved_by {
                                Some(actor) => format!("Resolved by {}", actor.login),
                                None => "Resolved".to_string(),
                            })
                            .size(LabelSize::XSmall)
                            .color(Color::Success),
                        )
                    })
                    .child(div().flex_1())
                    .when(!thread.is_resolved && thread.viewer_can_resolve, |this| {
                        this.child(
                            Button::new(
                                SharedString::from(format!("resolve-{}", thread.id)),
                                "Resolve",
                            )
                            .style(ButtonStyle::Subtle)
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::XSmall)
                            .disabled(busy)
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.set_resolved(true, window, cx)
                                },
                            )),
                        )
                    })
                    .when(thread.is_resolved && thread.viewer_can_unresolve, |this| {
                        this.child(
                            Button::new(
                                SharedString::from(format!("unresolve-{}", thread.id)),
                                "Unresolve",
                            )
                            .style(ButtonStyle::Subtle)
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::XSmall)
                            .disabled(busy)
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.set_resolved(false, window, cx)
                                },
                            )),
                        )
                    }),
            )
            .when(!self.collapsed, |this| {
                this.child(v_flex().p_2().gap_2().children(comments)).child(
                    v_flex()
                        .px_2()
                        .pb_2()
                        .gap_1()
                        .map(|this| match self.reply_editor.clone() {
                            Some(editor) => this.child(render_comment_editor(&editor, cx)).child(
                                h_flex()
                                    .flex_wrap()
                                    .justify_end()
                                    .gap_1()
                                    .child(
                                        Button::new("cancel-reply", "Cancel")
                                            .style(ButtonStyle::Subtle)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.reply_editor = None;
                                                cx.notify();
                                            })),
                                    )
                                    .when(!has_pending_review, |this| {
                                        this.child(
                                            Button::new("reply-start-review", "Start a Review")
                                                .style(ButtonStyle::Outlined)
                                                .disabled(busy)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.reply(true, window, cx)
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new(
                                            "reply-submit",
                                            if has_pending_review {
                                                "Add Review Comment"
                                            } else {
                                                "Reply"
                                            },
                                        )
                                        .style(ButtonStyle::Filled)
                                        .disabled(busy)
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.reply(false, window, cx)
                                            }),
                                        ),
                                    ),
                            ),
                            None if thread.viewer_can_reply => this.child(
                                h_flex().child(
                                    Button::new("reply", "Reply…")
                                        .style(ButtonStyle::Subtle)
                                        .label_size(LabelSize::Small)
                                        .start_icon(
                                            Icon::new(IconName::ReplyArrowRight)
                                                .size(IconSize::XSmall),
                                        )
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.start_reply(window, cx)
                                        })),
                                ),
                            ),
                            None => this,
                        }),
                )
            })
    }
}

/// A composer for a new review thread.
pub struct DraftView {
    target: NewReviewThread,
    suggestion: Option<String>,
    pull_request: Entity<PullRequest>,
    workspace: WeakEntity<Workspace>,
    on_close: Rc<dyn Fn(&Entity<DraftView>, &mut App)>,
    editor: Entity<Editor>,
}

impl DraftView {
    pub(crate) fn new(
        target: NewReviewThread,
        suggestion: Option<String>,
        pull_request: Entity<PullRequest>,
        workspace: WeakEntity<Workspace>,
        on_close: Rc<dyn Fn(&Entity<DraftView>, &mut App)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = new_comment_editor("Leave a comment (Markdown supported)…", window, cx);
        cx.observe(&pull_request, |_, _, cx| cx.notify()).detach();
        Self {
            target,
            suggestion,
            pull_request,
            workspace,
            on_close,
            editor,
        }
    }

    pub fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        let entity = cx.entity();
        (self.on_close)(&entity, cx);
    }

    pub(crate) fn insert_suggestion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(suggestion) = self.suggestion.clone() else {
            return;
        };
        self.editor.update(cx, |editor, cx| {
            let text = editor.text(cx);
            let separator = if text.is_empty() || text.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            editor.insert(
                &format!("{separator}```suggestion\n{suggestion}\n```\n"),
                window,
                cx,
            );
        });
        window.focus(&self.editor.focus_handle(cx), cx);
    }

    pub(crate) fn submit(
        &mut self,
        start_review: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let body = self.editor.read(cx).text(cx).trim().to_string();
        if body.is_empty() {
            return;
        }
        let mut thread = self.target.clone();
        thread.body = body;
        let task = self.pull_request.update(cx, |pull_request, cx| {
            pull_request.add_review_thread(thread, start_review, cx)
        });
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| match task.await {
            Ok(()) => {
                this.update(cx, |this, cx| this.close(cx)).log_err();
            }
            Err(error) => {
                workspace
                    .update(cx, |workspace, cx| workspace.show_error(error, cx))
                    .log_err();
            }
        })
        .detach();
    }

    fn line_label(&self) -> String {
        let side = match self.target.side {
            DiffSide::Left => " (original)",
            DiffSide::Right => "",
        };
        match self.target.start_line {
            Some(start) if start != self.target.line => {
                format!("Commenting on lines {start}–{}{side}", self.target.line)
            }
            _ => format!("Commenting on line {}{side}", self.target.line),
        }
    }
}

impl Render for DraftView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.pull_request.read(cx).is_busy();
        let has_pending_review = self
            .pull_request
            .read(cx)
            .details()
            .is_some_and(|details| details.pending_review.is_some());
        v_flex()
            .key_context("PullRequestCommentDraft")
            .w_full()
            .max_w(px(900.))
            .p_2()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border_focused)
            .bg(cx.theme().colors().editor_background)
            .shadow_sm()
            .on_action(cx.listener(|this, _: &menu::Cancel, _, cx| this.close(cx)))
            .child(
                Label::new(format!("{} · {}", self.line_label(), self.target.path))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
            .child(render_comment_editor(&self.editor, cx))
            .child(
                h_flex()
                    .flex_wrap()
                    .items_start()
                    .gap_1()
                    .when(self.suggestion.is_some(), |this| {
                        this.child(
                            Button::new("suggest-change", "Suggest Change")
                                .style(ButtonStyle::Subtle)
                                .start_icon(Icon::new(IconName::Pencil).size(IconSize::XSmall))
                                .tooltip(Tooltip::text(
                                    "Insert the selected lines as a suggested change",
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.insert_suggestion(window, cx)
                                })),
                        )
                    })
                    .child(
                        h_flex()
                            .flex_1()
                            .flex_wrap()
                            .justify_end()
                            .gap_1()
                            .child(
                                Button::new("cancel-draft", "Cancel")
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                            )
                            .map(|this| {
                                if has_pending_review {
                                    this.child(
                                        Button::new("add-review-comment", "Add Review Comment")
                                            .style(ButtonStyle::Filled)
                                            .disabled(busy)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit(true, window, cx)
                                            })),
                                    )
                                } else {
                                    this.child(
                                        Button::new("add-single-comment", "Add Single Comment")
                                            .style(ButtonStyle::Outlined)
                                            .disabled(busy)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit(false, window, cx)
                                            })),
                                    )
                                    .child(
                                        Button::new("start-review", "Start a Review")
                                            .style(ButtonStyle::Filled)
                                            .disabled(busy)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit(true, window, cx)
                                            })),
                                    )
                                }
                            }),
                    ),
            )
    }
}

impl Render for PullRequestDiff {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let error = self
            .load_error
            .clone()
            .or_else(|| self.pull_request.read(cx).error().cloned());
        let is_empty = self.files.is_empty();
        v_flex()
            .key_context("PullRequestDiff")
            .on_action(cx.listener(|this, _: &GoToNextThread, window, cx| {
                this.go_to_thread(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoToPreviousThread, window, cx| {
                this.go_to_thread(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoToNextChange, window, cx| {
                this.go_to_change(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoToPreviousChange, window, cx| {
                this.go_to_change(false, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &GoToNextFile, window, cx| this.go_to_file(true, window, cx)),
            )
            .on_action(cx.listener(|this, _: &GoToPreviousFile, window, cx| {
                this.go_to_file(false, window, cx)
            }))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(self.render_review_bar(cx))
            .when_some(error, |this, error| {
                this.child(
                    div()
                        .px_2()
                        .py_1()
                        .child(Label::new(error).size(LabelSize::Small).color(Color::Error)),
                )
            })
            .child(if is_empty {
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .child(
                        Label::new(if self.loading || self.loaded_head.is_none() {
                            SharedString::from("Loading changes…")
                        } else if let Some(path) = &self.single_file {
                            format!("{path} isn't changed by this pull request").into()
                        } else {
                            SharedString::from("No changed files")
                        })
                        .color(Color::Muted),
                    )
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .child(self.splittable.clone())
                    .into_any_element()
            })
    }
}

impl Item for PullRequestDiff {
    type Event = EditorEvent;

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(0, cx))
            .color(params.text_color())
            .when(params.preview, |label| label.italic())
            .truncate()
            .into_any_element()
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        let number = self.pull_request.read(cx).number();
        match &self.single_file {
            Some(path) => {
                let file_name = path.rsplit('/').next().unwrap_or(path);
                format!("{file_name} (#{number})").into()
            }
            None => format!("Changes in #{number}").into(),
        }
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::FileDiff))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        let pull_request = self.pull_request.read(cx);
        let changes = format!(
            "Changes in #{}: {}",
            pull_request.number(),
            pull_request.title()
        );
        Some(match &self.single_file {
            Some(path) => format!("{path}\n{changes}").into(),
            None => changes.into(),
        })
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.splittable.deactivated(window, cx);
    }

    // Loading files doesn't edit their buffers, so only editing a working copy file turns a
    // preview tab into a regular one.
    fn preserve_preview(&self, cx: &App) -> bool {
        self.rhs_editor(cx).read(cx).preserve_preview(cx)
    }

    fn for_each_project_item(&self, cx: &App, f: &mut dyn FnMut(EntityId, &dyn ProjectItem)) {
        for loaded in self.files.iter().filter(|loaded| loaded.is_working_copy) {
            f(loaded.buffer.entity_id(), loaded.buffer.read(cx));
        }
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.splittable.read(cx).is_dirty(cx)
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.splittable.read(cx).has_conflict(cx)
    }

    fn can_save(&self, cx: &App) -> bool {
        self.splittable.read(cx).can_save(cx)
    }

    fn save(
        &mut self,
        options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.splittable.update(cx, |splittable, cx| {
            splittable.save(options, project, window, cx)
        })
    }

    fn reload(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.splittable
            .update(cx, |splittable, cx| splittable.reload(project, window, cx))
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else {
            self.splittable.act_as_type(type_id, cx)
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.splittable.clone()))
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.rhs_editor(cx).update(cx, |editor, _| {
            editor.set_nav_history(Some(nav_history));
        });
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.rhs_editor(cx)
            .update(cx, |editor, cx| editor.navigate(data, window, cx))
    }
}
