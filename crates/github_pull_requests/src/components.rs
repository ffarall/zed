use std::{rc::Rc, sync::Arc};

use collections::HashMap;
use editor::{Editor, EditorElement, EditorStyle};
use gpui::{
    AnyElement, App, Entity, FontStyle, FontWeight, Hsla, SharedString, TextStyle, Window, hsla,
    rgb,
};
use language::LanguageRegistry;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use settings::Settings as _;
use theme_settings::ThemeSettings;
use time::OffsetDateTime;
use ui::{
    Avatar, ContextMenu, Divider, IconButton, IconButtonShape, PopoverMenu, Tooltip, prelude::*,
};

use crate::api::{
    Actor, CheckStatus, Label as GithubLabel, PullRequestState, Reaction, ReactionContent,
    ReviewDecision, ReviewState,
};

pub fn format_timestamp(timestamp: OffsetDateTime) -> String {
    let local_offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    time_format::format_localized_timestamp(
        timestamp,
        OffsetDateTime::now_utc(),
        local_offset,
        time_format::TimestampFormat::Relative,
    )
}

pub fn merged_color() -> Hsla {
    rgb(0x8957e5).into()
}

pub fn state_icon(state: PullRequestState, is_draft: bool) -> (IconName, Color) {
    match state {
        PullRequestState::Open if is_draft => (IconName::PullRequest, Color::Muted),
        PullRequestState::Open => (IconName::PullRequest, Color::Created),
        PullRequestState::Merged => (IconName::PullRequest, Color::Custom(merged_color())),
        PullRequestState::Closed => (IconName::PullRequest, Color::Deleted),
        PullRequestState::Unknown => (IconName::PullRequest, Color::Muted),
    }
}

pub fn state_label(state: PullRequestState, is_draft: bool) -> &'static str {
    match state {
        PullRequestState::Open if is_draft => "Draft",
        PullRequestState::Open => "Open",
        PullRequestState::Merged => "Merged",
        PullRequestState::Closed => "Closed",
        PullRequestState::Unknown => "Unknown",
    }
}

pub fn state_badge(state: PullRequestState, is_draft: bool, cx: &App) -> impl IntoElement {
    let (icon, color) = state_icon(state, is_draft);
    let background = match state {
        PullRequestState::Open if is_draft => cx.theme().colors().element_background,
        PullRequestState::Open => cx.theme().status().created.opacity(0.85),
        PullRequestState::Merged => merged_color().opacity(0.85),
        PullRequestState::Closed => cx.theme().status().deleted.opacity(0.85),
        PullRequestState::Unknown => cx.theme().colors().element_background,
    };
    let text_color = if matches!(color, Color::Muted) {
        Color::Default
    } else {
        Color::Custom(hsla(0., 0., 1., 1.))
    };
    h_flex()
        .flex_none()
        .gap_1()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(background)
        .child(Icon::new(icon).size(IconSize::Small).color(text_color))
        .child(
            Label::new(state_label(state, is_draft))
                .size(LabelSize::Small)
                .weight(FontWeight::SEMIBOLD)
                .color(text_color),
        )
}

pub fn check_icon(status: CheckStatus) -> (IconName, Color, &'static str) {
    match status {
        CheckStatus::Success => (IconName::Check, Color::Success, "Checks passed"),
        CheckStatus::Failure => (IconName::XCircle, Color::Error, "Checks failed"),
        CheckStatus::Pending => (IconName::Circle, Color::Warning, "Checks pending"),
        CheckStatus::Neutral => (IconName::Dash, Color::Muted, "Checks neutral"),
        CheckStatus::Skipped => (IconName::Dash, Color::Muted, "Checks skipped"),
    }
}

pub fn review_decision_icon(decision: ReviewDecision) -> Option<(IconName, Color, &'static str)> {
    match decision {
        ReviewDecision::Approved => Some((IconName::CheckDouble, Color::Success, "Approved")),
        ReviewDecision::ChangesRequested => {
            Some((IconName::Warning, Color::Error, "Changes requested"))
        }
        ReviewDecision::ReviewRequired => Some((IconName::Eye, Color::Warning, "Review required")),
        ReviewDecision::Unknown => None,
    }
}

pub fn review_state_description(state: ReviewState) -> (&'static str, IconName, Color) {
    match state {
        ReviewState::Approved => ("approved these changes", IconName::Check, Color::Success),
        ReviewState::ChangesRequested => ("requested changes", IconName::Warning, Color::Error),
        ReviewState::Commented => ("reviewed", IconName::Eye, Color::Muted),
        ReviewState::Dismissed => ("left a dismissed review", IconName::Dash, Color::Muted),
        ReviewState::Pending => ("started a review", IconName::Clock, Color::Warning),
        ReviewState::Unknown => ("reviewed", IconName::Eye, Color::Muted),
    }
}

pub fn avatar(url: Option<&SharedString>, size: Pixels) -> AnyElement {
    match url {
        Some(url) => Avatar::new(url.clone()).size(size).into_any_element(),
        None => div()
            .flex_none()
            .size(size)
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                Icon::new(IconName::Person)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            )
            .into_any_element(),
    }
}

fn parse_hex_color(hex: &str) -> Option<Hsla> {
    let hex = hex.trim_start_matches('#');
    if hex.len() != 6 {
        return None;
    }
    u32::from_str_radix(hex, 16)
        .ok()
        .map(|value| rgb(value).into())
}

pub fn label_chip(label: &GithubLabel) -> impl IntoElement {
    let background = parse_hex_color(&label.color).unwrap_or(hsla(0., 0., 0.5, 1.));
    let text = if background.l > 0.6 {
        hsla(0., 0., 0.1, 1.)
    } else {
        hsla(0., 0., 0.98, 1.)
    };
    div()
        .flex_none()
        .px_1p5()
        .rounded_full()
        .bg(background)
        .border_1()
        .border_color(background.opacity(0.6))
        .child(
            Label::new(label.name.clone())
                .size(LabelSize::XSmall)
                .weight(FontWeight::MEDIUM)
                .color(Color::Custom(text)),
        )
}

/// Keeps parsed markdown for comment bodies so they are only parsed once.
#[derive(Default)]
pub struct MarkdownCache {
    entries: HashMap<(SharedString, SharedString), Entity<Markdown>>,
}

impl MarkdownCache {
    pub fn get(
        &mut self,
        key: &SharedString,
        body: &SharedString,
        language_registry: Option<Arc<LanguageRegistry>>,
        cx: &mut App,
    ) -> Entity<Markdown> {
        // Keyed by body too, so that two entries sharing a key can't keep
        // replacing each other on every frame.
        self.entries
            .entry((key.clone(), body.clone()))
            .or_insert_with(|| {
                let source = if body.trim().is_empty() {
                    SharedString::from("*No description provided.*")
                } else {
                    SharedString::from(replace_emoji_shortcodes(body))
                };
                cx.new(|cx| Markdown::new(source, language_registry, None, cx))
            })
            .clone()
    }
}

const EMOJI_SHORTCODES: &[(&str, &str)] = &[
    (":+1:", "👍"),
    (":-1:", "👎"),
    (":100:", "💯"),
    (":bug:", "🐛"),
    (":clap:", "👏"),
    (":confused:", "😕"),
    (":eyes:", "👀"),
    (":fire:", "🔥"),
    (":heart:", "❤️"),
    (":hooray:", "🎉"),
    (":joy:", "😂"),
    (":laughing:", "😆"),
    (":memo:", "📝"),
    (":pray:", "🙏"),
    (":rocket:", "🚀"),
    (":smile:", "😄"),
    (":sparkles:", "✨"),
    (":tada:", "🎉"),
    (":thinking:", "🤔"),
    (":thumbsdown:", "👎"),
    (":thumbsup:", "👍"),
    (":warning:", "⚠️"),
    (":wave:", "👋"),
    (":white_check_mark:", "✅"),
    (":x:", "❌"),
];

/// Replaces the shortcodes GitHub renders as emoji, outside of code.
pub(crate) fn replace_emoji_shortcodes(text: &str) -> String {
    if !text.contains(':') {
        return text.to_string();
    }
    let mut result = String::with_capacity(text.len());
    let mut in_fence = false;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        }
        if in_fence {
            result.push_str(line);
            continue;
        }
        for (index, segment) in line.split('`').enumerate() {
            if index > 0 {
                result.push('`');
            }
            if index % 2 == 1 {
                result.push_str(segment);
                continue;
            }
            let mut segment = segment.to_string();
            for (shortcode, emoji) in EMOJI_SHORTCODES {
                if segment.contains(shortcode) {
                    segment = segment.replace(shortcode, emoji);
                }
            }
            result.push_str(&segment);
        }
    }
    result
}

/// Extracts the replacement text of a GitHub suggested change.
pub fn suggestion_from_body(body: &str) -> Option<String> {
    let mut lines = body.lines();
    lines.find(|line| line.trim() == "```suggestion")?;
    let mut suggestion = Vec::new();
    for line in lines {
        if line.trim() == "```" {
            return Some(suggestion.join("\n"));
        }
        suggestion.push(line);
    }
    None
}

pub fn markdown_element(markdown: Entity<Markdown>, window: &Window, cx: &App) -> MarkdownElement {
    let style = MarkdownStyle::themed(MarkdownFont::Agent, window, cx);
    MarkdownElement::new(markdown, style).on_url_click(|url, _, cx| cx.open_url(&url))
}

pub fn new_comment_editor(placeholder: &str, window: &mut Window, cx: &mut App) -> Entity<Editor> {
    let placeholder = placeholder.to_string();
    cx.new(|cx| {
        let mut editor = Editor::auto_height(2, 16, window, cx);
        editor.set_placeholder_text(&placeholder, window, cx);
        editor.set_soft_wrap();
        editor.set_show_gutter(false, cx);
        editor
    })
}

pub fn render_comment_editor(editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
    let settings = ThemeSettings::get_global(cx);
    let text_style = TextStyle {
        color: cx.theme().colors().text,
        font_family: settings.ui_font.family.clone(),
        font_features: settings.ui_font.features.clone(),
        font_fallbacks: settings.ui_font.fallbacks.clone(),
        font_size: rems(0.875).into(),
        font_weight: settings.ui_font.weight,
        font_style: FontStyle::Normal,
        line_height: relative(1.4),
        ..Default::default()
    };
    div()
        .w_full()
        .px_2()
        .py_1p5()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors().border)
        .bg(cx.theme().colors().editor_background)
        .child(EditorElement::new(
            editor,
            EditorStyle {
                background: cx.theme().colors().editor_background,
                local_player: cx.theme().players().local(),
                text: text_style,
                ..Default::default()
            },
        ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommentAction {
    React(ReactionContent, bool),
    Edit,
    SaveEdit,
    CancelEdit,
    Delete,
    CopyLink,
}

pub struct CommentCard {
    pub id: SharedString,
    pub author: Actor,
    pub action: SharedString,
    pub created_at: OffsetDateTime,
    pub edited: bool,
    pub badges: Vec<(SharedString, Color)>,
    pub body: Option<Entity<Markdown>>,
    pub reactions: Vec<Reaction>,
    pub can_react: bool,
    pub can_edit: bool,
    pub can_delete: bool,
    pub url: Option<SharedString>,
    pub editing: Option<Entity<Editor>>,
    pub busy: bool,
    pub compact: bool,
}

impl CommentCard {
    pub fn render(
        self,
        on_action: Rc<dyn Fn(CommentAction, &mut Window, &mut App)>,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let id = self.id.clone();
        let header = h_flex()
            .w_full()
            .gap_1p5()
            .child(avatar(self.author.avatar_url.as_ref(), px(20.)))
            .child(
                Label::new(self.author.login.clone())
                    .size(LabelSize::Small)
                    .weight(FontWeight::SEMIBOLD),
            )
            .child(
                Label::new(self.action.clone())
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Label::new(format_timestamp(self.created_at))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .when(self.edited, |this| {
                this.child(
                    Label::new("(edited)")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
            })
            .children(self.badges.iter().map(|(text, color)| {
                div()
                    .px_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .child(
                        Label::new(text.clone())
                            .size(LabelSize::XSmall)
                            .color(*color),
                    )
            }))
            .child(div().flex_1())
            .child(self.render_actions(on_action.clone(), cx));

        let body: AnyElement = if let Some(editor) = &self.editing {
            v_flex()
                .gap_1()
                .child(render_comment_editor(editor, cx))
                .child(
                    h_flex()
                        .gap_1()
                        .justify_end()
                        .child(
                            Button::new(SharedString::from(format!("cancel-edit-{id}")), "Cancel")
                                .style(ButtonStyle::Subtle)
                                .on_click({
                                    let on_action = on_action.clone();
                                    move |_, window, cx| {
                                        on_action(CommentAction::CancelEdit, window, cx)
                                    }
                                }),
                        )
                        .child(
                            Button::new(SharedString::from(format!("save-edit-{id}")), "Save")
                                .style(ButtonStyle::Filled)
                                .disabled(self.busy)
                                .on_click({
                                    let on_action = on_action.clone();
                                    move |_, window, cx| {
                                        on_action(CommentAction::SaveEdit, window, cx)
                                    }
                                }),
                        ),
                )
                .into_any_element()
        } else if let Some(body) = self.body.clone() {
            div()
                .w_full()
                .text_sm()
                .child(markdown_element(body, window, cx))
                .into_any_element()
        } else {
            gpui::Empty.into_any_element()
        };

        let reactions = self.render_reactions(on_action, cx);

        v_flex()
            .w_full()
            .gap_1()
            .when(!self.compact, |this| {
                this.p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().colors().border_variant)
                    .bg(cx.theme().colors().panel_background)
            })
            .child(header)
            .child(div().pl(px(26.)).child(body))
            .children(reactions.map(|reactions| div().pl(px(26.)).child(reactions)))
            .into_any_element()
    }

    fn render_actions(
        &self,
        on_action: Rc<dyn Fn(CommentAction, &mut Window, &mut App)>,
        _cx: &App,
    ) -> impl IntoElement {
        let id = self.id.clone();
        let reactions = self.reactions.clone();
        let can_react = self.can_react;
        let can_edit = self.can_edit && self.editing.is_none();
        let can_delete = self.can_delete;
        let has_url = self.url.is_some();
        h_flex()
            .gap_0p5()
            .when(can_react, |this| {
                let on_action = on_action.clone();
                this.child(
                    PopoverMenu::new(SharedString::from(format!("react-{id}")))
                        .trigger_with_tooltip(
                            IconButton::new(
                                SharedString::from(format!("react-button-{id}")),
                                IconName::Plus,
                            )
                            .shape(IconButtonShape::Square)
                            .icon_size(IconSize::XSmall)
                            .icon_color(Color::Muted),
                            Tooltip::text("Add Reaction"),
                        )
                        .menu(move |window, cx| {
                            let reactions = reactions.clone();
                            let on_action = on_action.clone();
                            Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                                for content in ReactionContent::ALL {
                                    let reacted = reactions.iter().any(|reaction| {
                                        reaction.content == content && reaction.viewer_has_reacted
                                    });
                                    let on_action = on_action.clone();
                                    menu = menu.toggleable_entry(
                                        content.emoji(),
                                        reacted,
                                        ui::IconPosition::End,
                                        None,
                                        move |window, cx| {
                                            on_action(
                                                CommentAction::React(content, !reacted),
                                                window,
                                                cx,
                                            )
                                        },
                                    );
                                }
                                menu
                            }))
                        }),
                )
            })
            .when(can_edit || can_delete || has_url, |this| {
                let on_action = on_action.clone();
                this.child(
                    PopoverMenu::new(SharedString::from(format!("comment-menu-{id}")))
                        .trigger_with_tooltip(
                            IconButton::new(
                                SharedString::from(format!("comment-menu-button-{id}")),
                                IconName::Ellipsis,
                            )
                            .shape(IconButtonShape::Square)
                            .icon_size(IconSize::XSmall)
                            .icon_color(Color::Muted),
                            Tooltip::text("More Actions"),
                        )
                        .menu(move |window, cx| {
                            let on_action = on_action.clone();
                            Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                                if has_url {
                                    let on_action = on_action.clone();
                                    menu = menu.entry("Copy Link", None, move |window, cx| {
                                        on_action(CommentAction::CopyLink, window, cx)
                                    });
                                }
                                if can_edit {
                                    let on_action = on_action.clone();
                                    menu = menu.entry("Edit", None, move |window, cx| {
                                        on_action(CommentAction::Edit, window, cx)
                                    });
                                }
                                if can_delete {
                                    let on_action = on_action.clone();
                                    menu = menu.entry("Delete", None, move |window, cx| {
                                        on_action(CommentAction::Delete, window, cx)
                                    });
                                }
                                menu
                            }))
                        }),
                )
            })
    }

    fn render_reactions(
        &self,
        on_action: Rc<dyn Fn(CommentAction, &mut Window, &mut App)>,
        cx: &App,
    ) -> Option<impl IntoElement> {
        if self.reactions.is_empty() {
            return None;
        }
        let id = self.id.clone();
        let can_react = self.can_react;
        Some(
            h_flex()
                .gap_1()
                .flex_wrap()
                .children(self.reactions.iter().map(|reaction| {
                    let content = reaction.content;
                    let reacted = reaction.viewer_has_reacted;
                    let on_action = on_action.clone();
                    div()
                        .id(SharedString::from(format!(
                            "reaction-{id}-{}",
                            content.as_graphql()
                        )))
                        .flex()
                        .gap_1()
                        .px_1p5()
                        .rounded_full()
                        .border_1()
                        .border_color(if reacted {
                            cx.theme().colors().border_focused
                        } else {
                            cx.theme().colors().border_variant
                        })
                        .when(reacted, |this| {
                            this.bg(cx.theme().colors().element_selected)
                        })
                        .when(can_react, |this| {
                            this.cursor_pointer()
                                .hover(|style| style.bg(cx.theme().colors().element_hover))
                                .on_click(move |_, window, cx| {
                                    on_action(CommentAction::React(content, !reacted), window, cx)
                                })
                        })
                        .child(Label::new(content.emoji()).size(LabelSize::Small))
                        .child(
                            Label::new(reaction.count.to_string())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                })),
        )
    }
}

pub fn section_header(title: impl Into<SharedString>) -> impl IntoElement {
    v_flex()
        .w_full()
        .gap_1()
        .child(
            Label::new(title)
                .size(LabelSize::Small)
                .weight(FontWeight::SEMIBOLD)
                .color(Color::Muted),
        )
        .child(Divider::horizontal())
}
