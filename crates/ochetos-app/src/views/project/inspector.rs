use crate::theme::icon;
use crate::theme::type_scale;
use crate::ui;
use crate::workspace::Workspace;
use gpui_kit::assets::IconName;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::label::Label;
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::separator::Separator;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme, Disableable as _, Sizable as _, StyledExt as _, v_flex};
use gpui_kit::{AnyElement, App, Div, ElementId, Entity, SharedString, div, prelude::*, px};
use ochetos_core::firmware::FirmwareUsage;
use ochetos_core::hardware::ChipReadStatus;
use ochetos_core::l10n;
use ochetos_core::project::{CMakeBuildType, FlashMethod, SwdConnectMode};
use ochetos_core::stm32_workflow::WorkflowAction;
use uuid::Uuid;

pub fn render_project_inspector(
    ws: &Workspace,
    project_id: Uuid,
    ws_entity: Entity<Workspace>,
    cx: &App,
) -> AnyElement {
    let Some(project) = ws.project(project_id) else {
        return div().into_any_element();
    };
    let proj = &project.state;
    let busy = ws.busy();
    let cmake = proj.prefs.configuration.cmake.clone();
    let flash_opts = proj.prefs.configuration.flash_options.clone();
    let flash_method = proj.prefs.configuration.flash;

    let chip_info = ws.resolve_connection(project_id).map_or(None, |(c, _)| {
        ws.chip_readings.get(c.id()).and_then(|s| match s {
            ChipReadStatus::Ready(chip) => Some(chip),
            _ => None,
        })
    });

    v_flex()
        .id("project_inspector-scroll")
        .size_full()
        .bg(cx.theme().sidebar)
        .border_l_1()
        .border_color(cx.theme().border)
        .p(px(12.))
        .gap(px(12.))
        .overflow_y_scrollbar()
        .when_some(proj.corrupt_prefs_error.clone(), |d, err| {
            d.child(Alert::warning("insp-corrupt-prefs", err).small())
        })
        .child(
            inspector_section("inspector.targetHardware", 6., cx).child(chip_info.map_or_else(
                || ui::caption(l10n::tr("inspector.noTargetConnected"), cx).into_any_element(),
                |chip| {
                    v_flex()
                        .gap(px(2.))
                        .text_size(type_scale::CAPTION)
                        .child(div().font_semibold().child(chip.title().to_string()))
                        .child(
                            div()
                                .text_color(cx.theme().secondary_foreground)
                                .child(chip.details()),
                        )
                        .into_any_element()
                },
            )),
        )
        .child(Separator::horizontal())
        .child(
            inspector_section("inspector.firmwareData", 6., cx)
                .when_none(&project.last_artifact, |d| {
                    d.child(ui::caption(l10n::tr("inspector.firmwareEmpty"), cx))
                })
                .when_some(project.last_artifact.as_ref(), |d, artifact| {
                    let path = artifact.path.clone();
                    let name = path
                        .file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                        .into_owned();
                    d.child(
                        Button::new("reveal-artifact")
                            .link()
                            .small()
                            .max_w_full()
                            .accessibility_label(name.clone())
                            .tooltip(l10n::tr("action.revealELFInFinder"))
                            .on_click(move |_, _, cx| cx.reveal_path(&path))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(type_scale::BODY)
                                    .text_color(cx.theme().info)
                                    .child(name),
                            ),
                    )
                    .child(artifact.usage.map_or_else(
                        || ui::caption(l10n::tr("firmware.usageUnavailable"), cx),
                        |usage| {
                            firmware_usage(usage, chip_info.and_then(|chip| chip.flash_bytes), cx)
                        },
                    ))
                })
                .child({
                    let ws_flash = ws_entity.clone();
                    let flash_conflict = ws.flash_conflict(project_id).is_some();
                    Button::new("insp-flash-file-btn")
                        .outline()
                        .small()
                        .icon(icon(IconName::Upload))
                        .label(l10n::tr("action.flashFirmwareEllipsis"))
                        .disabled(busy)
                        .when(flash_conflict, |button| {
                            button.opacity(0.5).cursor_not_allowed()
                        })
                        .on_click(move |_, _, cx| {
                            ws_flash.update(cx, |w, cx| {
                                if w.report_flash_conflict(project_id, cx) {
                                    return;
                                }
                                Workspace::choose_and_flash_firmware(&ws_flash, project_id, cx);
                            });
                        })
                }),
        )
        .when(cmake.configure_preset.is_none(), |d| {
            let current_bt = cmake.build_type;
            let ws_bt = ws_entity.clone();
            d.child(Separator::horizontal()).child(
                inspector_section("inspector.buildType", 8., cx)
                    .child(
                        inspector_popup_button("insp-build-type", current_bt.as_str())
                            .disabled(busy)
                            .dropdown_menu(move |mut menu, _, _| {
                                for &bt in &CMakeBuildType::ALL {
                                    menu = menu.item(ui::target_pref_item(
                                        bt.as_str(),
                                        current_bt == bt,
                                        busy,
                                        &ws_bt,
                                        project_id,
                                        move |p| {
                                            p.prefs.configuration.cmake.build_type = bt;
                                        },
                                    ));
                                }
                                menu
                            }),
                    )
                    .child(
                        Button::new("insp-reconf-btn")
                            .outline()
                            .small()
                            .w_full()
                            .disabled(busy)
                            .label(l10n::tr("action.reconfigureCMake"))
                            .on_click(ui::ws_click(&ws_entity, move |w, cx| {
                                w.run_workflow(
                                    project_id,
                                    WorkflowAction::Reconfigure,
                                    None,
                                    None,
                                    cx,
                                );
                            })),
                    ),
            )
        })
        .when(flash_method == FlashMethod::Swd, |d| {
            let modes = [SwdConnectMode::Normal, SwdConnectMode::UnderReset];
            let selected_mode = modes
                .iter()
                .position(|&m| m == flash_opts.swd_mode)
                .unwrap_or(0);
            let ws_mode = ws_entity.clone();
            d.child(Separator::horizontal()).child(
                inspector_section("quickbar.swd.mode", 6., cx).child(
                    TabBar::new("insp-swd-mode-seg")
                        .segmented()
                        .small()
                        .w_full()
                        .selected_index(selected_mode)
                        .child(
                            Tab::new()
                                .flex_1()
                                .disabled(busy)
                                .label(l10n::tr("quickbar.swd.modeNormal")),
                        )
                        .child(
                            Tab::new()
                                .flex_1()
                                .disabled(busy)
                                .label(l10n::tr("quickbar.swd.modeUnderReset")),
                        )
                        .on_click(move |&idx, _, cx| {
                            if !busy && let Some(&mode) = modes.get(idx) {
                                ws_mode.update(cx, |w, cx| {
                                    w.update_target_prefs(project_id, cx, |p| {
                                        p.prefs.configuration.flash_options.swd_mode = mode;
                                    });
                                });
                            }
                        }),
                ),
            )
        })
        .when(flash_method != FlashMethod::Dfu, |d| {
            let swd = flash_method == FlashMethod::Swd;
            let selected = if swd {
                flash_opts.swd_frequency_khz
            } else {
                Some(flash_opts.uart_baud_rate)
            };
            d.child(Separator::horizontal())
                .child(section_title(
                    if swd {
                        "quickbar.swd.frequency"
                    } else {
                        "quickbar.uart.flashBaud"
                    },
                    cx,
                ))
                .child(
                    inspector_popup_button(
                        "connection-rate",
                        ui::connection_rate_label(swd, selected),
                    )
                    .disabled(busy)
                    .dropdown_menu(move |menu, _, _| {
                        ui::connection_rates(menu, &ws_entity, project_id, swd, selected, busy)
                    }),
                )
        })
        .into_any_element()
}

fn firmware_usage(usage: FirmwareUsage, capacity: Option<usize>, cx: &App) -> Div {
    let mut load = usage.load_label();
    let mut percent = None;
    let mut overflow = None;
    if let Some(required) = usage.required_flash_bytes
        && let Some(capacity) = capacity.filter(|&n| n > 0)
    {
        let size = l10n::byte_count(capacity);
        if required > capacity {
            overflow = Some(l10n::tr_args("inspector.flashOverflow", &[&size]));
        } else {
            let pct = usage.load_bytes as f64 / capacity as f64 * 100.;
            load = l10n::tr_args(
                "inspector.flashUsage",
                &[&load, &size, &format!("{pct:.1}")],
            );
            percent = Some(pct as f32);
        }
    }

    v_flex()
        .gap_1()
        .text_size(type_scale::CAPTION)
        .child(Label::new(load).id("insp-load-size").selectable(true))
        .when_some(percent, |d, pct| {
            d.child(
                Progress::new("insp-flash-usage")
                    .value(pct)
                    .xsmall()
                    .accessibility_label(l10n::tr("inspector.flashLoad")),
            )
        })
        .when_some(usage.minimum_flash_label(), |d, minimum| {
            d.child(
                Label::new(minimum)
                    .id("insp-minimum-flash")
                    .selectable(true),
            )
        })
        .when_some(overflow, |d, warning| {
            d.child(
                Label::new(warning)
                    .id("insp-flash-overflow")
                    .text_color(cx.theme().danger)
                    .selectable(true),
            )
        })
        .when_some(usage.ram_label(), |d, ram| {
            d.child(Label::new(ram).id("insp-ram-size").selectable(true))
        })
}

fn inspector_section(title_key: &str, gap: f32, cx: &App) -> Div {
    v_flex().gap(px(gap)).child(section_title(title_key, cx))
}

fn inspector_popup_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    Button::new(id)
        .outline()
        .small()
        .w_full()
        .justify_between()
        .label(label)
        .dropdown_caret(true)
}

fn section_title(key: &str, cx: &App) -> Div {
    div()
        .text_size(type_scale::CONTROL)
        .font_semibold()
        .text_color(cx.theme().foreground)
        .child(l10n::tr(key))
}

#[cfg(test)]
mod tests {
    use super::{FirmwareUsage, firmware_usage, l10n};
    use gpui_kit::{
        Context, IntoElement, Render, TestAppContext, Window, prelude::*, px, test::TestWindowExt,
    };

    struct UsageView(Option<usize>);

    impl Render for UsageView {
        fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
            firmware_usage(
                FirmwareUsage {
                    load_bytes: 8192,
                    required_flash_bytes: Some(32768),
                    ram_bytes: Some(1536),
                },
                self.0,
                cx,
            )
            .w(px(216.))
        }
    }

    #[gpui_kit::test]
    fn capacity_follows_the_target_and_warns_when_the_last_address_exceeds_flash(
        cx: &mut TestAppContext,
    ) {
        let _guard = crate::lock_workspace_test();
        let _language = std::mem::DropGuard::new(l10n::language(), l10n::set_language);
        l10n::set_language(l10n::AppLanguage::English);
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let (view, cx) = cx.add_window_view(|_, _| UsageView(None));
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("insp-load-size").value(), Some("Flash 8.0 KiB"));
            assert_eq!(
                window.find("insp-ram-size").value(),
                Some("Static RAM 1.5 KiB")
            );
            assert!(window.try_find("insp-flash-usage").is_none());
            assert!(
                window
                    .find("insp-minimum-flash")
                    .value()
                    .is_some_and(|s| s.contains("32768 B"))
            );

            for (capacity, percentage) in [(32768, 25.), (65536, 12.5)] {
                view.update(cx, |v, cx| {
                    v.0 = Some(capacity);
                    cx.notify();
                });
                window.render_frame(cx);
                let gauge = window.find("insp-flash-usage");
                assert_eq!(gauge.numeric_value(), Some(percentage));
                assert_eq!(
                    gauge.label(),
                    Some(l10n::tr("inspector.flashLoad").as_str())
                );
                assert!(window.try_find("insp-flash-overflow").is_none());
            }
            l10n::set_language(l10n::AppLanguage::ZhHans);
            window.set_rem_size(px(20.));
            view.update(cx, |v, cx| {
                v.0 = Some(16384);
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find("insp-flash-usage").is_none());
            let warning = window.find("insp-flash-overflow");
            assert!(warning.visible());
            assert!(warning.value().is_some_and(|s| s.contains("16.0 KiB")));
            let ram = window.find("insp-ram-size");
            assert_eq!(ram.value(), Some("静态 RAM 1.5 KiB"));
            assert!(warning.bounds().bottom() <= ram.bounds().top());
        });
    }
}
