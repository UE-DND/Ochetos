use crate::components::terminal::ProjectTerminalView;
use crate::theme::icon;
use crate::theme::type_scale;
use crate::ui;
use crate::workspace::output::{ConsoleKind, ConsoleTabState};
use crate::workspace::{Target, Workspace, commands};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Escape, Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Disableable as _, Selectable as _, Sizable as _, h_flex};
use gpui_kit::{
    Action, App, Context, Entity, FocusHandle, Subscription, WeakEntity, Window, div, prelude::*,
    px,
};
use ochetos_core::l10n;
use ochetos_workbench::search::{SearchHistoryCursor, SearchOptions};

/// Target surface controlled by a [`ConsoleFindBar`].
#[derive(Clone)]
pub enum FindTarget {
    Console {
        kind: ConsoleKind,
        target: Option<Target>,
    },
    Terminal(WeakEntity<ProjectTerminalView>),
}

impl FindTarget {
    const fn label_key(&self) -> &'static str {
        match self {
            Self::Terminal(_) => "search.terminal",
            Self::Console {
                kind: ConsoleKind::ToolLog,
                ..
            } => "search.tools",
            Self::Console {
                kind: ConsoleKind::Serial,
                ..
            } => "search.serial",
            Self::Console {
                target: Some(Target::Flash),
                ..
            } => "search.flash",
            Self::Console { .. } => "search.build",
        }
    }
}

/// Snapshot of the target's active search state for rendering the find bar.
#[derive(Clone, Debug, Default)]
pub struct FindSnapshot {
    pub query: String,
    pub options: SearchOptions,
    pub error: Option<String>,
    pub total: usize,
    pub active_idx: usize,
}

pub struct ConsoleFindBar {
    input: Entity<InputState>,
    target: FindTarget,
    ws: Entity<Workspace>,
    return_focus: FocusHandle,
    history_cursor: SearchHistoryCursor,
    _subscriptions: [Subscription; 2],
}

fn update_console_tab(
    ws: &Entity<Workspace>,
    kind: ConsoleKind,
    target: Option<Target>,
    cx: &mut App,
    f: impl FnOnce(&mut ConsoleTabState),
) {
    ws.update(cx, |w, cx| {
        if let Some(tab) = w.console_tab_mut(kind, target) {
            f(tab);
        }
        cx.notify();
    });
}

fn apply_query(ws: &Entity<Workspace>, target: &FindTarget, query: String, cx: &mut App) {
    match target {
        FindTarget::Console { kind, target } => {
            update_console_tab(ws, *kind, *target, cx, |t| t.set_query(query));
        }
        FindTarget::Terminal(term) => {
            if let Some(term) = term.upgrade() {
                term.update(cx, |t, cx| t.set_search_query(query, cx));
            }
        }
    }
}

fn apply_options(
    ws: &Entity<Workspace>,
    target: &FindTarget,
    options: SearchOptions,
    cx: &mut App,
) {
    match target {
        FindTarget::Console { kind, target } => {
            update_console_tab(ws, *kind, *target, cx, |t| t.set_search_options(options));
        }
        FindTarget::Terminal(term) => {
            if let Some(term) = term.upgrade() {
                term.update(cx, |t, cx| t.set_search_options(options, cx));
            }
        }
    }
}

fn step_target_match(ws: &Entity<Workspace>, target: &FindTarget, forward: bool, cx: &mut App) {
    match target {
        FindTarget::Console { kind, target } => {
            update_console_tab(ws, *kind, *target, cx, |t| t.step_match(forward));
        }
        FindTarget::Terminal(term) => {
            if let Some(term) = term.upgrade() {
                term.update(cx, |t, cx| t.step_match(forward, cx));
            }
        }
    }
}

fn close_target(ws: &Entity<Workspace>, target: &FindTarget, cx: &mut App) {
    match target {
        FindTarget::Console { kind, target } => {
            update_console_tab(ws, *kind, *target, cx, ConsoleTabState::close_find);
        }
        FindTarget::Terminal(term) => {
            if let Some(term) = term.upgrade() {
                term.update(cx, ProjectTerminalView::close_find);
            }
        }
    }
}

impl ConsoleFindBar {
    pub fn new(
        target: FindTarget,
        ws: Entity<Workspace>,
        return_focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            let input = InputState::new(window, cx).placeholder(l10n::tr(target.label_key()));
            if let FindTarget::Console { kind, target } = target
                && let Some(tab) = ws.read(cx).console_tab(kind, target)
            {
                input.default_value(tab.search_results.query.clone())
            } else {
                input
            }
        });
        let sub = cx.subscribe(&input, move |this, input_entity, event, cx| match event {
            InputEvent::Change => {
                this.history_cursor.reset();
                let query = input_entity.read(cx).value().to_string();
                apply_query(&this.ws, &this.target, query, cx);
            }
            InputEvent::PressEnter { shift, .. } => {
                let query = input_entity.read(cx).value().to_string();
                this.record_history(query, cx);
                step_target_match(&this.ws, &this.target, !*shift, cx);
            }
            _ => {}
        });
        let mut language = l10n::language();
        let locale = cx.observe_in(&ws, window, move |this, _, window, cx| {
            let next = l10n::language();
            if language != next {
                language = next;
                this.input.update(cx, |field, cx| {
                    field.set_placeholder(l10n::tr(this.target.label_key()), window, cx);
                });
            }
        });
        Self {
            input,
            target,
            ws,
            return_focus,
            history_cursor: SearchHistoryCursor::default(),
            _subscriptions: [sub, locale],
        }
    }

    /// Focuses the find input and selects all existing text so re-invoking Ctrl+F overwrites cleanly.
    pub fn focus_and_select(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
    }

    fn snapshot(&self, cx: &App) -> FindSnapshot {
        match &self.target {
            FindTarget::Console { kind, target } => self
                .ws
                .read(cx)
                .console_tab(*kind, *target)
                .map_or_default(|t| FindSnapshot {
                    query: t.search_results.query.clone(),
                    options: t.search_results.options,
                    error: t.search_results.error.clone(),
                    total: t.search_results.matches.len(),
                    active_idx: t.search_results.index_of(t.selected_match.as_ref()),
                }),
            FindTarget::Terminal(term) => term
                .upgrade()
                .map_or_default(|t| t.read(cx).search_snapshot()),
        }
    }

    fn record_history(&mut self, query: String, cx: &mut App) {
        if query.is_empty() || self.snapshot(cx).error.is_some() {
            return;
        }
        self.ws.update(cx, |w, _| {
            w.search_history.add(&mut self.history_cursor, query);
        });
    }

    fn navigate_history(
        &mut self,
        previous: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let current = self.input.read(cx).value().to_string();
        let next_query = self.ws.update(cx, |w, _| {
            if previous {
                w.search_history
                    .previous(&mut self.history_cursor, &current)
                    .map(str::to_string)
            } else {
                w.search_history.next(&mut self.history_cursor)
            }
        });
        let Some(query) = next_query else {
            return;
        };
        self.input.update(cx, |input, cx| {
            input.set_value(query.clone(), window, cx);
            input.select_all(window, cx);
        });
        apply_query(&self.ws, &self.target, query, cx);
        cx.notify();
    }

    fn toggle_option(
        &self,
        f: impl FnOnce(SearchOptions) -> SearchOptions,
        cx: &mut Context<'_, Self>,
    ) {
        let next = f(self.snapshot(cx).options);
        apply_options(&self.ws, &self.target, next, cx);
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let query = self.input.read(cx).value().to_string();
        self.record_history(query, cx);
        self.history_cursor.reset();
        close_target(&self.ws, &self.target, cx);
        self.return_focus.focus(window, cx);
    }
}

fn option_button(
    id: &'static str,
    icon_name: IconName,
    tip_key: &str,
    action: &dyn Action,
    active: bool,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    Button::new(id)
        .ghost()
        .xsmall()
        .compact()
        .selected(active)
        .toggled(active)
        .icon(icon(icon_name))
        .accessibility_label(l10n::tr(tip_key))
        .tooltip_with_action(l10n::tr(tip_key), action, Some("FindBar"))
        .on_click(on_click)
}

impl Render for ConsoleFindBar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let snap = self.snapshot(cx);
        let has_query = !snap.query.is_empty();
        let has_error = snap.error.is_some();
        let status = if has_error && !snap.options.regex {
            l10n::tr("search.tooLong")
        } else if has_error {
            l10n::tr("search.invalidRegex")
        } else if !has_query {
            String::new()
        } else if snap.total == 0 {
            l10n::tr("search.noMatches")
        } else {
            l10n::tr_args(
                "search.position",
                &[&snap.active_idx.to_string(), &snap.total.to_string()],
            )
        };
        let status_color = if has_error {
            cx.theme().danger
        } else {
            cx.theme().secondary_foreground
        };

        let ws_case = self.ws.clone();
        let target_case = self.target.clone();
        let ws_word = self.ws.clone();
        let target_word = self.target.clone();
        let ws_regex = self.ws.clone();
        let target_regex = self.target.clone();

        let ws_nav = self.ws.clone();
        let target_nav = self.target.clone();

        h_flex()
            .id("console-find-bar")
            .flex_wrap()
            .key_context("FindBar")
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                this.navigate_history(true, window, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                this.navigate_history(false, window, cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|this, _: &Escape, window, cx| {
                this.close(window, cx);
            }))
            .on_action(cx.listener(|this, _: &commands::CloseFindBar, window, cx| {
                this.close(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &commands::ToggleSearchCaseSensitive, _, cx| {
                    this.toggle_option(SearchOptions::toggle_case_sensitive, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &commands::ToggleSearchWholeWord, _, cx| {
                    this.toggle_option(SearchOptions::toggle_whole_word, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &commands::ToggleSearchRegex, _, cx| {
                this.toggle_option(SearchOptions::toggle_regex, cx);
            }))
            .w_full()
            .flex_shrink_0()
            .px(px(8.))
            .py(px(5.))
            .items_center()
            .gap(px(6.))
            .bg(cx.theme().sidebar)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .w(px(296.))
                    .min_w(px(0.))
                    .rounded(cx.theme().radius)
                    .when(has_error, |d| d.border_1().border_color(cx.theme().danger))
                    .child(
                        Input::new(&self.input)
                            .id("find-input")
                            .role(gpui_kit::Role::SearchInput)
                            .aria_label(l10n::tr(self.target.label_key()))
                            .small()
                            .cleanable(true)
                            .bordered(!has_error)
                            .prefix(
                                icon(IconName::Search)
                                    .size(px(13.))
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .suffix(
                                h_flex()
                                    .items_center()
                                    .gap(px(1.))
                                    .child(option_button(
                                        "find-case-btn",
                                        IconName::CaseSensitive,
                                        "search.caseSensitive",
                                        &commands::ToggleSearchCaseSensitive,
                                        snap.options.case_sensitive,
                                        move |_, _, cx| {
                                            apply_options(
                                                &ws_case,
                                                &target_case,
                                                snap.options.toggle_case_sensitive(),
                                                cx,
                                            );
                                        },
                                    ))
                                    .child(option_button(
                                        "find-word-btn",
                                        IconName::WholeWord,
                                        "search.wholeWord",
                                        &commands::ToggleSearchWholeWord,
                                        snap.options.whole_word,
                                        move |_, _, cx| {
                                            apply_options(
                                                &ws_word,
                                                &target_word,
                                                snap.options.toggle_whole_word(),
                                                cx,
                                            );
                                        },
                                    ))
                                    .child(option_button(
                                        "find-regex-btn",
                                        IconName::Regex,
                                        "search.regex",
                                        &commands::ToggleSearchRegex,
                                        snap.options.regex,
                                        move |_, _, cx| {
                                            apply_options(
                                                &ws_regex,
                                                &target_regex,
                                                snap.options.toggle_regex(),
                                                cx,
                                            );
                                        },
                                    )),
                            ),
                    ),
            )
            // Keep all navigation controls together below the input in narrow panes.
            .child(
                h_flex()
                    .gap(px(6.))
                    .items_center()
                    .flex_grow(1.)
                    .child(
                        div()
                            .id("find-status")
                            .min_w(px(104.))
                            .flex_shrink_0()
                            .when_some(snap.error, |d, err| {
                                d.tooltip(move |window, cx| {
                                    Tooltip::new(err.clone()).build(window, cx)
                                })
                            })
                            .child(
                                LiveRegion::new("find-feedback", status)
                                    .text_size(type_scale::CAPTION)
                                    .text_color(status_color),
                            ),
                    )
                    .children(
                        [
                            (
                                "find-prev-btn",
                                IconName::ArrowUp,
                                "action.findPrevious",
                                &commands::FindPrevMatch as &dyn Action,
                                false,
                            ),
                            (
                                "find-next-btn",
                                IconName::ArrowDown,
                                "action.findNext",
                                &commands::FindNextMatch as &dyn Action,
                                true,
                            ),
                        ]
                        .map(
                            |(id, icon_name, tip_key, action, forward)| {
                                let ws = ws_nav.clone();
                                let target = target_nav.clone();
                                let query_for_history = snap.query.clone();
                                let this = cx.entity();
                                Button::new(id)
                                    .ghost()
                                    .icon(icon(icon_name))
                                    .small()
                                    .disabled(snap.total == 0)
                                    .accessibility_label(l10n::tr(tip_key))
                                    .tooltip_with_action(l10n::tr(tip_key), action, None)
                                    .on_click(move |_, _, cx| {
                                        this.update(cx, |bar, cx| {
                                            bar.record_history(query_for_history.clone(), cx);
                                        });
                                        step_target_match(&ws, &target, forward, cx);
                                    })
                            },
                        ),
                    )
                    .child(div().flex_1())
                    .child(
                        ui::icon_button(
                            "find-close-btn",
                            IconName::Close,
                            l10n::tr("accessibility.closeSearch"),
                        )
                        .small()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close(window, cx);
                        })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::console_viewport::ConsoleViewport;
    use crate::preferences::{Page, PreferencesStore};
    use gpui_kit::{TestAppContext, VisualTestContext, size};
    use uuid::Uuid;

    #[gpui_kit::test]
    fn search_announces_results_no_matches_and_errors_in_a_narrow_pane(cx: &mut TestAppContext) {
        let _guard = crate::lock_workspace_test();
        cx.update(gpui_kit::init);
        let root = std::env::temp_dir().join(format!("ochetos-find-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let _cleanup =
            std::mem::DropGuard::new(root.clone(), |dir| std::fs::remove_dir_all(dir).unwrap());
        let mut store = PreferencesStore::load_or_default(root.join("settings.json")).unwrap();
        store.data_mut().auto_check_updates = false;
        store.data_mut().last_page = Some(Page::Flash);
        let ws = cx.new(|cx| Workspace::initialize(store, cx));
        let owner = ws.clone();
        let window = cx.open_window(size(px(320.), px(160.)), move |window, cx| {
            ConsoleViewport::new(ConsoleKind::Build, Some(Target::Flash), owner, window, cx)
        });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.simulate_accessibility_activation();
        ws.update(&mut cx, |w, cx| {
            let tab = w.active_tab_mut().unwrap();
            tab.append_stream("one two one\n");
            tab.open_find(false);
            tab.set_search_options(SearchOptions {
                regex: true,
                ..Default::default()
            });
            cx.notify();
        });
        for (query, expected) in [
            ("one", l10n::tr_args("search.position", &["1", "2"])),
            ("seven", l10n::tr("search.noMatches")),
            ("(", l10n::tr("search.invalidRegex")),
        ] {
            ws.update(&mut cx, |w, cx| {
                w.active_tab_mut().unwrap().set_query(query.into());
                cx.notify();
            });
            let tree = cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                window.debug_a11y_tree_json().unwrap()
            });
            let tree: serde_json::Value = serde_json::from_str(&tree).unwrap();
            let nodes = tree["nodes"].as_object().unwrap();
            assert!(
                nodes.values().any(|node| {
                    node["aria"]["role"] == "SearchInput"
                        && node["aria"]["label"] == l10n::tr("search.flash")
                }),
                "{tree}"
            );
            let status = nodes
                .values()
                .find(|n| n["aria"]["role"] == "Status")
                .unwrap();
            assert_eq!(status["aria"]["label"], expected);
            assert_eq!(status["aria"]["value"], expected);
        }
    }
}
