use crate::theme::icon;
use crate::theme::type_scale;
use crate::ui;
use crate::views::PanelAnimation;
use crate::workspace::Target;
use crate::workspace::Workspace;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme, Disableable as _, Selectable as _, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::{
    Anchor, App, Context, Entity, IntoElement, Render, Subscription, Window, div, prelude::*, px,
};
use ochetos_core::l10n;
use ochetos_core::project::{Parity, SerialSettings};
use ochetos_core::serial_traffic::{SerialCommand, SerialFormat, SerialLineEnding, SerialSnippet};
use std::borrow::Cow;
use uuid::Uuid;

pub struct SerialComposer {
    target: Target,
    ws: Entity<Workspace>,
    input: Entity<InputState>,
    snippet_name: Entity<InputState>,
    snippets_open: bool,
    snippets_animation: PanelAnimation,
    _subscriptions: [Subscription; 3],
}

impl SerialComposer {
    pub fn new(
        target: Target,
        ws: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let command_key = move |ws: &Workspace| {
            if ws
                .target(target)
                .is_some_and(|state| state.prefs.send_format == SerialFormat::Hex)
            {
                "serial.command.hex"
            } else {
                "serial.command.text"
            }
        };
        let mut key = command_key(ws.read(cx));
        let mut language = l10n::language();
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(l10n::tr(key)));
        let snippet_name = cx.new(|cx| {
            InputState::new(window, cx).placeholder(l10n::tr("serial.snippets.namePlaceholder"))
        });

        let sub = cx.subscribe_in(
            &input,
            window,
            move |this, input_entity, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    Self::submit_text(this.target, input_entity, &this.ws, window, cx);
                }
            },
        );
        // Programmatic clears notify observers without emitting InputEvent::Change.
        let mut was_empty = true;
        let observe_input = cx.observe(&input, move |_, input, cx| {
            let empty = input.read(cx).text().len() == 0;
            if empty != was_empty {
                was_empty = empty;
                cx.notify();
            }
        });

        let observe = cx.observe_in(&ws, window, move |this, ws, window, cx| {
            let next_key = command_key(ws.read(cx));
            let next_language = l10n::language();
            if next_key != key || next_language != language {
                key = next_key;
                this.input.update(cx, |input, cx| {
                    input.set_placeholder(l10n::tr(key), window, cx);
                });
            }
            if next_language != language {
                language = next_language;
                this.snippet_name.update(cx, |field, cx| {
                    field.set_placeholder(l10n::tr("serial.snippets.namePlaceholder"), window, cx);
                });
            }
        });
        Self {
            target,
            ws,
            input,
            snippet_name,
            snippets_open: false,
            snippets_animation: PanelAnimation::new(false),
            _subscriptions: [sub, observe, observe_input],
        }
    }

    fn submit_text(
        target: Target,
        input: &Entity<InputState>,
        owner: &Entity<Workspace>,
        window: &Window,
        cx: &mut App,
    ) {
        let text = input.read(cx).value();
        let send = owner.update(cx, |w, cx| {
            let session = &w.monitor(target)?.session;
            if !session.is_connected() || session.sending {
                return None;
            }
            let p = w.target(target)?;
            let command = SerialCommand {
                input: text.to_string(),
                format: p.prefs.send_format,
                line_ending: p.prefs.line_ending.unwrap_or(SerialLineEnding::None),
            };
            if command.input.is_empty() && command.line_ending == SerialLineEnding::None {
                return None;
            }
            w.send_serial_command(target, command, cx)
        });
        if let Some(send) = send {
            let input = input.downgrade();
            window
                .spawn(cx, async move |cx| {
                    if send.await {
                        let _ = cx.update(|window, cx| {
                            let _ = input.update(cx, |state, cx| {
                                if state.value() == text {
                                    state.set_value("", window, cx);
                                }
                            });
                        });
                    }
                })
                .detach();
        }
    }
}

// Bound text shaping and accessibility labels even for a full 64 KiB payload.
fn snippet_preview(text: &str) -> Cow<'_, str> {
    if text.len() <= 256 {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(format!("{}…", &text[..text.floor_char_boundary(256)]))
    }
}

fn framing(parity: Parity, stop: u8) -> String {
    let letter = match parity {
        Parity::None => "N",
        Parity::Odd => "O",
        Parity::Even => "E",
    };
    format!("8{letter}{stop}")
}

fn ending_label(ending: SerialLineEnding) -> String {
    if ending == SerialLineEnding::None {
        l10n::tr("serial.lineEnding.none")
    } else {
        ending.raw_value().to_owned()
    }
}

fn format_label(format: SerialFormat) -> String {
    l10n::tr(match format {
        SerialFormat::Hex => "serial.format.hex",
        SerialFormat::Text => "serial.format.text",
    })
}

impl Render for SerialComposer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let snippets_fraction = self
            .snippets_animation
            .fraction(self.snippets_open, window, cx);
        let snippets_animating = self.snippets_animation.transition.is_some();
        let show_snippets = self.snippets_open || snippets_animating;
        let ws = self.ws.read(cx);
        let pid = self.target;
        let Some(proj) = ws.target(pid) else {
            return div().into_any_element();
        };

        let Some(monitor) = ws.monitor(pid) else {
            return div().into_any_element();
        };
        let connected = monitor.session.is_connected();
        let can_send = connected && !monitor.session.sending;
        let ending = proj.prefs.line_ending.unwrap_or(SerialLineEnding::None);
        let empty = self.input.read(cx).text().len() == 0 && ending == SerialLineEnding::None;
        let snippets = &ws.store.data().serial_snippets;
        let ws_ending = self.ws.clone();
        let ws_send = self.ws.clone();
        let input_send = self.input.clone();
        let this_snip = cx.entity();
        v_flex()
            .w_full()
            .flex_shrink_0()
            .bg(cx.theme().sidebar)
            .border_t_1()
            .border_color(cx.theme().border)
            .when(show_snippets, |d| {
                let ws_add_snip = self.ws.clone();
                let snip_name_ent = self.snippet_name.clone();
                let snip_cmd_ent = self.input.clone();
                let list_el = v_flex()
                    .id("snippet-list")
                    .max_h(px(158.))
                    .overflow_y_scrollbar()
                    .max_w(px(430.))
                    .p(px(10.))
                    .m(px(6.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(cx.theme().input)
                    .bg(cx.theme().background)
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(type_scale::CONTROL)
                            .font_semibold()
                            .child(l10n::tr("serial.snippets.title")),
                    )
                    .when(snippets.is_empty(), |box_d| {
                        box_d.child(ui::caption(l10n::tr("serial.snippets.empty"), cx))
                    })
                    .children(snippets.iter().map(|snip| {
                        let snippet_uuid = snip.id;
                        let command = &snip.command;
                        let name = snippet_preview(if snip.name.is_empty() {
                            &command.input
                        } else {
                            &snip.name
                        });
                        let preview = if snip.name.is_empty()
                            || snip.name == command.input
                            || command.input.is_empty()
                        {
                            name.to_string()
                        } else {
                            l10n::tr_args(
                                "serial.snippets.preview",
                                &[&name, &snippet_preview(&command.input)],
                            )
                        };
                        let format = format_label(command.format);
                        let ending = ending_label(command.line_ending);
                        let send_label =
                            l10n::tr_args("serial.snippets.send", &[&name, &format, &ending]);
                        let sid = snippet_uuid.as_u128() as u64;
                        h_flex()
                            .id(("snip-row", sid))
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .px(px(6.))
                            .py(px(4.))
                            .rounded(px(4.))
                            .bg(cx.theme().sidebar)
                            .flex_shrink_0()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(type_scale::CAPTION)
                                    .child(preview),
                            )
                            .child(ui::caption(
                                l10n::tr_args("serial.snippets.encoding", &[&format, &ending]),
                                cx,
                            ))
                            .child(
                                Button::new(("snip-send", sid))
                                    .disabled(!can_send)
                                    .outline()
                                    .xsmall()
                                    .label(l10n::tr("serial.send"))
                                    .accessibility_label(send_label.clone())
                                    .tooltip(send_label)
                                    .on_click(ui::ws_click(&self.ws, move |w, cx| {
                                        if let Some(snip) = w
                                            .store
                                            .data()
                                            .serial_snippets
                                            .iter()
                                            .find(|s| s.id == snippet_uuid)
                                            && let Some(write) =
                                                w.send_serial_command(pid, snip.command.clone(), cx)
                                        {
                                            write.detach();
                                        }
                                    })),
                            )
                            .child(
                                ui::icon_button(
                                    ("snip-del", sid),
                                    IconName::Trash,
                                    l10n::tr_args("serial.snippets.delete", &[&name]),
                                )
                                .small()
                                .on_click(ui::ws_click(
                                    &self.ws,
                                    move |w, cx| {
                                        w.remove_snippet(snippet_uuid, cx);
                                    },
                                )),
                            )
                    }))
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .child(
                                div().flex_1().child(
                                    Input::new(&self.snippet_name)
                                        .id("snippet-name")
                                        .aria_label(l10n::tr("serial.snippets.nameLabel"))
                                        .xsmall(),
                                ),
                            )
                            .child(
                                Button::new("snip-save-btn")
                                    .primary()
                                    .small()
                                    .disabled(empty)
                                    .label(l10n::tr("serial.snippets.save"))
                                    .on_click(move |_, window, cx| {
                                        let name = snip_name_ent.read(cx).value();
                                        let input = snip_cmd_ent.read(cx).value().to_string();
                                        let saved = ws_add_snip.update(cx, |w, cx| {
                                            let Some(p) = w.target(pid) else { return false };
                                            let command = SerialCommand {
                                                input,
                                                format: p.prefs.send_format,
                                                line_ending: p
                                                    .prefs
                                                    .line_ending
                                                    .unwrap_or(SerialLineEnding::None),
                                            };
                                            let name = if name.trim().is_empty()
                                                && command.input.is_empty()
                                            {
                                                ending_label(command.line_ending)
                                            } else {
                                                name.trim().to_owned()
                                            };
                                            w.add_snippet(
                                                SerialSnippet {
                                                    id: Uuid::new_v4(),
                                                    name,
                                                    command,
                                                },
                                                cx,
                                            )
                                        });
                                        if saved {
                                            snip_name_ent.update(cx, |field, cx| {
                                                field.set_value("", window, cx);
                                            });
                                        }
                                    }),
                            ),
                    );
                if snippets_animating {
                    d.child(
                        div()
                            .w_full()
                            .max_h(px(172. * snippets_fraction))
                            .overflow_hidden()
                            .child(list_el),
                    )
                } else {
                    d.child(list_el)
                }
            })
            .child(
                h_flex()
                    .w_full()
                    .px(px(8.))
                    .py(px(5.))
                    .items_center()
                    .gap(px(4.))
                    .child(
                        ui::config_menu_button(
                            "serial-tx-btn",
                            l10n::tr("serial.sendFormatLabel"),
                            format_label(proj.prefs.send_format),
                            false,
                            cx,
                        )
                        .tooltip(l10n::tr("serial.sendFormat"))
                        .accessibility_label(format!(
                            "{}: {}",
                            l10n::tr("serial.sendFormat"),
                            format_label(proj.prefs.send_format)
                        ))
                        .dropdown_menu_with_anchor(Anchor::BottomLeft, {
                            let ws = self.ws.clone();
                            move |m, _, cx| format_menu(m, &ws, pid, false, cx)
                        }),
                    )
                    .child(
                        Button::new("serial-ending-btn")
                            .ghost()
                            .small()
                            .compact()
                            .min_w(px(0.))
                            .flex_shrink(1.)
                            .max_w(px(194.))
                            .dropdown_caret(true)
                            .tooltip(l10n::tr("serial.lineEnding"))
                            .accessibility_label(format!(
                                "{}: {}",
                                l10n::tr("serial.lineEnding"),
                                ending_label(ending)
                            ))
                            .child(
                                h_flex()
                                    .min_w(px(0.))
                                    .flex_shrink(1.)
                                    .items_center()
                                    .gap(px(5.))
                                    .child(
                                        icon(IconName::CornerDownLeft)
                                            .size(px(14.))
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                    .child(
                                        div()
                                            .min_w(px(0.))
                                            .flex_shrink(1.)
                                            .truncate()
                                            .text_color(cx.theme().foreground)
                                            .child(ending_label(ending)),
                                    ),
                            )
                            .dropdown_menu_with_anchor(Anchor::BottomLeft, move |mut m, _, _| {
                                m = m.label(l10n::tr("serial.lineEnding"));
                                for e in SerialLineEnding::ALL {
                                    m = m.item(ui::target_pref_item(
                                        ending_label(e),
                                        ending == e,
                                        false,
                                        &ws_ending,
                                        pid,
                                        move |p| p.prefs.line_ending = Some(e),
                                    ));
                                }
                                m
                            }),
                    )
                    .child(
                        ui::icon_button(
                            "serial-snippets-toggle",
                            IconName::Bookmark,
                            l10n::tr("serial.snippets.title"),
                        )
                        .small()
                        .selected(self.snippets_open)
                        .aria_expanded(self.snippets_open)
                        .on_click(move |_, _, cx| {
                            this_snip.update(cx, |s, cx| {
                                s.snippets_open = !s.snippets_open;
                                cx.notify();
                            });
                        }),
                    )
                    .child(
                        div().flex_1().min_w(px(80.)).child(
                            Input::new(&self.input)
                                .id("serial-command-input")
                                .aria_label(l10n::tr("serial.command.label"))
                                .small(),
                        ),
                    )
                    .child(
                        Button::new("serial-send-btn")
                            .ghost()
                            .small()
                            .disabled(!can_send || empty)
                            .loading(monitor.session.sending)
                            .icon(icon(IconName::Send))
                            .label(l10n::tr("serial.send"))
                            .on_click(move |_, window, cx| {
                                Self::submit_text(pid, &input_send, &ws_send, window, cx);
                            }),
                    ),
            )
            .into_any_element()
    }
}

pub(super) fn format_menu(
    mut m: PopupMenu,
    ws: &Entity<Workspace>,
    pid: Target,
    receive: bool,
    cx: &App,
) -> PopupMenu {
    let Some(p) = ws.read(cx).target(pid) else {
        return m;
    };
    let format = if receive {
        p.prefs.receive_format
    } else {
        p.prefs.send_format
    };
    m = m.label(l10n::tr(if receive {
        "serial.receiveFormat"
    } else {
        "serial.sendFormat"
    }));
    for fmt in [SerialFormat::Text, SerialFormat::Hex] {
        m = m.item(ui::target_pref_item(
            format_label(fmt),
            format == fmt,
            false,
            ws,
            pid,
            move |p| {
                if receive {
                    p.prefs.receive_format = fmt;
                } else {
                    p.prefs.send_format = fmt;
                }
            },
        ));
    }
    m
}
impl SerialComposer {
    pub fn controls(&self, cx: &App) -> gpui_kit::Div {
        let ws = self.ws.read(cx);
        let pid = self.target;
        let Some(proj) = ws.target(pid) else {
            return div();
        };
        let Some(monitor) = ws.monitor(pid) else {
            return div();
        };
        let locked = monitor.session.is_listening();
        let serial_cfg = proj.prefs.configuration.serial.clone();
        let conflict = proj
            .prefs
            .selected_monitor_port
            .as_deref()
            .filter(|_| !locked)
            .and_then(|port| ws.port_conflict(port));
        let unavailable = conflict.is_some();

        let port = proj
            .prefs
            .selected_monitor_port
            .as_ref()
            .and_then(|id| ws.serial_devices.iter().find(|d| &d.id == id));
        let port_available = port.is_some();
        let port_label = monitor.session.reconnecting.as_ref().map_or_else(
            || {
                port.map_or_else(
                    || l10n::tr("quickbar.serial.selectMonitor"),
                    |d| d.label.clone(),
                )
            },
            |wait| wait.label.clone(),
        );

        let ws_port = self.ws.clone();
        let ws_cfg = self.ws.clone();
        h_flex()
            .items_center()
            .gap(px(4.))
            .flex_shrink_0()
            .child(
                ui::compact_dropdown_button("serial-port-btn", port_label)
                    .xsmall()
                    .when(port_available, |b| {
                        b.tooltip(l10n::tr("help.selectMonitorSerial"))
                    })
                    .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut m, _, cx| {
                        let w = ws_port.read(cx);
                        let Some(proj) = w.target(pid) else {
                            return m;
                        };
                        let locked = w.monitor(pid).is_some_and(|m| m.session.is_listening());
                        let selected = proj.prefs.selected_monitor_port.clone();
                        if w.serial_devices.is_empty() {
                            m = m.item(
                                PopupMenuItem::new(l10n::tr("quickbar.serial.noDevice"))
                                    .disabled(true),
                            );
                        }
                        for dev in &w.serial_devices {
                            let did = dev.id.clone();
                            m = m.item(ui::target_pref_item(
                                dev.label.clone(),
                                selected.as_deref() == Some(did.as_str()),
                                locked,
                                &ws_port,
                                pid,
                                move |p| {
                                    p.auto_selection.record_manual_monitor_port(Some(&did));
                                    p.prefs.selected_monitor_port = Some(did.clone());
                                },
                            ));
                        }
                        m.separator().item(ui::menu_item(
                            l10n::tr("quickbar.serial.refresh"),
                            false,
                            &ws_port,
                            Workspace::refresh_hardware,
                        ))
                    }),
            )
            .child(
                ui::compact_dropdown_button(
                    "serial-framing-btn",
                    format!(
                        "{} {}",
                        serial_cfg.baud,
                        framing(serial_cfg.parity, serial_cfg.stop_bits)
                    ),
                )
                .xsmall()
                .tooltip(l10n::tr("help.framingDisconnected"))
                .dropdown_menu(move |m, window, cx| {
                    m.submenu(l10n::tr("quickbar.framing.baud"), window, cx, {
                        let owner = ws_cfg.clone();
                        move |mut menu, _, _| {
                            for value in SerialSettings::BAUD_RATES {
                                menu = menu.item(ui::target_pref_item(
                                    value.to_string(),
                                    serial_cfg.baud == value,
                                    locked,
                                    &owner,
                                    pid,
                                    move |p| p.prefs.configuration.serial.baud = value,
                                ));
                            }
                            menu
                        }
                    })
                    .submenu(l10n::tr("quickbar.framing.parity"), window, cx, {
                        let owner = ws_cfg.clone();
                        move |mut menu, _, _| {
                            for value in Parity::ALL {
                                menu = menu.item(ui::target_pref_item(
                                    l10n::tr(match value {
                                        Parity::None => "quickbar.framing.parityNone",
                                        Parity::Odd => "quickbar.framing.parityOdd",
                                        Parity::Even => "quickbar.framing.parityEven",
                                    }),
                                    serial_cfg.parity == value,
                                    locked,
                                    &owner,
                                    pid,
                                    move |p| p.prefs.configuration.serial.parity = value,
                                ));
                            }
                            menu
                        }
                    })
                    .submenu(
                        l10n::tr("quickbar.framing.stopBits"),
                        window,
                        cx,
                        {
                            let owner = ws_cfg.clone();
                            move |mut menu, _, _| {
                                for value in [1_u8, 2] {
                                    menu = menu.item(ui::target_pref_item(
                                        value.to_string(),
                                        serial_cfg.stop_bits == value,
                                        locked,
                                        &owner,
                                        pid,
                                        move |p| p.prefs.configuration.serial.stop_bits = value,
                                    ));
                                }
                                menu
                            }
                        },
                    )
                }),
            )
            .child(
                Button::new("serial-connect-btn")
                    .when_some(conflict, Button::tooltip)
                    .disabled(unavailable || (!locked && !port_available))
                    .xsmall()
                    .map(|btn| {
                        if locked {
                            btn.danger().outline()
                        } else {
                            btn.ghost().text_color(cx.theme().primary.opacity(
                                if unavailable || !port_available {
                                    0.4
                                } else {
                                    1.
                                },
                            ))
                        }
                    })
                    .icon(icon(if locked {
                        IconName::Square
                    } else {
                        IconName::AudioLines
                    }))
                    .label(l10n::tr(if monitor.session.reconnecting.is_some() {
                        "action.cancelReconnect"
                    } else if locked {
                        "action.disconnectSerial"
                    } else {
                        "action.openSerial"
                    }))
                    .on_click(ui::ws_click(&self.ws, move |w, cx| {
                        w.toggle_serial_monitor(pid, cx);
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preferences::PreferencesStore;
    use gpui_kit::{TestAppContext, VisualTestContext, size, test::TestWindowExt};

    #[gpui_kit::test]
    fn quick_commands_preserve_invalid_drafts_and_save_the_selected_encoding(
        cx: &mut TestAppContext,
    ) {
        let _guard = crate::lock_workspace_test();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let root = std::env::temp_dir().join(format!("ochetos-command-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("settings.json");
        let _cleanup = std::mem::DropGuard::new(root, |dir| std::fs::remove_dir_all(dir).unwrap());
        let mut store = PreferencesStore::load_or_default(file.clone()).unwrap();
        store.data_mut().auto_check_updates = false;
        store.data_mut().serial_preferences.send_format = SerialFormat::Hex;
        let ws = cx.new(|cx| Workspace::initialize(store, cx));
        let owner = ws.clone();
        let window = cx.open_window(size(px(490.), px(240.)), move |window, cx| {
            SerialComposer::new(Target::Serial, owner, window, cx)
        });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click("serial-snippets-toggle", cx);
        });
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("serial-snippets-toggle").expanded(), Some(true));
            assert_eq!(window.find("snip-save-btn").disabled(), Some(true));
            window.click("snippet-name", cx);
            window.input("Ping", cx);
            window.click("serial-command-input", cx);
            window.input("A", cx);
        });
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click("snip-save-btn", cx);
            assert_eq!(
                ws.read(cx).store.data().serial_snippets,
                [] as [SerialSnippet; 0]
            );
            assert_eq!(
                ws.read(cx).status_notice.as_ref().unwrap().1,
                l10n::tr("core.serial.invalidHEX")
            );
            assert_eq!(window.find("snippet-name").value(), Some("Ping"));
            window.click("serial-command-input", cx);
            window.press("end", cx);
            window.input("A", cx);
        });
        cx.update(|window, cx| {
            window.click("snip-save-btn", cx);
            window.render_frame(cx);
            let saved = PreferencesStore::load_or_default(file.clone()).unwrap();
            let command = &saved.data().serial_snippets[0];
            assert_eq!(command.command.payload().unwrap(), [0xaa]);
            assert_eq!(command.name, "Ping");
            let id = command.id.as_u128() as u64;
            let delete = window.find(("snip-del", id));
            assert_eq!(
                delete.label(),
                Some(l10n::tr_args("serial.snippets.delete", &["Ping"]).as_str())
            );
            assert_eq!(window.find(("snip-send", id)).disabled(), Some(true));
            assert!(delete.bounds().right() <= px(490.));
            // Force a rename failure after a successful save. The previous
            // command must stay usable in memory and no temp file may leak.
            std::fs::remove_file(&file).unwrap();
            std::fs::create_dir(&file).unwrap();
            window.click("snippet-name", cx);
            window.input("Retry", cx);
            window.click("snip-save-btn", cx);
            window.render_frame(cx);
            assert_eq!(window.find("snippet-name").value(), Some("Retry"));
            assert_eq!(
                ws.read(cx).store.data().serial_snippets,
                saved.data().serial_snippets
            );
            window.click(("snip-del", id), cx);
            assert_eq!(
                ws.read(cx).store.data().serial_snippets,
                saved.data().serial_snippets
            );
            assert_eq!(
                std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
                1
            );
            std::fs::remove_dir(&file).unwrap();
            window.click(("snip-del", id), cx);
            assert_eq!(
                PreferencesStore::load_or_default(file)
                    .unwrap()
                    .data()
                    .serial_snippets
                    .len(),
                0
            );
            let composer = window.root::<SerialComposer>().flatten().unwrap();
            let input = composer.read(cx).input.clone();
            input.update(cx, |state, cx| state.set_value("", window, cx));
        });
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("snip-save-btn").disabled(), Some(true));
        });
    }
}
