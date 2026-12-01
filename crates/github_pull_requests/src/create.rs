use std::path::PathBuf;

use anyhow::{Context as _, Result, anyhow, bail};
use editor::Editor;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, SharedString,
    Task, WeakEntity,
};
use ui::{
    Checkbox, ContextMenu, Modal, ModalFooter, ModalHeader, PopoverMenu, Section, ToggleState,
    prelude::*,
};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use crate::{
    api::{NewPullRequest, RepositoryName},
    components::{new_comment_editor, render_comment_editor},
    overview::PullRequestOverview,
    store::PullRequestStore,
};

pub struct CreatePullRequestModal {
    workspace: WeakEntity<Workspace>,
    store: Entity<PullRequestStore>,
    base_repositories: Vec<RepositoryName>,
    base_repository: RepositoryName,
    head_repository: RepositoryName,
    head_remote: SharedString,
    branch: SharedString,
    needs_push: bool,
    work_directory: PathBuf,
    base_branch_editor: Entity<Editor>,
    title_editor: Entity<Editor>,
    body_editor: Entity<Editor>,
    draft: bool,
    error: Option<SharedString>,
    creating: Option<Task<()>>,
    _tasks: Vec<Task<()>>,
}

impl EventEmitter<DismissEvent> for CreatePullRequestModal {}

impl ModalView for CreatePullRequestModal {}

impl Focusable for CreatePullRequestModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.title_editor.focus_handle(cx)
    }
}

struct CreateTarget {
    base_repositories: Vec<RepositoryName>,
    base_repository: RepositoryName,
    head_repository: RepositoryName,
    head_remote: SharedString,
    branch: SharedString,
    needs_push: bool,
    work_directory: PathBuf,
    default_title: String,
}

fn create_target(store: &Entity<PullRequestStore>, cx: &App) -> Result<CreateTarget> {
    let context = store
        .read(cx)
        .context()
        .cloned()
        .context("The active repository has no GitHub remote")?;
    let branch = context
        .current_branch
        .clone()
        .context("Check out a branch before creating a pull request")?;
    let (head_remote, remote_branch) = match &context.upstream {
        Some((remote, remote_branch)) => (remote.clone(), Some(remote_branch.clone())),
        None => (
            context
                .remotes
                .iter()
                .find(|remote| remote.remote_name.as_ref() == "origin")
                .or_else(|| context.remotes.first())
                .map(|remote| remote.remote_name.clone())
                .context("No GitHub remote to push the branch to")?,
            None,
        ),
    };
    let head_repository = context
        .remotes
        .iter()
        .find(|remote| remote.remote_name == head_remote)
        .map(|remote| remote.repository.clone())
        .with_context(|| format!("The remote {head_remote} does not point at GitHub"))?;

    let mut base_repositories: Vec<RepositoryName> = Vec::new();
    for remote in &context.remotes {
        if !base_repositories.contains(&remote.repository) {
            base_repositories.push(remote.repository.clone());
        }
    }
    let default_title = context
        .git_repository
        .read(cx)
        .snapshot()
        .head_commit
        .as_ref()
        .map(|commit| {
            commit
                .message
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| humanize_branch(&branch));
    Ok(CreateTarget {
        base_repositories,
        base_repository: context.selected.clone(),
        head_repository,
        head_remote,
        branch: remote_branch.unwrap_or(branch),
        needs_push: context.upstream.is_none(),
        work_directory: context.work_directory,
        default_title,
    })
}

impl CreatePullRequestModal {
    fn new(
        workspace: WeakEntity<Workspace>,
        store: Entity<PullRequestStore>,
        target: CreateTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let base_branch_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Base branch", window, cx);
            editor
        });
        let title_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Title", window, cx);
            editor
        });
        let body_editor = new_comment_editor("Description (Markdown supported)…", window, cx);
        title_editor.update(cx, |editor, cx| {
            editor.set_text(target.default_title.clone(), window, cx)
        });

        let mut this = Self {
            workspace,
            store,
            base_repositories: target.base_repositories,
            base_repository: target.base_repository,
            head_repository: target.head_repository,
            head_remote: target.head_remote,
            branch: target.branch,
            needs_push: target.needs_push,
            work_directory: target.work_directory,
            base_branch_editor,
            title_editor,
            body_editor,
            draft: false,
            error: None,
            creating: None,
            _tasks: Vec::new(),
        };
        this.load_defaults(window, cx);
        this
    }

    fn load_defaults(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let info = self.store.update(cx, |store, cx| {
            store.repository_info(&self.base_repository, cx)
        });
        let template_path = self.work_directory.clone();
        self._tasks.push(cx.spawn_in(window, async move |this, cx| {
            let template = cx
                .background_spawn(async move { read_pull_request_template(&template_path) })
                .await;
            if let Some(info) = info.await.log_err() {
                this.update_in(cx, |this, window, cx| {
                    if let Some(default_branch) = info.default_branch
                        && this.base_branch_editor.read(cx).text(cx).is_empty()
                    {
                        this.base_branch_editor.update(cx, |editor, cx| {
                            editor.set_text(default_branch.to_string(), window, cx)
                        });
                    }
                })
                .log_err();
            }
            if let Some(template) = template {
                this.update_in(cx, |this, window, cx| {
                    if this.body_editor.read(cx).text(cx).is_empty() {
                        this.body_editor
                            .update(cx, |editor, cx| editor.set_text(template, window, cx));
                    }
                })
                .log_err();
            }
        }));
    }

    fn create(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.creating.is_some() {
            return;
        }
        let title = self.title_editor.read(cx).text(cx).trim().to_string();
        let body = self.body_editor.read(cx).text(cx);
        let base_branch = self.base_branch_editor.read(cx).text(cx).trim().to_string();
        if title.is_empty() {
            self.error = Some("A title is required".into());
            cx.notify();
            return;
        }
        if base_branch.is_empty() {
            self.error = Some("A base branch is required".into());
            cx.notify();
            return;
        }
        let Some(client) = self.store.read(cx).client(cx) else {
            self.error = Some("Sign in to GitHub first".into());
            cx.notify();
            return;
        };
        let base_info = self.store.update(cx, |store, cx| {
            store.repository_info(&self.base_repository, cx)
        });
        let head_info = self.store.update(cx, |store, cx| {
            store.repository_info(&self.head_repository, cx)
        });
        let needs_push = self.needs_push;
        let work_directory = self.work_directory.clone();
        let head_remote = self.head_remote.to_string();
        let branch = self.branch.to_string();
        let draft = self.draft;
        let base_repository = self.base_repository.clone();
        let store = self.store.clone();
        let workspace = self.workspace.clone();
        self.error = None;
        self.creating = Some(cx.spawn_in(window, async move |this, cx| {
            let result = async {
                if needs_push {
                    push_branch(&work_directory, &head_remote, &branch).await?;
                }
                let base_info = base_info.await?;
                let head_info = head_info.await?;
                let head_repository_id =
                    (head_info.id != base_info.id).then(|| head_info.id.to_string());
                let pull_request = NewPullRequest {
                    repository_id: base_info.id.to_string(),
                    base_ref_name: base_branch,
                    head_ref_name: branch,
                    head_repository_id,
                    title,
                    body,
                    draft,
                };
                cx.background_spawn(async move { client.create_pull_request(&pull_request).await })
                    .await
            }
            .await;
            match result {
                Ok(created) => {
                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            store.update(cx, |store, cx| {
                                store.notify_pull_requests_changed(cx);
                                store.notify_pull_requests_changed_after(
                                    std::time::Duration::from_secs(5),
                                    cx,
                                );
                            });
                            PullRequestOverview::open(
                                workspace,
                                store.clone(),
                                base_repository,
                                created.number,
                                window,
                                cx,
                            );
                        })
                        .log_err();
                    this.update(cx, |_, cx| cx.emit(DismissEvent)).log_err();
                }
                Err(error) => {
                    this.update(cx, |this, cx| {
                        this.creating = None;
                        this.error = Some(format!("{error:#}").into());
                        cx.notify();
                    })
                    .log_err();
                }
            }
        }));
        cx.notify();
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }
}

fn humanize_branch(branch: &str) -> String {
    let name = branch.rsplit('/').next().unwrap_or(branch);
    let words = name.replace(['-', '_'], " ");
    let mut characters = words.trim().chars();
    match characters.next() {
        Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
        None => branch.to_string(),
    }
}

fn read_pull_request_template(work_directory: &std::path::Path) -> Option<String> {
    let candidates = [
        ".github/pull_request_template.md",
        ".github/PULL_REQUEST_TEMPLATE.md",
        "pull_request_template.md",
        "PULL_REQUEST_TEMPLATE.md",
        "docs/pull_request_template.md",
        ".github/PULL_REQUEST_TEMPLATE/pull_request_template.md",
    ];
    candidates
        .iter()
        .find_map(|candidate| std::fs::read_to_string(work_directory.join(candidate)).ok())
}

async fn push_branch(work_directory: &std::path::Path, remote: &str, branch: &str) -> Result<()> {
    let output = util::command::new_command("git")
        .current_dir(work_directory)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["push", "--set-upstream", remote, branch])
        .output()
        .await
        .context("failed to run git push")?;
    if !output.status.success() {
        bail!(
            "git push failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

impl Render for CreatePullRequestModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let creating = self.creating.is_some();
        let base_repositories = self.base_repositories.clone();
        let this = cx.entity().downgrade();
        let head_label = format!("{}:{}", self.head_repository.owner, self.branch);
        v_flex()
            .key_context("CreatePullRequestModal")
            .elevation_3(cx)
            .w(rems(40.))
            .on_action(cx.listener(Self::create))
            .on_action(cx.listener(Self::cancel))
            .child(
                Modal::new("create-pull-request", None)
                    .header(
                        ModalHeader::new()
                            .icon(Icon::new(IconName::PullRequest))
                            .headline("Create Pull Request"),
                    )
                    .section(
                        Section::new().child(
                            v_flex()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .flex_wrap()
                                        .child(Label::new("Merge").size(LabelSize::Small).color(Color::Muted))
                                        .child(Label::new(head_label).size(LabelSize::Small).color(Color::Accent))
                                        .child(Label::new("into").size(LabelSize::Small).color(Color::Muted))
                                        .child(
                                            PopoverMenu::new("base-repository")
                                                .trigger(
                                                    Button::new("base-repository-button", self.base_repository.to_string())
                                                        .style(ButtonStyle::Subtle)
                                                        .label_size(LabelSize::Small)
                                                        .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                                                )
                                                .menu(move |window, cx| {
                                                    let this = this.clone();
                                                    let base_repositories = base_repositories.clone();
                                                    Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                                                        for repository in base_repositories {
                                                            let this = this.clone();
                                                            menu = menu.entry(repository.to_string(), None, move |window, cx| {
                                                                this.update(cx, |this, cx| {
                                                                    this.base_repository = repository.clone();
                                                                    this.base_branch_editor.update(cx, |editor, cx| editor.set_text("", window, cx));
                                                                    this.load_defaults(window, cx);
                                                                    cx.notify();
                                                                })
                                                                .log_err();
                                                            });
                                                        }
                                                        menu
                                                    }))
                                                }),
                                        )
                                        .child(div().w(px(160.)).child(render_comment_editor(&self.base_branch_editor, cx))),
                                )
                                .when(self.needs_push, |this| {
                                    this.child(
                                        Label::new(format!(
                                            "The branch will be pushed to {} first.",
                                            self.head_remote
                                        ))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                    )
                                })
                                .child(render_comment_editor(&self.title_editor, cx))
                                .child(render_comment_editor(&self.body_editor, cx))
                                .child(
                                    Checkbox::new("draft", ToggleState::from(self.draft))
                                        .label("Create as draft")
                                        .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                                            this.draft = state.selected();
                                            cx.notify();
                                        })),
                                )
                                .when_some(self.error.clone(), |this, error| {
                                    this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
                                }),
                        ),
                    )
                    .footer(
                        ModalFooter::new().end_slot(
                            h_flex()
                                .gap_1()
                                .child(Button::new("cancel", "Cancel").on_click(cx.listener(
                                    |this, _, window, cx| this.cancel(&menu::Cancel, window, cx),
                                )))
                                .child(
                                    Button::new(
                                        "create",
                                        if creating { "Creating…" } else { "Create Pull Request" },
                                    )
                                    .style(ButtonStyle::Filled)
                                    .disabled(creating)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.create(&menu::Confirm, window, cx)
                                    })),
                                ),
                        ),
                    ),
            )
    }
}

pub fn open(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(store) = PullRequestStore::for_project(workspace.project(), cx) else {
        return;
    };
    let target =
        crate::store::ensure_signed_in(&store, cx).and_then(|()| create_target(&store, cx));
    let target = match target {
        Ok(target) => target,
        Err(error) => {
            workspace.show_error(anyhow!("{error:#}"), cx);
            return;
        }
    };
    let workspace_handle = cx.entity().downgrade();
    workspace.toggle_modal(window, cx, |window, cx| {
        CreatePullRequestModal::new(workspace_handle, store, target, window, cx)
    });
}
