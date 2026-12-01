//! Shows the review threads of the checked out pull request in regular editors.

use std::{ops::Range, rc::Rc, sync::Arc};

use collections::{HashMap, HashSet};
use editor::{Addon, Anchor, Editor, display_map::CustomBlockId};
use gpui::{
    App, AppContext as _, Context, Entity, Focusable as _, SharedString, Subscription, WeakEntity,
    Window,
};
use language::{LanguageRegistry, Point};
use multi_buffer::{MultiBufferRow, ToPoint as _};
use project::Project;
use settings::{Settings as _, SettingsStore};
use util::ResultExt as _;
use workspace::Workspace;

use crate::{
    PullRequestsSettings,
    api::{DiffSide, NewReviewThread, ReviewThread},
    diff_view::{DraftView, ThreadView, thread_block_properties},
    pull_request::{PullRequest, PullRequestEvent},
    store::{PullRequestStore, PullRequestStoreEvent},
};

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|editor: &mut Editor, window, cx| {
        let Some(window) = window else {
            return;
        };
        if !editor.mode().is_full() || editor.buffer().read(cx).as_singleton().is_none() {
            return;
        }
        let Some(project) = editor.project().cloned() else {
            return;
        };
        let Some(store) = PullRequestStore::for_project(&project, cx) else {
            return;
        };
        let editor_handle = cx.weak_entity();
        let comments = cx.new(|cx| EditorComments::new(editor_handle, store, project, window, cx));
        editor.register_addon(EditorCommentsAddon {
            _comments: comments,
        });
    })
    .detach();
}

pub(crate) struct EditorCommentsAddon {
    pub(crate) _comments: Entity<EditorComments>,
}

impl Addon for EditorCommentsAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub(crate) struct ThreadBlock {
    block_id: CustomBlockId,
    view: Entity<ThreadView>,
    row: u32,
}

pub(crate) struct EditorComments {
    editor: WeakEntity<Editor>,
    store: Entity<PullRequestStore>,
    project: Entity<Project>,
    language_registry: Arc<LanguageRegistry>,
    pull_request: Option<(Entity<PullRequest>, Subscription)>,
    pub(crate) threads: HashMap<SharedString, ThreadBlock>,
    drafts: Vec<(CustomBlockId, Entity<DraftView>)>,
    pub(crate) handler_installed: bool,
    _subscriptions: Vec<Subscription>,
}

impl EditorComments {
    fn new(
        editor: WeakEntity<Editor>,
        store: Entity<PullRequestStore>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.subscribe(&store, |this, _, event, cx| {
            if matches!(
                event,
                PullRequestStoreEvent::CurrentBranchPullRequestChanged
                    | PullRequestStoreEvent::ContextChanged
                    | PullRequestStoreEvent::SessionChanged
            ) {
                this.update_pull_request(cx);
            }
        });
        let language_registry = project.read(cx).languages().clone();
        let this = Self {
            editor,
            store,
            project,
            language_registry,
            pull_request: None,
            threads: HashMap::default(),
            drafts: Vec::new(),
            handler_installed: false,
            _subscriptions: vec![
                subscription,
                cx.observe_global::<SettingsStore>(|this, cx| this.sync(cx)),
            ],
        };
        // Defer so the editor has finished being constructed.
        cx.defer_in(window, |this, _, cx| this.update_pull_request(cx));
        this
    }

    fn workspace(&self, cx: &App) -> WeakEntity<Workspace> {
        self.editor
            .upgrade()
            .and_then(|editor| editor.read(cx).workspace())
            .map(|workspace| workspace.downgrade())
            .unwrap_or_else(WeakEntity::new_invalid)
    }

    fn update_pull_request(&mut self, cx: &mut Context<Self>) {
        let current = self.store.read(cx).current_branch_pull_request().cloned();
        let same = match (&self.pull_request, &current) {
            (Some((model, _)), Some(current)) => {
                let model = model.read(cx);
                model.number() == current.number && model.repository() == &current.repository
            }
            (None, None) => true,
            _ => false,
        };
        if same {
            self.sync(cx);
            return;
        }
        self.pull_request = None;
        if let Some(current) = current {
            let model = self.store.update(cx, |store, cx| {
                store.pull_request(current.repository.clone(), current.number, cx)
            });
            if let Some(model) = model.log_err() {
                model.update(cx, |model, cx| model.ensure_files_loaded(cx));
                let subscription = cx.subscribe(&model, |this, model, event, cx| match event {
                    PullRequestEvent::DetailsChanged => {
                        model.update(cx, |model, cx| model.ensure_files_loaded(cx));
                        this.sync(cx);
                    }
                    PullRequestEvent::FilesChanged => this.sync(cx),
                    _ => {}
                });
                self.pull_request = Some((model, subscription));
            }
        }
        self.sync(cx);
    }

    /// The editor's file, relative to the pull request's repository.
    fn repository_path(&self, cx: &App) -> Option<String> {
        let editor = self.editor.upgrade()?;
        let buffer = editor.read(cx).buffer().read(cx).as_singleton()?;
        let buffer_id = buffer.read(cx).remote_id();
        let context_repository = self.store.read(cx).context()?.git_repository.clone();
        let (repository, path) = self
            .project
            .read(cx)
            .git_store()
            .read(cx)
            .repository_and_path_for_buffer_id(buffer_id, cx)?;
        (repository == context_repository).then(|| path.as_unix_str().to_string())
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        let block_ids: HashSet<CustomBlockId> = self
            .threads
            .drain()
            .map(|(_, block)| block.block_id)
            .chain(self.drafts.drain(..).map(|(block_id, _)| block_id))
            .collect();
        let handler_installed = std::mem::take(&mut self.handler_installed);
        if let Some(editor) = self.editor.upgrade() {
            editor.update(cx, |editor, cx| {
                editor.remove_blocks(block_ids, None, cx);
                if handler_installed {
                    editor.set_diff_review_handler(None, cx);
                }
            });
        }
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let Some(model) = self.pull_request.as_ref().map(|(model, _)| model.clone()) else {
            self.clear(cx);
            return;
        };
        if !PullRequestsSettings::get_global(cx).show_comments_in_editors {
            self.clear(cx);
            return;
        }
        let Some(details) = model.read(cx).details().cloned() else {
            return;
        };
        let path = self.repository_path(cx);
        let checked_out = self.store.read(cx).is_checked_out(&details);
        let (Some(path), true) = (path, checked_out) else {
            self.clear(cx);
            return;
        };
        let Some(editor) = self.editor.upgrade() else {
            return;
        };

        let file_in_pull_request = model
            .read(cx)
            .files()
            .is_some_and(|files| files.iter().any(|file| file.path.as_ref() == path));
        if file_in_pull_request && !self.handler_installed {
            let this = cx.weak_entity();
            editor.update(cx, |editor, cx| {
                editor.set_diff_review_handler(
                    Some(Rc::new(move |range, window, cx| {
                        this.update(cx, |this, cx| this.start_draft(range, window, cx))
                            .log_err();
                    })),
                    cx,
                );
            });
            self.handler_installed = true;
        }

        let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
        let max_row = snapshot.max_point().row;
        let mut desired: HashMap<SharedString, (ReviewThread, u32)> = HashMap::default();
        for thread in &details.review_threads {
            if thread.path.as_ref() != path || thread.diff_side != DiffSide::Right {
                continue;
            }
            // Outdated threads have no position in the current version of the file.
            let Some(row) = thread.line.and_then(|line| line.checked_sub(1)) else {
                continue;
            };
            if row <= max_row {
                desired.insert(thread.id.clone(), (thread.clone(), row));
            }
        }

        let mut removed = HashSet::default();
        self.threads.retain(|id, block| match desired.get(id) {
            Some((_, row)) if *row == block.row => true,
            _ => {
                removed.insert(block.block_id);
                false
            }
        });
        let mut new_blocks = Vec::new();
        for (id, (thread, row)) in desired {
            if let Some(block) = self.threads.get(&id) {
                block
                    .view
                    .update(cx, |view, cx| view.set_thread(thread, cx));
                continue;
            }
            let workspace = self.workspace(cx);
            let view = cx.new(|cx| {
                ThreadView::new(
                    thread,
                    model.clone(),
                    workspace,
                    self.language_registry.clone(),
                    cx,
                )
            });
            let anchor =
                snapshot.anchor_after(Point::new(row, snapshot.line_len(MultiBufferRow(row))));
            new_blocks.push((id, row, view, anchor));
        }
        let properties: Vec<_> = new_blocks
            .iter()
            .map(|(_, _, view, anchor)| thread_block_properties(*anchor, view.clone()))
            .collect();
        let block_ids = editor.update(cx, |editor, cx| {
            editor.remove_blocks(removed, None, cx);
            editor.insert_blocks(properties, None, cx)
        });
        for ((id, row, view, _), block_id) in new_blocks.into_iter().zip(block_ids) {
            self.threads.insert(
                id,
                ThreadBlock {
                    block_id,
                    view,
                    row,
                },
            );
        }
    }

    fn start_draft(&mut self, range: Range<Anchor>, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(model), Some(path), Some(editor)) = (
            self.pull_request.as_ref().map(|(model, _)| model.clone()),
            self.repository_path(cx),
            self.editor.upgrade(),
        ) else {
            return;
        };
        let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
        let start_row = range.start.to_point(&snapshot).row;
        let end_row = range.end.to_point(&snapshot).row;
        let target = NewReviewThread {
            path,
            body: String::new(),
            line: end_row + 1,
            side: DiffSide::Right,
            start_line: Some(start_row + 1),
            start_side: Some(DiffSide::Right),
        };
        let anchor = snapshot.anchor_after(Point::new(
            end_row,
            snapshot.line_len(MultiBufferRow(end_row)),
        ));
        let this = cx.weak_entity();
        let on_close: Rc<dyn Fn(&Entity<DraftView>, &mut App)> = Rc::new(move |draft, cx| {
            this.update(cx, |this, cx| this.remove_draft(draft, cx))
                .log_err();
        });
        let workspace = self.workspace(cx);
        let suggestion = {
            let end = Point::new(end_row, snapshot.line_len(MultiBufferRow(end_row)));
            snapshot
                .text_for_range(Point::new(start_row, 0)..end)
                .collect::<String>()
        };
        let view = cx.new(|cx| {
            DraftView::new(
                target,
                Some(suggestion),
                model,
                workspace,
                on_close,
                window,
                cx,
            )
        });
        let block_ids = editor.update(cx, |editor, cx| {
            editor.insert_blocks([thread_block_properties(anchor, view.clone())], None, cx)
        });
        if let Some(block_id) = block_ids.into_iter().next() {
            self.drafts.push((block_id, view.clone()));
        }
        let focus_handle = view.read(cx).editor().focus_handle(cx);
        window.focus(&focus_handle, cx);
    }

    fn remove_draft(&mut self, draft: &Entity<DraftView>, cx: &mut Context<Self>) {
        let mut removed = HashSet::default();
        self.drafts.retain(|(block_id, view)| {
            if view == draft {
                removed.insert(*block_id);
                false
            } else {
                true
            }
        });
        if let Some(editor) = self.editor.upgrade() {
            editor.update(cx, |editor, cx| editor.remove_blocks(removed, None, cx));
        }
    }
}
