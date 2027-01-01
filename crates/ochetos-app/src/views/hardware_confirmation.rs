use crate::theme::mono_font_family;
use crate::theme::type_scale;
use crate::ui;
use crate::workspace::{PendingFirmware, Workspace};
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{Cancel, Confirm, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::separator::Separator;
use gpui_kit::component::{ActiveTheme, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, Context, Entity, IntoElement, Render, Subscription, Window, div, prelude::*, px,
};
use ochetos_core::cube_cli::ChipConnection;
use ochetos_core::firmware_image::{FirmwareImage, FirmwareInput};
use ochetos_core::l10n;
use ochetos_core::stm32_workflow::{ConfirmedTarget, WorkflowAction};

/// Confirms the identified target and, for BIN input, its load address.
pub struct HardwareConfirmationModal {
    ws: Entity<Workspace>,
    addr_input: Entity<InputState>,
    _subs: Vec<Subscription>,
}

impl HardwareConfirmationModal {
    /// Focus the address field only when the dialog requests a BIN load address.
    pub(super) fn focus_address(&self, window: &mut Window, cx: &mut App) {
        if self
            .ws
            .read(cx)
            .pending_confirmation
            .as_ref()
            .and_then(|p| p.firmware.as_ref())
            .is_some_and(|f| f.starts.is_some())
        {
            self.addr_input
                .update(cx, |input, cx| input.focus(window, cx));
        }
    }

    /// Binds the editable address to this confirmation only.
    pub fn new(ws: Entity<Workspace>, window: &mut Window, cx: &mut Context<'_, Self>) -> Self {
        let addr_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(l10n::tr("sheet.binary.placeholder"))
        });
        let sub_input = cx.subscribe(&addr_input, |this, input_ent, ev, cx| {
            if matches!(ev, InputEvent::Change) {
                let text = input_ent.read(cx).value().to_string();
                this.ws.update(cx, |w, _| {
                    if let Some(firmware) = w
                        .pending_confirmation
                        .as_mut()
                        .and_then(|p| p.firmware.as_mut())
                    {
                        firmware.address_input = text;
                    }
                });
                cx.notify();
            }
        });
        let sub_ws = cx.observe(&ws, |_, _, cx| cx.notify());

        Self {
            ws,
            addr_input,
            _subs: vec![sub_input, sub_ws],
        }
    }
}

/// Accept only the operation for which the user activated the control.
pub(super) fn confirm_pending_hardware(ws: &Entity<Workspace>, erase: bool, cx: &mut App) -> bool {
    ws.update(cx, |w, cx| {
        let Some(pending) = w.pending_confirmation.as_ref() else {
            return false;
        };
        if pending.firmware.is_none() != erase {
            return false;
        }
        let Ok(addr) = pending
            .firmware
            .as_ref()
            .map_or(Ok(None), PendingFirmware::resolved_address)
        else {
            return false;
        };
        let Some(confirmed_state) = w.pending_confirmation.take() else {
            return false;
        };
        let confirmed = ConfirmedTarget {
            connection: confirmed_state.connection.clone(),
            chip: confirmed_state.chip,
        };
        let action = match confirmed_state.firmware {
            Some(firmware) => match firmware.input.into_image(addr) {
                Ok(image) => WorkflowAction::Flash {
                    file: firmware.file,
                    image: image.into(),
                    standalone: firmware.standalone,
                },
                Err(err) => {
                    w.report_error(err, cx);
                    return true;
                }
            },
            None => WorkflowAction::EraseFlash,
        };
        w.run_workflow(
            confirmed_state.target,
            action,
            Some(confirmed),
            Some(&confirmed_state.connection),
            cx,
        );
        cx.notify();
        true
    })
}

impl Render for HardwareConfirmationModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let Some(pending) = self.ws.read(cx).pending_confirmation.as_ref() else {
            return div().into_any_element();
        };

        let firmware = pending.firmware.as_ref();
        let is_erase = firmware.is_none();
        let binary = firmware.filter(|f| f.starts.is_some());
        let starts = binary.and_then(|f| f.starts.clone());
        let address = binary.map_or(Ok(None), PendingFirmware::resolved_address);
        let (start, error) = match address {
            Ok(start) => (start, None),
            Err(err) => (None, Some(err)),
        };
        let show_error =
            error.is_some() && binary.is_some_and(|f| !f.address_input.trim().is_empty());
        let addr_input = self.addr_input.clone();
        let ws_confirm = self.ws.clone();

        let target_label = format!(
            "{} · {} ({})",
            match &pending.connection {
                ChipConnection::Swd(p) => p.serial_number.as_deref().unwrap_or(&p.label),
                ChipConnection::Dfu(d) => d.serial_number.as_deref().unwrap_or(&d.label),
                ChipConnection::Uart(d) => &d.id,
            },
            pending.chip.title(),
            pending.chip.details()
        );
        let file_label = firmware.map(|f| {
            let (bytes, span) = match &f.input {
                FirmwareInput::Addressed(image) => {
                    let segments = image.segments();
                    let span = segments
                        .first()
                        .zip(segments.last())
                        .map(|(first, last)| first.address..last.range().end);
                    (image.byte_count(), span)
                }
                FirmwareInput::Binary(bytes) => (
                    bytes.len(),
                    start.map(|addr| addr..addr + bytes.len() as u64),
                ),
            };
            let size = l10n::tr_args("sheet.flash.bytes", &[&bytes.to_string()]);
            let summary = if let Some(span) = span {
                let key = if span.end - span.start == bytes as u64 {
                    "sheet.flash.range"
                } else {
                    "sheet.flash.sparse"
                };
                l10n::tr_args(key, &[&size, &FirmwareImage::address_label(&span)])
            } else {
                size
            };
            v_flex()
                .gap(px(4.))
                .child(ui::mono_box(
                    Label::new(f.file.display().to_string())
                        .id("hw-file")
                        .selectable(true),
                    cx,
                ))
                .child(
                    LiveRegion::new("hw-write-size", summary)
                        .text_size(type_scale::CAPTION)
                        .text_color(cx.theme().secondary_foreground),
                )
        });

        // Erasing requires activation of this button, never the dialog's default action.
        let confirm_btn = if is_erase {
            Button::new("hw-confirm-ok")
                .danger()
                .label(l10n::tr("action.eraseFlash"))
                .on_click(move |_, _, cx| {
                    confirm_pending_hardware(&ws_confirm, true, cx);
                })
        } else {
            ui::dialog_button("hw-confirm-ok", Confirm { secondary: false }, window, cx)
                .primary()
                .label(l10n::tr("action.flashFirmware"))
        }
        .small()
        .disabled(error.is_some());

        v_flex()
            .gap(px(12.))
            .child(
                Label::new(l10n::tr_args("sheet.hardware.target", &[&target_label]))
                    .id("hw-target")
                    .text_size(type_scale::BODY)
                    .text_color(cx.theme().secondary_foreground),
            )
            .when(is_erase, |d| {
                d.child(Alert::error("hw-erase-warn", l10n::tr("sheet.erase.description")).small())
            })
            .children(file_label)
            .when_some(starts, |d, starts| {
                let default = format!("0x{:08X}", starts.start());
                d.child(
                    v_flex()
                        .gap(px(4.))
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(type_scale::CAPTION)
                                        .child(l10n::tr("sheet.binary.addressLabel")),
                                )
                                .child(
                                    Button::new("fill-default-bin-addr")
                                        .ghost()
                                        .xsmall()
                                        .label(l10n::tr_args(
                                            "sheet.binary.fillDefaultAddress",
                                            &[&default],
                                        ))
                                        .on_click(move |_, window, cx| {
                                            addr_input.update(cx, |st, cx| {
                                                st.replace_all(default.clone(), window, cx);
                                                st.focus(window, cx);
                                            });
                                        }),
                                ),
                        )
                        .child(
                            Input::new(&self.addr_input)
                                .id("hw-bin-address")
                                .aria_label(l10n::tr("sheet.binary.addressLabel"))
                                .small()
                                .font_family(mono_font_family())
                                .when(show_error, |i| i.border_color(cx.theme().danger)),
                        )
                        .when(!show_error && start.is_none(), |d| {
                            let hint = if starts.start() == starts.end() {
                                l10n::tr_args(
                                    "sheet.binary.onlyStart",
                                    &[&format!("0x{:08X}", starts.start())],
                                )
                            } else {
                                l10n::tr_args(
                                    "sheet.binary.allowed",
                                    &[
                                        &format!("0x{:08X}", starts.start()),
                                        &format!("0x{:08X}", starts.end()),
                                    ],
                                )
                            };
                            d.child(
                                Label::new(hint)
                                    .id("hw-address-hint")
                                    .text_size(type_scale::CAPTION)
                                    .text_color(cx.theme().secondary_foreground),
                            )
                        })
                        .when_some(error.filter(|_| show_error), |d, err| {
                            d.child(Alert::error("hw-addr-error", err.to_string()).small())
                        }),
                )
            })
            .child(Separator::horizontal())
            .child(
                DialogFooter::new()
                    .child(
                        ui::dialog_button("hw-confirm-cancel", Cancel, window, cx)
                            .outline()
                            .small()
                            .label(l10n::tr("action.cancel")),
                    )
                    .child(confirm_btn),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preferences::PreferencesStore;
    use crate::views::workspace_view::WorkspaceView;
    use crate::workspace::{PendingHardwareConfirmation, Target};
    use gpui_kit::component::{Root, WindowExt as _};
    use gpui_kit::{ExternalPaths, TestAppContext, VisualTestContext, size, test::TestWindowExt};
    use ochetos_core::{cube_cli::ChipInformation, hardware::STLinkProbe};
    use uuid::Uuid;

    fn assert_write_announcement(window: &Window, expected: &str) {
        let tree: serde_json::Value =
            serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
        let nodes = tree["nodes"].as_object().unwrap();
        assert!(
            nodes.values().any(|node| {
                let aria = &node["aria"];
                aria["role"] == "Status" && aria["value"] == expected && aria["label"] == expected
            }),
            "missing announcement {expected}"
        );
    }

    fn pending_erase() -> PendingHardwareConfirmation {
        PendingHardwareConfirmation {
            target: Target::Flash,
            connection: ChipConnection::Swd(STLinkProbe {
                id: 1,
                label: "ST-LINK".into(),
                serial_number: Some("123".into()),
            }),
            chip: ChipInformation {
                id: 0x410,
                name: None,
                flash_bytes: Some(1024),
                revision: None,
                bootloader: None,
                voltage: None,
                probe_serial_number: None,
            },
            firmware: None,
        }
    }

    #[gpui_kit::test]
    fn erase_focuses_cancel_and_both_enter_and_escape_dismiss_it(cx: &mut TestAppContext) {
        let _guard = crate::lock_workspace_test();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::workspace::commands::register_keybindings(cx);
            cx.set_reduce_motion(true);
        });
        let root = std::env::temp_dir().join(format!("ochetos-erase-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut store = PreferencesStore::load_or_default(root.join("settings.json")).unwrap();
        let _cleanup = std::mem::DropGuard::new(root, |dir| std::fs::remove_dir_all(dir).unwrap());
        store.data_mut().auto_check_updates = false;
        let mut workspace = None;
        let window = cx.open_window(size(px(880.), px(560.)), |window, cx| {
            let view = cx.new(|cx| WorkspaceView::new(store, window, cx));
            workspace = Some(view.read(cx).workspace.clone());
            Root::new(view, window, cx)
        });
        let ws = workspace.unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.simulate_accessibility_activation();
        for key in ["enter", "escape"] {
            cx.update(|_, cx| {
                ws.update(cx, |w, cx| {
                    w.pending_confirmation = Some(pending_erase());
                    cx.notify();
                });
            });
            cx.run_until_parked();
            cx.update(|window, cx| {
                window.render_frame(cx);
                assert!(window.has_active_dialog(cx));
                assert_eq!(window.find("hw-confirm-cancel").focused(), Some(true));
                assert_eq!(window.find("hw-confirm-ok").focused(), Some(false));
                // Even a dialog-level Confirm cannot authorize an erase.
                assert!(!confirm_pending_hardware(&ws, false, cx));
                assert_eq!(
                    ws.read(cx).pending_confirmation.as_ref().unwrap().chip.id,
                    0x410
                );
                window.press(key, cx);
            });
            cx.run_until_parked();
            cx.update(|window, cx| {
                window.render_frame(cx);
                assert!(!window.has_active_dialog(cx));
                let state = ws.read(cx);
                assert!(state.pending_confirmation.is_none());
                assert!(state.active_task.is_none());
                assert!(state.status_notice.is_none());
            });
        }
    }

    #[gpui_kit::test]
    fn rejected_drops_preserve_selection_and_bin_confirmation_obeys_flash_bounds(
        cx: &mut TestAppContext,
    ) {
        let _guard = crate::lock_workspace_test();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let root = std::env::temp_dir().join(format!("ochetos-confirm-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("fw.BIN");
        std::fs::write(&file, [1, 2, 3, 4]).unwrap();
        let mut store = PreferencesStore::load_or_default(root.join("settings.json")).unwrap();
        let _cleanup = std::mem::DropGuard::new(root, |dir| std::fs::remove_dir_all(dir).unwrap());
        store.data_mut().auto_check_updates = false;
        let ws = cx.new(|cx| Workspace::initialize(store, cx));
        cx.update(|cx| {
            ws.update(cx, |w, cx| w.select_firmware(file.clone(), cx));
            for (paths, message) in [
                (vec!["a.bin", "b.elf"], "flash.singleFile"),
                (vec!["bad.txt"], "core.image.unsupportedFormat"),
            ] {
                let paths = ExternalPaths(paths.into_iter().map(Into::into).collect());
                super::super::flash::drop_firmware(&ws, Target::Flash, &paths, cx);
                assert_eq!(ws.read(cx).flash.file.as_ref(), Some(&file));
                assert_eq!(
                    ws.read(cx).status_notice.as_ref().unwrap().1,
                    l10n::tr(message)
                );
            }
        });
        let expected_path = file.display().to_string();
        ws.update(cx, |w, _| {
            let input = FirmwareInput::read(&file, true).unwrap();
            w.pending_confirmation = Some(PendingHardwareConfirmation {
                firmware: Some(PendingFirmware {
                    starts: input.check_target(Some(1024)).unwrap(),
                    file,
                    standalone: true,
                    input,
                    address_input: String::new(),
                }),
                ..pending_erase()
            });
        });
        let owner = ws.clone();
        let window = cx.open_window(size(px(460.), px(440.)), move |window, cx| {
            HardwareConfirmationModal::new(owner, window, cx)
        });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("hw-confirm-ok").disabled(), Some(true));
            assert_eq!(window.find("hw-file").value(), Some(expected_path.as_str()));
            assert_write_announcement(window, &l10n::tr_args("sheet.flash.bytes", &["4"]));
            let target = window.find("hw-target");
            let target = target.value().unwrap();
            assert!(target.contains("123") && target.contains("0x410"));
            assert_eq!(
                window.find("hw-bin-address").label(),
                Some(l10n::tr("sheet.binary.addressLabel").as_str())
            );
            assert_eq!(
                window.find("hw-address-hint").value(),
                Some(l10n::tr_args("sheet.binary.allowed", &["0x08000000", "0x080003FC"]).as_str())
            );
            window.click("hw-bin-address", cx);
            window.input("0x080003FD", cx);
        });
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("hw-confirm-ok").disabled(), Some(true));
            assert!(!confirm_pending_hardware(&ws, false, cx));
            window.click("fill-default-bin-addr", cx);
        });
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("hw-bin-address").value(), Some("0x08000000"));
            assert_eq!(window.find("hw-bin-address").focused(), Some(true));
            assert_ne!(window.find("hw-confirm-ok").disabled(), Some(true));
            window.press("secondary-z", cx);
        });
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("hw-bin-address").value(), Some("0x080003FD"));
            assert_eq!(window.find("hw-confirm-ok").disabled(), Some(true));
            window.press("backspace", cx);
            window.input("C", cx);
        });
        cx.update(|window, cx| {
            window.render_frame(cx);
            let firmware = ws
                .read(cx)
                .pending_confirmation
                .as_ref()
                .unwrap()
                .firmware
                .as_ref()
                .unwrap();
            assert_eq!(firmware.resolved_address().unwrap(), Some(0x0800_03fc));
            let size = l10n::tr_args("sheet.flash.bytes", &["4"]);
            assert_write_announcement(
                window,
                &l10n::tr_args("sheet.flash.range", &[&size, "0x080003FC–0x080003FF"]),
            );
            assert!(!confirm_pending_hardware(&ws, true, cx));
        });
    }
}
