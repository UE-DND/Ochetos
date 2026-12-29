use crate::workspace::{Target, Workspace, commands};
use crate::{components::workbench::WorkbenchView, ui};
use gpui_kit::{AnyElement, App, Entity, div, px, relative};
use gpui_kit::{Div, prelude::*};
use ochetos_core::l10n;
use ochetos_workbench::layout::ConsolePane;
/// Standalone monitor with its own session and console.
pub fn render(view: Entity<WorkbenchView>, cx: &App) -> AnyElement {
    let controls = div()
        .id("serial-page-controls")
        .max_w(relative(0.72))
        .h(px(36.))
        .overflow_x_scroll()
        .child(WorkbenchView::console_tools(&view, ConsolePane::Serial, cx));
    ui::page(l10n::tr("pane.serial"), controls, view, cx)
}

/// Bind the monitor toggle to the session shown by this page.
pub(super) fn bind_actions(root: Div, target: Target, ws: &Entity<Workspace>) -> Div {
    let owner = ws.clone();
    root.on_action(move |_: &commands::ToggleSerialMonitor, _, cx| {
        owner.update(cx, |w, cx| {
            if matches!(target, Target::Project(_)) {
                w.show_pane(ochetos_workbench::layout::ConsolePane::Serial, cx);
            }
            w.toggle_serial_monitor(target, cx);
        });
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preferences::{Page, PreferencesStore};
    use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{Context, MouseButton, TestAppContext, VisualTestContext, Window, size};
    use ochetos_workbench::console_buffer::LineKind;
    use uuid::Uuid;

    struct SerialPage(Entity<WorkbenchView>);

    impl Render for SerialPage {
        fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
            render(self.0.clone(), cx)
        }
    }

    #[gpui_kit::test]
    fn serial_options_persist_and_copy_uses_visible_timestamps(cx: &mut TestAppContext) {
        let _guard = crate::lock_workspace_test();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let root = std::env::temp_dir().join(format!("ochetos-serial-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("settings.json");
        let _cleanup = std::mem::DropGuard::new(root, |dir| std::fs::remove_dir_all(dir).unwrap());
        let mut store = PreferencesStore::load_or_default(file.clone()).unwrap();
        store.data_mut().auto_check_updates = false;
        store.data_mut().last_page = Some(Page::Serial);
        let ws = cx.new(|cx| Workspace::initialize(store, cx));
        ws.update(cx, |w, _| {
            w.serial.monitor.output.buffer.append_entry(
                "PING",
                LineKind::Tx,
                Some("+00:00:00.004"),
            );
        });
        let window = cx.open_window(size(px(1050.), px(540.)), move |window, cx| {
            SerialPage(cx.new(|cx| WorkbenchView::new(Target::Serial, ws, window, cx)))
        });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.simulate_accessibility_activation();
        for key in [
            "serial.autoReconnect",
            "serial.showTimestamps",
            "console.copyAll",
        ] {
            cx.update(|window, cx| {
                window.render_frame(cx);
                window.click(("wb-more", 0_u64), cx);
            });
            cx.update(|window, cx| {
                window.render_frame(cx);
                if key == "console.copyAll" {
                    for option in ["serial.autoReconnect", "serial.showTimestamps"] {
                        assert_eq!(
                            window.find_by_label(&l10n::tr(option)).checked(),
                            Some(true)
                        );
                    }
                }
                let center = window.find_by_label(&l10n::tr(key)).bounds().center();
                window.pointer_down(center, MouseButton::Left, cx);
                window.pointer_up(center, MouseButton::Left, cx);
            });
            cx.run_until_parked();
        }
        let saved = PreferencesStore::load_or_default(file).unwrap();
        assert!(saved.data().serial_preferences.auto_reconnect);
        assert!(saved.data().serial_preferences.show_timestamps);
        assert!(!saved.data().flash_preferences.show_timestamps);
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().as_deref(),
            Some("+00:00:00.004  TX  PING\n")
        );
    }
}
