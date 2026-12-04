pub mod api;
pub mod auth;
mod checkout;
pub mod comments_panel;
mod components;
mod create;
pub mod diff_view;
mod editor_comments;
#[cfg(any(test, feature = "test-support"))]
pub mod fake_github;
mod file_tree;
pub mod overview;
pub mod panel;
pub mod pull_request;
mod sign_in;
pub mod store;

#[cfg(test)]
mod pull_request_tests;

use std::sync::Arc;

use anyhow::anyhow;
use credentials_provider::CredentialsProvider;
use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, Render, SharedString, Subscription,
    WeakEntity, Window, actions,
};
use http_client::HttpClient;
use settings::{IntoGpui as _, RegisterSetting, Settings};
use ui::{ButtonCommon as _, Clickable as _, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    StatusItemView, Toast, Workspace,
    notifications::{NotificationId, NotifyTaskExt as _},
};

use crate::{
    api::PullRequestSummary,
    auth::GithubAuth,
    comments_panel::{PullRequestCommentsPanel, ToggleCommentsPanel},
    diff_view::PullRequestDiff,
    overview::PullRequestOverview,
    panel::{PullRequestsPanel, ToggleFocus},
    pull_request::PullRequest,
    sign_in::SignInModal,
    store::{PullRequestStore, PullRequestStoreEvent},
};

actions!(
    pull_requests,
    [
        /// Opens the pull request for the checked out branch.
        OpenCurrentBranchPullRequest,
        /// Opens the changes of the pull request for the checked out branch.
        ReviewCurrentBranchPullRequest,
        /// Creates a GitHub pull request for the checked out branch.
        CreatePullRequest,
        /// Signs in to GitHub with a personal access token.
        SignIn,
        /// Forgets the GitHub token stored in the keychain.
        SignOut,
        /// Reloads pull requests from GitHub.
        Refresh,
        /// Switches back to the repository's default branch.
        CheckoutDefaultBranch,
    ]
);

pub fn init(cx: &mut App) {
    let http = cx.http_client();
    let credentials = zed_credentials_provider::global(cx);
    init_with(http, credentials, cx);
}

pub fn init_with(
    http: Arc<dyn HttpClient>,
    credentials: Arc<dyn CredentialsProvider>,
    cx: &mut App,
) {
    GithubAuth::init(http, credentials, cx);
    editor_comments::init(cx);

    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<PullRequestsPanel>(window, cx);
        });
        workspace.register_action(|workspace, _: &ToggleCommentsPanel, window, cx| {
            workspace.toggle_panel_focus::<PullRequestCommentsPanel>(window, cx);
        });
        workspace.register_action(|workspace, _: &OpenCurrentBranchPullRequest, window, cx| {
            open_current_branch_pull_request(workspace, false, window, cx);
        });
        workspace.register_action(
            |workspace, _: &ReviewCurrentBranchPullRequest, window, cx| {
                open_current_branch_pull_request(workspace, true, window, cx);
            },
        );
        workspace.register_action(|workspace, _: &CreatePullRequest, window, cx| {
            create::open(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &SignIn, window, cx| {
            sign_in(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &SignOut, _, cx| {
            sign_out(workspace, cx);
        });
        workspace.register_action(|workspace, _: &CheckoutDefaultBranch, window, cx| {
            let Some(store) = PullRequestStore::for_project(workspace.project(), cx) else {
                return;
            };
            let task = store.update(cx, |store, cx| store.checkout_default_branch(cx));
            task.detach_and_notify_err(cx.entity().downgrade(), window, cx);
        });
    })
    .detach();
}

fn sign_in(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(store) = PullRequestStore::for_project(workspace.project(), cx) else {
        return;
    };
    let host = store
        .read(cx)
        .context()
        .map(|context| context.host.clone())
        .unwrap_or_else(api::GithubHost::github_com);
    let auth = store.read(cx).auth().clone();
    workspace.toggle_modal(window, cx, |window, cx| {
        SignInModal::new(auth, host, window, cx)
    });
}

fn sign_out(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
    let Some(store) = PullRequestStore::for_project(workspace.project(), cx) else {
        return;
    };
    let Some(host) = store.read(cx).context().map(|context| context.host.clone()) else {
        return;
    };
    let auth = store.read(cx).auth().clone();
    auth.update(cx, |auth, cx| auth.sign_out(host, cx))
        .detach_and_log_err(cx);
}

fn open_current_branch_pull_request(
    workspace: &mut Workspace,
    changes: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(store) = PullRequestStore::for_project(workspace.project(), cx) else {
        return;
    };
    if let Err(error) = store::ensure_signed_in(&store, cx) {
        workspace.show_error(error, cx);
        return;
    }
    let Some(summary) = store.read(cx).current_branch_pull_request().cloned() else {
        workspace.show_error(
            anyhow!("No pull request was found for the checked out branch"),
            cx,
        );
        return;
    };
    if changes {
        PullRequestDiff::open(
            workspace,
            store,
            summary.repository,
            summary.number,
            None,
            window,
            cx,
        );
    } else {
        PullRequestOverview::open(
            workspace,
            store,
            summary.repository,
            summary.number,
            window,
            cx,
        );
    }
}

#[derive(Clone, Debug, PartialEq, RegisterSetting)]
pub struct PullRequestsSettings {
    pub button: bool,
    pub dock: workspace::dock::DockPosition,
    pub default_width: gpui::Pixels,
    pub show_comments_in_editors: bool,
    pub tree_view: bool,
    pub queries: Vec<(SharedString, SharedString)>,
    pub comments_panel_button: bool,
    pub comments_panel_dock: workspace::dock::DockPosition,
}

impl Settings for PullRequestsSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let pull_requests = content.pull_requests.clone().unwrap_or_default();
        let comments_panel = pull_requests.comments_panel.clone().unwrap_or_default();
        Self {
            button: pull_requests.button.unwrap_or(true),
            dock: pull_requests
                .dock
                .map(Into::into)
                .unwrap_or(workspace::dock::DockPosition::Left),
            default_width: pull_requests
                .default_width
                .map(|width| width.into_gpui())
                .unwrap_or(gpui::px(320.)),
            show_comments_in_editors: pull_requests.show_comments_in_editors.unwrap_or(true),
            tree_view: pull_requests.tree_view.unwrap_or(true),
            queries: pull_requests
                .queries
                .unwrap_or_default()
                .into_iter()
                .map(|query| (query.label.into(), query.query.into()))
                .collect(),
            comments_panel_button: comments_panel.button.unwrap_or(true),
            comments_panel_dock: comments_panel
                .dock
                .map(Into::into)
                .unwrap_or(workspace::dock::DockPosition::Bottom),
        }
    }
}

/// Updates the workspace once the current update completes. Views use this to
/// open or activate items, which reads the active item and would otherwise
/// re-enter the view while it is still being updated.
pub(crate) fn defer_workspace_update(
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
    update: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
) {
    let workspace = workspace.clone();
    window.defer(cx, move |window, cx| {
        workspace
            .update(cx, |workspace, cx| update(workspace, window, cx))
            .log_err();
    });
}

struct CheckoutToast;

/// Checks out the pull request's branch and reports the outcome.
pub(crate) fn checkout_pull_request(
    pull_request: Entity<PullRequest>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(store) = pull_request.read(cx).store().upgrade() else {
        return;
    };
    let details = pull_request.read(cx).details().cloned();
    let client = pull_request.read(cx).client().clone();
    let repository = pull_request.read(cx).repository().clone();
    let number = pull_request.read(cx).number();
    let workspace_for_errors = workspace.clone();
    window
        .spawn(cx, async move |cx| {
            let details = match details {
                Some(details) => details,
                None => {
                    cx.background_spawn(
                        async move { client.pull_request(&repository, number).await },
                    )
                    .await?
                }
            };
            let branch = store
                .update(cx, |store, cx| store.checkout(&details, cx))
                .await?;
            workspace
                .update(cx, |workspace, cx| {
                    workspace.show_toast(
                        Toast::new(
                            NotificationId::unique::<CheckoutToast>(),
                            format!("Checked out pull request #{number} on branch {branch}"),
                        )
                        .autohide(),
                        cx,
                    );
                })
                .log_err();
            anyhow::Ok(())
        })
        .detach_and_notify_err(workspace_for_errors, window, cx);
}

/// Shows the pull request for the checked out branch in the status bar.
pub struct PullRequestStatusItem {
    workspace: WeakEntity<Workspace>,
    store: Option<Entity<PullRequestStore>>,
    _subscription: Option<Subscription>,
}

impl PullRequestStatusItem {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let store = PullRequestStore::for_project(workspace.project(), cx);
        let subscription = store.as_ref().map(|store| {
            cx.subscribe(store, |_, _, event, cx| {
                if matches!(
                    event,
                    PullRequestStoreEvent::CurrentBranchPullRequestChanged
                        | PullRequestStoreEvent::ContextChanged
                        | PullRequestStoreEvent::SessionChanged
                ) {
                    cx.notify();
                }
            })
        });
        Self {
            workspace: workspace.weak_handle(),
            store,
            _subscription: subscription,
        }
    }

    fn current(&self, cx: &App) -> Option<PullRequestSummary> {
        self.store
            .as_ref()?
            .read(cx)
            .current_branch_pull_request()
            .cloned()
    }
}

impl Render for PullRequestStatusItem {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(current) = self.current(cx) else {
            return div().into_any_element();
        };
        let (icon, color) = components::state_icon(current.state, current.is_draft);
        let tooltip = format!(
            "#{} {} ({})",
            current.number, current.title, current.author.login
        );
        let workspace = self.workspace.clone();
        let store = self.store.clone();
        Button::new("pull-request-status", format!("#{}", current.number))
            .label_size(LabelSize::Small)
            .start_icon(Icon::new(icon).size(IconSize::XSmall).color(color))
            .tooltip(Tooltip::text(tooltip))
            .on_click(move |_, window, cx| {
                let Some(store) = store.clone() else {
                    return;
                };
                let repository = current.repository.clone();
                let number = current.number;
                workspace
                    .update(cx, |workspace, cx| {
                        PullRequestOverview::open(workspace, store, repository, number, window, cx)
                    })
                    .log_err();
            })
            .into_any_element()
    }
}

impl StatusItemView for PullRequestStatusItem {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn workspace::ItemHandle>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        None
    }
}
