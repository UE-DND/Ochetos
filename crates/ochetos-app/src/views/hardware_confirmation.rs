use crate::theme::mono_font_family;
use crate::theme::type_scale;
use crate::ui;
use crate::workspace::{PendingFirmware, Workspace};
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{Cancel, Confirm, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::separator::Separator;
use gpui_kit::component::{ActiveTheme, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, Context, Entity, IntoElement, Render, Subscription, Window, div, prelude::*, px,
};
use ochetos_core::cube_cli::ChipConnection;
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
        let needs_address = binary.is_some();
        let error = binary.and_then(|f| f.resolved_address().err());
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
        let file_label = firmware.map(|f| f.file.display().to_string());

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
                div()
                    .text_size(type_scale::BODY)
                    .text_color(cx.theme().secondary_foreground)
                    .child(l10n::tr_args("sheet.hardware.target", &[&target_label])),
            )
            .when(is_erase, |d| {
                d.child(Alert::error("hw-erase-warn", l10n::tr("sheet.erase.description")).small())
            })
            .when_some(file_label, |d, f| d.child(ui::mono_box(f, cx)))
            .when(needs_address, |d| {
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
                                        .label(l10n::tr("sheet.binary.fillDefaultAddress"))
                                        .on_click(move |_, window, cx| {
                                            addr_input.update(cx, |st, cx| {
                                                st.replace_all("0x08000000", window, cx);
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
