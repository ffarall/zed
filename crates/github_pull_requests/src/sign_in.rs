use editor::Editor;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, SharedString,
    Task,
};
use ui::{Modal, ModalFooter, ModalHeader, Section, prelude::*};
use util::ResultExt as _;
use workspace::ModalView;

use crate::{api::GithubHost, auth::GithubAuth, components::render_comment_editor};

pub struct SignInModal {
    auth: Entity<GithubAuth>,
    host: GithubHost,
    token_editor: Entity<Editor>,
    error: Option<SharedString>,
    signing_in: Option<Task<()>>,
}

impl EventEmitter<DismissEvent> for SignInModal {}

impl ModalView for SignInModal {}

impl Focusable for SignInModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.token_editor.focus_handle(cx)
    }
}

impl SignInModal {
    pub fn new(
        auth: Entity<GithubAuth>,
        host: GithubHost,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let token_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("ghp_… or github_pat_…", window, cx);
            editor.set_masked(true, cx);
            editor
        });
        Self {
            auth,
            host,
            token_editor,
            error: None,
            signing_in: None,
        }
    }

    fn token_url(&self) -> String {
        format!(
            "{}/settings/tokens/new?scopes=repo,read:org,read:user&description=Zed%20Pull%20Requests",
            self.host.web_url()
        )
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        if self.signing_in.is_some() {
            return;
        }
        let token = self.token_editor.read(cx).text(cx);
        let task = self.auth.update(cx, |auth, cx| {
            auth.sign_in_with_token(self.host.clone(), token, cx)
        });
        self.error = None;
        self.signing_in = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.signing_in = None;
                match result {
                    Ok(()) => cx.emit(DismissEvent),
                    Err(error) => {
                        this.error = Some(format!("{error:#}").into());
                        cx.notify();
                    }
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }
}

impl Render for SignInModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let token_url = self.token_url();
        let signing_in = self.signing_in.is_some();
        v_flex()
            .key_context("GithubSignInModal")
            .elevation_3(cx)
            .w(rems(34.))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .child(
                Modal::new("github-sign-in", None)
                    .header(
                        ModalHeader::new()
                            .icon(Icon::new(IconName::Github))
                            .headline(format!("Sign in to {}", self.host.hostname))
                            .description(
                                "Paste a personal access token with the `repo` and `read:org` scopes. It is stored in your system keychain.",
                            ),
                    )
                    .section(
                        Section::new().child(
                            v_flex()
                                .gap_2()
                                .child(render_comment_editor(&self.token_editor, cx))
                                .when_some(self.error.clone(), |this, error| {
                                    this.child(
                                        Label::new(error).size(LabelSize::Small).color(Color::Error),
                                    )
                                })
                                .child(
                                    Button::new("create-token", "Create a Token on GitHub")
                                        .style(ButtonStyle::Subtle)
                                        .end_icon(
                                            Icon::new(IconName::ArrowUpRight)
                                                .size(IconSize::XSmall),
                                        )
                                        .on_click(move |_, _, cx| cx.open_url(&token_url)),
                                ),
                        ),
                    )
                    .footer(
                        ModalFooter::new().end_slot(
                            h_flex()
                                .gap_1()
                                .child(
                                    Button::new("cancel", "Cancel")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.cancel(&menu::Cancel, window, cx)
                                        })),
                                )
                                .child(
                                    Button::new(
                                        "sign-in",
                                        if signing_in { "Signing In…" } else { "Sign In" },
                                    )
                                    .style(ButtonStyle::Filled)
                                    .disabled(signing_in)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm(&menu::Confirm, window, cx)
                                    })),
                                ),
                        ),
                    ),
            )
    }
}
