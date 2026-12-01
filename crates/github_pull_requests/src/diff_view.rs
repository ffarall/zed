use std::{
    any::{Any, TypeId},
    ops::Range,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

use anyhow::{Context as _, Result};
use buffer_diff::BufferDiff;
use collections::{HashMap, HashSet};
use editor::{
    Addon, Anchor, Editor, EditorEvent, MultiBuffer, SelectionEffects,
    display_map::{BlockPlacement, BlockProperties, BlockStyle, CustomBlockId},
    multibuffer_context_lines,
};
use gpui::{
    AnyElement, App, AppContext as _, AsyncWindowContext, ClipboardItem, Context, Entity,
    EventEmitter, FocusHandle, Focusable, FontWeight, Render, SharedString, Subscription, Task,
    WeakEntity, Window, actions,
};
use language::{
    Buffer, Capability, DiskState, LanguageRegistry, LineEnding, OffsetRangeExt as _, Point,
    ReplicaId, Rope, TextBuffer,
};
use multi_buffer::{MultiBufferRow, PathKey, ToPoint as _};
use project::{Project, ProjectPath, WorktreeId};
use ui::{Checkbox, IconButtonShape, ToggleState, Tooltip, prelude::*};
use util::{ResultExt as _, paths::PathStyle, rel_path::RelPath};
use workspace::{
    Item, ItemNavHistory, Workspace,
    item::{ItemEvent, TabContentParams},
    notifications::NotifyTaskExt as _,
    searchable::SearchableItemHandle,
};

use crate::{
    api::{
        ChangedFile, DiffSide, NewReviewThread, ReactionContent, RepositoryName, ReviewEvent,
        ReviewThread, ViewedState,
    },
    components::{
        CommentAction, CommentCard, MarkdownCache, new_comment_editor, render_comment_editor,
        suggestion_from_body,
    },
    overview::PullRequestOverview,
    pull_request::{FileContents, PullRequest, PullRequestEvent},
    store::PullRequestStore,
};

const FILE_SORT_PREFIX: u64 = 1;

actions!(
    pull_requests,
    [
        /// Moves to the next review thread in the pull request's changes.
        GoToNextThread,
        /// Moves to the previous review thread in the pull request's changes.
        GoToPreviousThread,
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
    diff: Entity<BufferDiff>,
}

#[derive(Default)]
pub(crate) struct RowMap {
    pub(crate) by_row: HashMap<u32, (language::BufferId, DiffSide, u32)>,
    pub(crate) right: HashMap<(language::BufferId, u32), u32>,
    pub(crate) left: HashMap<(language::BufferId, u32), u32>,
}

pub(crate) struct ThreadBlock {
    block_id: CustomBlockId,
    pub(crate) view: Entity<ThreadView>,
    pub(crate) row: u32,
}

pub(crate) struct DraftBlock {
    block_id: CustomBlockId,
    pub(crate) view: Entity<DraftView>,
}

pub struct PullRequestDiff {
    workspace: WeakEntity<Workspace>,
    store: Entity<PullRequestStore>,
    pull_request: Entity<PullRequest>,
    project: Entity<Project>,
    language_registry: Arc<LanguageRegistry>,
    pub(crate) multibuffer: Entity<MultiBuffer>,
    editor: Entity<Editor>,
    pub(crate) files: Vec<LoadedFile>,
    loaded_head: Option<SharedString>,
    loading: bool,
    load_error: Option<SharedString>,
    reveal_path: Option<SharedString>,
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
        self.editor.focus_handle(cx)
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
    pub fn open(
        workspace: &mut Workspace,
        store: Entity<PullRequestStore>,
        repository: RepositoryName,
        number: u64,
        reveal_path: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let existing = workspace.items_of_type::<PullRequestDiff>(cx).find(|diff| {
            let pull_request = diff.read(cx).pull_request.read(cx);
            pull_request.number() == number && pull_request.repository() == &repository
        });
        if let Some(existing) = existing {
            workspace.activate_item(&existing, true, true, window, cx);
            if let Some(path) = reveal_path {
                existing.update(cx, |diff, cx| diff.reveal(path, window, cx));
            }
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
        let project = workspace.project().clone();
        let diff = cx.new(|cx| {
            Self::new(
                workspace_handle,
                store,
                pull_request,
                project,
                reveal_path,
                window,
                cx,
            )
        });
        workspace.add_item_to_active_pane(Box::new(diff), None, true, window, cx);
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        store: Entity<PullRequestStore>,
        pull_request: Entity<PullRequest>,
        project: Entity<Project>,
        reveal_path: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let language_registry = project.read(cx).languages().clone();
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = MultiBuffer::new(Capability::ReadOnly);
            multibuffer.set_all_diff_hunks_expanded(cx);
            multibuffer
        });
        let diff_view = cx.weak_entity();
        let editor = cx.new(|cx| {
            let mut editor =
                Editor::for_multibuffer(multibuffer.clone(), Some(project.clone()), window, cx);
            editor.set_read_only(true);
            editor.set_show_bookmarks(false, cx);
            editor.set_show_breakpoints(false, cx);
            editor.set_diff_hunk_renderer(Some(Arc::new(editor::HiddenDiffHunkRenderer)), cx);
            editor.register_addon(ReviewAddon { diff_view });
            editor
        });
        let handler_target = cx.weak_entity();
        editor.update(cx, |editor, cx| {
            editor.set_diff_review_handler(
                Some(Rc::new(move |range, window, cx| {
                    handler_target
                        .update(cx, |this, cx| this.start_draft(range, window, cx))
                        .log_err();
                })),
                cx,
            );
        });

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
            cx.subscribe(&editor, |_, _, event: &EditorEvent, cx| {
                cx.emit(event.clone());
            }),
        ];

        let mut this = Self {
            workspace,
            store,
            pull_request,
            project,
            language_registry,
            multibuffer,
            editor,
            files: Vec::new(),
            loaded_head: None,
            loading: false,
            load_error: None,
            reveal_path,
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

    pub fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    fn ensure_loaded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pull_request = self.pull_request.read(cx);
        let Some(details) = pull_request.details() else {
            return;
        };
        let head = details.head_ref_oid.clone();
        if self.loading || self.loaded_head.as_ref() == Some(&head) {
            return;
        }
        let Some(files) = pull_request.files().map(|files| files.to_vec()) else {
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
        let language_registry = self.language_registry.clone();
        self._load_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let contents = contents.await?;
                let worktree_id = worktree_id.context("the project has no worktree")?;
                let mut loaded = Vec::with_capacity(contents.len());
                for content in contents {
                    loaded.push(build_file(content, worktree_id, &language_registry, cx).await?);
                }
                anyhow::Ok(loaded)
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok(files) => {
                        this.loaded_head = Some(head);
                        this.set_files(files, window, cx);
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
        let block_ids: HashSet<CustomBlockId> = self
            .thread_blocks
            .drain()
            .map(|(_, block)| block.block_id)
            .chain(self.drafts.drain(..).map(|draft| draft.block_id))
            .collect();
        self.editor
            .update(cx, |editor, cx| editor.remove_blocks(block_ids, None, cx));
        self.multibuffer.update(cx, |multibuffer, cx| {
            multibuffer.clear(cx);
            for loaded in &files {
                let buffer_snapshot = loaded.buffer.read(cx).snapshot();
                let diff_snapshot = loaded.diff.read(cx).snapshot(cx);
                let mut ranges: Vec<Range<Point>> = diff_snapshot
                    .hunks(&buffer_snapshot)
                    .map(|hunk| hunk.buffer_range.to_point(&buffer_snapshot))
                    .collect();
                if ranges.is_empty() {
                    ranges.push(Point::zero()..buffer_snapshot.max_point());
                }
                let path_key = PathKey::with_sort_prefix(
                    FILE_SORT_PREFIX,
                    RelPath::from_unix_str(loaded.file.path.as_ref())
                        .map(|path| path.into_arc())
                        .unwrap_or_else(|_| RelPath::empty_arc()),
                );
                multibuffer.update_excerpts_for_path(
                    path_key,
                    loaded.buffer.clone(),
                    ranges,
                    multibuffer_context_lines(cx),
                    cx,
                );
                multibuffer.add_diff(loaded.diff.clone(), cx);
            }
        });
        self.files = files;
        self.sync_threads(cx);
        if let Some(path) = self.reveal_path.take() {
            self.reveal(path, window, cx);
        }
        cx.notify();
    }

    fn reveal(&mut self, path: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let Some(loaded) = self.files.iter().find(|loaded| loaded.file.path == path) else {
            self.reveal_path = Some(path);
            return;
        };
        let buffer_id = loaded.buffer.read(cx).remote_id();
        let snapshot = self.multibuffer.read(cx).snapshot(cx);
        let row_map = self.build_row_map(cx);
        let first_row = row_map
            .by_row
            .iter()
            .filter(|(_, (id, _, _))| *id == buffer_id)
            .map(|(row, _)| *row)
            .min();
        if let Some(row) = first_row {
            let anchor = snapshot.anchor_before(Point::new(row, 0));
            self.editor.update(cx, |editor, cx| {
                editor.change_selections(
                    SelectionEffects::scroll(editor::scroll::Autoscroll::top_relative(2.)),
                    window,
                    cx,
                    |selections| selections.select_anchor_ranges([anchor..anchor]),
                );
            });
            window.focus(&self.editor.focus_handle(cx), cx);
        }
    }

    fn file_for_buffer(&self, buffer_id: language::BufferId, cx: &App) -> Option<&LoadedFile> {
        self.files
            .iter()
            .find(|loaded| loaded.buffer.read(cx).remote_id() == buffer_id)
    }

    pub(crate) fn build_row_map(&self, cx: &App) -> RowMap {
        let snapshot = self.multibuffer.read(cx).snapshot(cx);
        // Deleted rows report the id of the diff's base text buffer.
        let base_buffers: HashMap<language::BufferId, language::BufferId> = self
            .files
            .iter()
            .map(|loaded| {
                (
                    loaded.diff.read(cx).base_text_buffer().read(cx).remote_id(),
                    loaded.buffer.read(cx).remote_id(),
                )
            })
            .collect();
        let mut map = RowMap::default();
        for info in snapshot.row_infos(MultiBufferRow(0)) {
            let (Some(buffer_id), Some(buffer_row), Some(row)) =
                (info.buffer_id, info.buffer_row, info.multibuffer_row)
            else {
                continue;
            };
            let (buffer_id, side) = if info.diff_status.is_some_and(|status| status.is_deleted()) {
                match base_buffers.get(&buffer_id) {
                    Some(buffer_id) => (*buffer_id, DiffSide::Left),
                    None => continue,
                }
            } else {
                (buffer_id, DiffSide::Right)
            };
            let lookup = match side {
                DiffSide::Left => &mut map.left,
                DiffSide::Right => &mut map.right,
            };
            if lookup.contains_key(&(buffer_id, buffer_row)) {
                continue;
            }
            lookup.insert((buffer_id, buffer_row), row.0);
            map.by_row.insert(row.0, (buffer_id, side, buffer_row));
        }
        map
    }

    /// Finds the multibuffer row a thread should be displayed under.
    fn row_for_thread(&self, thread: &ReviewThread, row_map: &RowMap, cx: &App) -> Option<u32> {
        let loaded = self
            .files
            .iter()
            .find(|loaded| loaded.file.path == thread.path)?;
        let buffer_id = loaded.buffer.read(cx).remote_id();
        // Outdated threads refer to an older version of the file, so like
        // GitHub's file view they are only listed in the description.
        let line = thread.line?.checked_sub(1)?;
        match thread.diff_side {
            DiffSide::Right => row_map.right.get(&(buffer_id, line)).copied(),
            DiffSide::Left => row_map.left.get(&(buffer_id, line)).copied().or_else(|| {
                let buffer_snapshot = loaded.buffer.read(cx).text_snapshot();
                let buffer_point = loaded
                    .diff
                    .read(cx)
                    .snapshot(cx)
                    .base_text_point_to_buffer_point(Point::new(line, 0), &buffer_snapshot);
                row_map.right.get(&(buffer_id, buffer_point.row)).copied()
            }),
        }
    }

    fn sync_threads(&mut self, cx: &mut Context<Self>) {
        if self.files.is_empty() {
            return;
        }
        let Some(details) = self.pull_request.read(cx).details().cloned() else {
            return;
        };
        let row_map = self.build_row_map(cx);
        let snapshot = self.multibuffer.read(cx).snapshot(cx);
        let hide_resolved = self.hide_resolved;

        let mut desired: HashMap<SharedString, (ReviewThread, u32)> = HashMap::default();
        for thread in &details.review_threads {
            if hide_resolved && thread.is_resolved {
                continue;
            }
            if let Some(row) = self.row_for_thread(thread, &row_map, cx) {
                desired.insert(thread.id.clone(), (thread.clone(), row));
            }
        }

        let mut removed = HashSet::default();
        self.thread_blocks
            .retain(|id, block| match desired.get(id) {
                Some((_, row)) if *row == block.row => true,
                _ => {
                    removed.insert(block.block_id);
                    false
                }
            });

        let mut new_blocks = Vec::new();
        for (id, (thread, row)) in desired {
            if let Some(block) = self.thread_blocks.get(&id) {
                block
                    .view
                    .update(cx, |view, cx| view.set_thread(thread, cx));
                continue;
            }
            let view = cx.new(|cx| {
                ThreadView::new(
                    thread,
                    self.pull_request.clone(),
                    self.workspace.clone(),
                    self.language_registry.clone(),
                    cx,
                )
            });
            let anchor =
                snapshot.anchor_after(Point::new(row, snapshot.line_len(MultiBufferRow(row))));
            new_blocks.push((id, row, view, anchor));
        }

        self.editor.update(cx, |editor, cx| {
            editor.remove_blocks(removed, None, cx);
        });
        if new_blocks.is_empty() {
            return;
        }
        let properties: Vec<_> = new_blocks
            .iter()
            .map(|(_, _, view, anchor)| thread_block_properties(*anchor, view.clone()))
            .collect();
        let block_ids = self
            .editor
            .update(cx, |editor, cx| editor.insert_blocks(properties, None, cx));
        for ((id, row, view, _), block_id) in new_blocks.into_iter().zip(block_ids) {
            self.thread_blocks.insert(
                id,
                ThreadBlock {
                    block_id,
                    view,
                    row,
                },
            );
        }
    }

    pub(crate) fn start_draft(
        &mut self,
        range: Range<Anchor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pull_request.read(cx).details().is_none() {
            return;
        }
        let snapshot = self.multibuffer.read(cx).snapshot(cx);
        let start_row = range.start.to_point(&snapshot).row;
        let end_row = range.end.to_point(&snapshot).row;
        let row_map = self.build_row_map(cx);
        let Some(&(buffer_id, end_side, end_line)) = row_map.by_row.get(&end_row) else {
            return;
        };
        let start = (start_row..=end_row)
            .filter_map(|row| row_map.by_row.get(&row))
            .find(|(id, _, _)| *id == buffer_id)
            .copied();
        let Some(loaded) = self.file_for_buffer(buffer_id, cx) else {
            return;
        };
        let path = loaded.file.path.to_string();
        let (start_side, start_line) = match start {
            Some((_, side, line)) => (side, line),
            None => (end_side, end_line),
        };
        let target = NewReviewThread {
            path,
            body: String::new(),
            line: end_line + 1,
            side: end_side,
            start_line: Some(start_line + 1),
            start_side: Some(start_side),
        };
        let anchor = snapshot.anchor_after(Point::new(
            end_row,
            snapshot.line_len(MultiBufferRow(end_row)),
        ));
        let diff_view = cx.weak_entity();
        let on_close: Rc<dyn Fn(&Entity<DraftView>, &mut App)> = Rc::new(move |draft, cx| {
            diff_view
                .update(cx, |diff_view, cx| diff_view.remove_draft(draft, cx))
                .log_err();
        });
        let suggestion =
            (start_side == DiffSide::Right && end_side == DiffSide::Right).then(|| {
                let buffer = loaded.buffer.read(cx).snapshot();
                let end = Point::new(end_line, buffer.line_len(end_line));
                buffer
                    .text_for_range(Point::new(start_line.min(end_line), 0)..end)
                    .collect::<String>()
            });
        let workspace = self.workspace.clone();
        let view = cx.new(|cx| {
            DraftView::new(
                target,
                suggestion,
                self.pull_request.clone(),
                workspace,
                on_close,
                window,
                cx,
            )
        });
        let block_ids = self.editor.update(cx, |editor, cx| {
            editor.insert_blocks([thread_block_properties(anchor, view.clone())], None, cx)
        });
        if let Some(block_id) = block_ids.into_iter().next() {
            self.drafts.push(DraftBlock {
                block_id,
                view: view.clone(),
            });
        }
        let focus_handle = view.read(cx).editor.focus_handle(cx);
        window.focus(&focus_handle, cx);
    }

    pub(crate) fn go_to_thread(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut rows: Vec<u32> = self.thread_blocks.values().map(|block| block.row).collect();
        rows.sort_unstable();
        rows.dedup();
        if rows.is_empty() {
            return;
        }
        let snapshot = self.multibuffer.read(cx).snapshot(cx);
        let cursor_row = self
            .editor
            .read(cx)
            .selections
            .newest_anchor()
            .head()
            .to_point(&snapshot)
            .row;
        let target = if forward {
            rows.iter().find(|row| **row > cursor_row).or(rows.first())
        } else {
            rows.iter()
                .rev()
                .find(|row| **row < cursor_row)
                .or(rows.last())
        };
        let Some(&row) = target else {
            return;
        };
        let anchor = snapshot.anchor_before(Point::new(row, 0));
        self.editor.update(cx, |editor, cx| {
            editor.change_selections(
                SelectionEffects::scroll(editor::scroll::Autoscroll::top_relative(4.)),
                window,
                cx,
                |selections| selections.select_anchor_ranges([anchor..anchor]),
            );
        });
        window.focus(&self.editor.focus_handle(cx), cx);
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
        let Some(buffer_id) = self
            .files
            .iter()
            .find(|loaded| loaded.file.path.as_ref() == path)
            .map(|loaded| loaded.buffer.read(cx).remote_id())
        else {
            return;
        };
        let row_map = self.build_row_map(cx);
        let rows = match side {
            DiffSide::Left => &row_map.left,
            DiffSide::Right => &row_map.right,
        };
        let Some(row) = line
            .checked_sub(1)
            .and_then(|line| rows.get(&(buffer_id, line)))
        else {
            return;
        };
        let snapshot = self.multibuffer.read(cx).snapshot(cx);
        let start = snapshot.anchor_after(Point::new(*row, 0));
        let end = snapshot.anchor_before(Point::new(*row, snapshot.line_len(MultiBufferRow(*row))));
        self.start_draft(start..end, window, cx);
    }

    fn remove_draft(&mut self, view: &Entity<DraftView>, cx: &mut Context<Self>) {
        let mut removed = HashSet::default();
        self.drafts.retain(|draft| {
            if &draft.view == view {
                removed.insert(draft.block_id);
                false
            } else {
                true
            }
        });
        self.editor
            .update(cx, |editor, cx| editor.remove_blocks(removed, None, cx));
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
                                if viewed
                                    && let Some(buffer_id) = this
                                        .files
                                        .iter()
                                        .find(|loaded| loaded.file.path == toggle_path)
                                        .map(|loaded| loaded.buffer.read(cx).remote_id())
                                {
                                    this.editor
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
                    .child(
                        Checkbox::new("hide-resolved", ToggleState::from(self.hide_resolved))
                            .label("Hide Resolved")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                                this.set_hide_resolved(state.selected(), cx)
                            })),
                    )
                    .child(
                        IconButton::new("previous-thread", IconName::ArrowUp)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::for_action_title(
                                "Previous Review Thread",
                                &GoToPreviousThread,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.go_to_thread(false, window, cx)
                            })),
                    )
                    .child(
                        IconButton::new("next-thread", IconName::ArrowDown)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::for_action_title(
                                "Next Review Thread",
                                &GoToNextThread,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.go_to_thread(true, window, cx)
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

async fn build_file(
    content: FileContents,
    worktree_id: WorktreeId,
    language_registry: &Arc<LanguageRegistry>,
    cx: &mut AsyncWindowContext,
) -> Result<LoadedFile> {
    let FileContents { file, base, head } = content;
    let is_binary = base.as_ref().is_some_and(|blob| blob.is_binary)
        || head.as_ref().is_some_and(|blob| blob.is_binary);
    let is_deleted = head.is_none();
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
    let buffer = cx.new(|cx| {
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
    });
    let buffer_snapshot = cx.update(|_, cx| buffer.read(cx).snapshot())?;
    let diff = cx.new(|cx| {
        BufferDiff::new(
            &buffer_snapshot.text,
            language,
            Some(language_registry.clone()),
            cx,
        )
    });
    diff.update(cx, |diff, cx| {
        diff.set_base_text(
            old_text.map(|text| Arc::from(text.as_str())),
            buffer_snapshot.text.clone(),
            cx,
        )
    })
    .await;
    Ok(LoadedFile { file, buffer, diff })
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
    collapsed: bool,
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
                                    .gap_1()
                                    .child(div().flex_1())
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
                                            let editor = new_comment_editor("Reply…", window, cx);
                                            window.focus(&editor.focus_handle(cx), cx);
                                            this.reply_editor = Some(editor);
                                            cx.notify();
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
                    .child(div().flex_1())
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
                            "Loading changes…"
                        } else {
                            "No changed files"
                        })
                        .color(Color::Muted),
                    )
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .child(self.editor.clone())
                    .into_any_element()
            })
    }
}

impl Item for PullRequestDiff {
    type Event = EditorEvent;

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(0, cx))
            .color(params.text_color())
            .truncate()
            .into_any_element()
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        format!("Changes in #{}", self.pull_request.read(cx).number()).into()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::FileDiff))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        let pull_request = self.pull_request.read(cx);
        Some(
            format!(
                "Changes in #{}: {}",
                pull_request.number(),
                pull_request.title()
            )
            .into(),
        )
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.deactivated(window, cx));
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        _: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            Some(self.editor.clone().into())
        } else {
            None
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.editor.clone()))
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, _| {
            editor.set_nav_history(Some(nav_history));
        });
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor
            .update(cx, |editor, cx| editor.navigate(data, window, cx))
    }
}
