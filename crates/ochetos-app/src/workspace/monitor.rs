use super::{
    Context, LineKind, MonitorState, OchetosError, Result, SerialCommand, SerialDevice,
    SerialSnippet, Target, Uuid, Workspace, l10n, serial_session::Reconnect, theme,
};
use ochetos_core::error::ErrorCode;
use ochetos_core::hardware::UsbIdentity;
use ochetos_core::serial_traffic::SerialFormat;
use std::time::Duration;

pub(super) fn matching_port<'a>(
    devices: &'a [SerialDevice],
    identity: &UsbIdentity,
) -> Result<Option<&'a SerialDevice>> {
    let mut matches = devices
        .iter()
        .filter(|d| d.usb_identity.as_ref() == Some(identity));
    let first = matches.next();
    if matches.next().is_some() {
        return Err(OchetosError::coded(
            ErrorCode::DeviceAmbiguous,
            "serial.reconnectManually",
        ));
    }
    Ok(first)
}

fn timestamp(millis: u128) -> String {
    let hours = millis / 3_600_000;
    let minutes = millis / 60_000 % 60;
    let seconds = millis / 1_000 % 60;
    let fraction = millis % 1_000;
    format!("+{hours:02}:{minutes:02}:{seconds:02}.{fraction:03}")
}

impl MonitorState {
    fn log(&mut self, text: &str, kind: LineKind) {
        let stamp = timestamp(self.session.started.elapsed().as_millis());
        self.output.append_entry(text, kind, Some(&stamp));
    }

    pub(super) fn drain_rx(&mut self, format: SerialFormat) {
        self.session.drain(format, |text, gap, millis| {
            self.output.append_text(text, gap, Some(&timestamp(millis)));
        });
    }

    pub(super) fn finish_stream(&mut self) {
        let tail = self.session.finish_decoding();
        if !tail.is_empty() {
            let stamp = timestamp(self.session.started.elapsed().as_millis());
            self.output.append_text(&tail, false, Some(&stamp));
        }
        self.output.finish_stream();
    }

    fn disconnect(&mut self, format: SerialFormat) {
        self.session.disconnect();
        self.drain_rx(format);
        self.finish_stream();
    }
}

impl Workspace {
    pub fn monitor(&self, owner: Target) -> Option<&MonitorState> {
        match owner {
            Target::Project(id) => Some(&self.project(id)?.monitor),
            Target::Serial => Some(&self.serial.monitor),
            Target::Flash => None,
        }
    }
    pub fn monitor_mut(&mut self, owner: Target) -> Option<&mut MonitorState> {
        match owner {
            Target::Project(id) => Some(&mut self.project_mut(id)?.monitor),
            Target::Serial => Some(&mut self.serial.monitor),
            Target::Flash => None,
        }
    }

    fn connected_monitor_mut(&mut self, id: Target, session: Uuid) -> Option<&mut MonitorState> {
        self.monitor_mut(id)
            .filter(|p| p.session.connection_id == Some(session))
    }
    pub fn toggle_serial_monitor(&mut self, target: impl Into<Target>, cx: &mut Context<'_, Self>) {
        let target = target.into();
        let Some(format) = self.target(target).map(|state| state.prefs.receive_format) else {
            return;
        };
        if let Some(proj) = self.monitor_mut(target)
            && proj.session.is_listening()
        {
            proj.disconnect(format);
            proj.log(&l10n::tr("status.serialStopped"), LineKind::Info);
            cx.notify();
            return;
        }
        let Some(state) = self.target(target) else {
            return;
        };
        let Some(port_id) = state.prefs.selected_monitor_port.clone() else {
            self.set_banner(
                theme::CalloutKind::Warning,
                l10n::tr("error.selectMonitorSerial"),
            );
            cx.notify();
            return;
        };
        let Some(device) = self
            .serial_devices
            .iter()
            .find(|d| d.id == port_id)
            .cloned()
        else {
            self.set_banner(theme::CalloutKind::Warning, l10n::tr("issue.noSerialPort"));
            cx.notify();
            return;
        };
        if let Some(err) = self.port_conflict(&port_id) {
            return self.report_error(err, cx);
        }
        if let Err(err) = self.open_monitor_port(target, &device) {
            self.report_error(err, cx);
        }
        cx.notify();
    }

    fn open_monitor_port(&mut self, target: Target, device: &SerialDevice) -> Result<()> {
        let Some(state) = self.target(target) else {
            return Ok(());
        };
        let settings = state.prefs.configuration.serial.clone();
        // A duplicate at the start is ambiguous even if only one remains after unplugging.
        let mut identity = device
            .usb_identity
            .clone()
            .filter(|id| matches!(matching_port(&self.serial_devices, id), Ok(Some(_))));
        let label = device.label.clone();
        let tx_rx = self.event_tx.clone();
        let tx_disc = self.event_tx.clone();
        let session = Uuid::new_v4();
        let Some(proj) = self.monitor_mut(target) else {
            return Ok(());
        };
        let reconnecting = proj.session.reconnecting.is_some();
        proj.session.connect(
            session,
            device,
            &settings,
            |devices| {
                if let Some(id) = &identity
                    && let Err(err) = matching_port(devices, id)
                {
                    if reconnecting {
                        return Err(err);
                    }
                    identity = None;
                }
                Ok(())
            },
            move || {
                tx_rx.post(move |w, _| {
                    let Some(format) = w.target(target).map(|s| s.prefs.receive_format) else {
                        return;
                    };
                    if let Some(proj) = w.connected_monitor_mut(target, session) {
                        proj.drain_rx(format);
                    }
                });
            },
            move |reason| {
                let reason = reason.to_string();
                let label = label.clone();
                tx_disc.post(move |w, cx| {
                    w.monitor_disconnected(target, session, &reason, label, cx);
                });
            },
        )?;
        proj.session.unique_identity = identity;
        proj.log(
            &l10n::tr_args("status.serialListening", &[&device.label]),
            LineKind::Success,
        );
        Ok(())
    }

    fn monitor_disconnected(
        &mut self,
        target: Target,
        session: Uuid,
        reason: &str,
        label: String,
        cx: &Context<'_, Self>,
    ) {
        let Some(state) = self.target(target) else {
            return;
        };
        let format = state.prefs.receive_format;
        let reconnect = state.prefs.auto_reconnect;
        let Some(monitor) = self.connected_monitor_mut(target, session) else {
            return;
        };
        let identity = monitor.session.unique_identity.take();
        monitor.disconnect(format);
        monitor.log(reason, LineKind::Warning);
        if !reconnect {
            return;
        }
        let Some(identity) = identity else {
            monitor.log(&l10n::tr("serial.reconnectManually"), LineKind::Warning);
            return;
        };
        monitor.log(&l10n::tr("serial.waiting"), LineKind::Info);
        monitor.session.reconnecting = Some(Reconnect {
            identity,
            label,
            retry: None,
            busy: false,
        });
        // The arrival notification can precede the old reader's disconnect callback.
        self.schedule_retry(target, cx);
    }

    pub(super) fn schedule_retry(&mut self, target: Target, cx: &Context<'_, Self>) {
        if let Some(wait) = self
            .monitor_mut(target)
            .and_then(|m| m.session.reconnecting.as_mut())
            && wait.retry.is_none()
        {
            wait.retry = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let _ = this.update(cx, |w, cx| {
                    if let Some(wait) = w
                        .monitor_mut(target)
                        .and_then(|m| m.session.reconnecting.as_mut())
                    {
                        wait.retry = None;
                        // A replug may have changed the attachment ID or port name
                        // since the last notification. Never retry a cached path.
                        w.refresh_hardware(cx);
                    }
                });
            }));
        }
    }

    /// Idle until the next hotplug notification if the original device is absent.
    pub(super) fn retry_monitor(&mut self, target: Target, cx: &Context<'_, Self>) {
        let Some(wait) = self
            .monitor(target)
            .and_then(|m| m.session.reconnecting.as_ref())
        else {
            return;
        };
        let result = match matching_port(&self.serial_devices, &wait.identity) {
            Ok(None) => return,
            Ok(Some(device)) => {
                let device = device.clone();
                self.port_conflict(&device.id).map_or_else(
                    || self.open_monitor_port(target, &device).map(|()| device.id),
                    |reason| Err(OchetosError::coded_msg(ErrorCode::PortBusy, reason)),
                )
            }
            Err(err) => Err(err),
        };
        match result {
            Ok(port) => {
                if let Some(state) = self.target_mut(target)
                    && state.prefs.selected_monitor_port.as_ref() != Some(&port)
                {
                    state.prefs.selected_monitor_port = Some(port);
                    self.persist_target_prefs(target);
                }
            }
            Err(err) if matches!(err.code(), ErrorCode::PortBusy | ErrorCode::DeviceNotFound) => {
                if err.code() == ErrorCode::PortBusy
                    && let Some(monitor) = self.monitor_mut(target)
                    && let Some(wait) = &mut monitor.session.reconnecting
                    && !wait.busy
                {
                    wait.busy = true;
                    monitor.log(&err.to_string(), LineKind::Warning);
                }
                self.schedule_retry(target, cx);
            }
            Err(err) => {
                if let Some(monitor) = self.monitor_mut(target) {
                    monitor.session.reconnecting = None;
                    monitor.log(&err.to_string(), LineKind::Error);
                }
            }
        }
    }

    pub fn send_serial_command(
        &mut self,
        target: Target,
        command: SerialCommand,
        cx: &mut Context<'_, Self>,
    ) -> Option<gpui_kit::Task<bool>> {
        let proj = self.monitor_mut(target)?;
        let encoded = match command.payload() {
            Ok(bytes) => bytes,
            Err(e) => {
                self.report_error(e, cx);
                return None;
            }
        };
        let (session, port) = proj.session.begin_send()?;
        cx.notify();
        let started = proj.session.started;
        let write = cx.background_executor().spawn(async move {
            port.send(&encoded)?;
            Result::Ok((encoded, started.elapsed().as_millis()))
        });
        Some(cx.spawn(async move |this, cx| {
            let result = write.await;
            this.update(cx, |w, cx| {
                let Some(proj) = w.connected_monitor_mut(target, session) else {
                    return false;
                };
                proj.session.sending = false;
                cx.notify();
                match result {
                    Ok((bytes, millis)) => {
                        proj.session.record_sent(bytes.len());
                        proj.output.append_entry(
                            &command.echo_text(&bytes),
                            LineKind::Tx,
                            Some(&timestamp(millis)),
                        );
                        true
                    }
                    Err(e) => {
                        w.report_error(e, cx);
                        false
                    }
                }
            })
            .unwrap_or(false)
        }))
    }

    /// Save only commands that can be encoded and sent in their stored format.
    pub fn add_snippet(&mut self, snippet: SerialSnippet, cx: &mut Context<'_, Self>) -> bool {
        if let Err(err) = snippet.command.payload() {
            self.report_error(err, cx);
            return false;
        }
        self.store.data_mut().serial_snippets.push(snippet);
        if let Err(err) = self.store.save() {
            self.store.data_mut().serial_snippets.pop();
            self.report_error(l10n::tr_args("error.configSave", &[&err.to_string()]), cx);
            return false;
        }
        cx.notify();
        true
    }

    pub fn remove_snippet(&mut self, id: Uuid, cx: &mut Context<'_, Self>) {
        let snippets = &mut self.store.data_mut().serial_snippets;
        let Some(index) = snippets.iter().position(|s| s.id == id) else {
            return;
        };
        let removed = snippets.remove(index);
        if let Err(err) = self.store.save() {
            self.store.data_mut().serial_snippets.insert(index, removed);
            self.report_error(l10n::tr_args("error.configSave", &[&err.to_string()]), cx);
            return;
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preferences::PreferencesStore;
    use gpui_kit::{AppContext as _, TestAppContext};

    fn port(path: &str, serial: &str, interface: u8) -> SerialDevice {
        SerialDevice {
            id: path.into(),
            label: path.into(),
            registry_id: 12,
            is_usb: true,
            product_name: None,
            usb_identity: Some(UsbIdentity {
                vendor_id: 0x0483,
                product_id: 0x5740,
                serial_number: serial.into(),
                interface_number: Some(interface),
            }),
        }
    }

    #[test]
    fn reconnect_follows_the_unique_usb_interface_across_port_changes() {
        let original = port("COM3", "A", 0).usb_identity.unwrap();
        let mut ports = vec![port("COM3", "B", 0), port("COM4", "A", 1)];
        assert_eq!(matching_port(&ports, &original).unwrap(), None);
        ports.push(port("COM5", "A", 0));
        assert_eq!(matching_port(&ports, &original).unwrap(), Some(&ports[2]));
        ports.push(port("COM6", "A", 0));
        assert_eq!(
            matching_port(&ports, &original).unwrap_err().code(),
            ErrorCode::DeviceAmbiguous
        );
    }

    #[gpui_kit::test]
    fn reconnect_respects_reservations_and_cancellation_and_stops_on_ambiguity(
        cx: &mut TestAppContext,
    ) {
        let _guard = crate::lock_workspace_test();
        let root = std::env::temp_dir().join(format!("ochetos-reconnect-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("settings.json");
        let _cleanup = std::mem::DropGuard::new(root, |dir| std::fs::remove_dir_all(dir).unwrap());
        let mut store = PreferencesStore::load_or_default(file.clone()).unwrap();
        store.data_mut().auto_check_updates = false;
        let ws = cx.new(|cx| Workspace::initialize(store, cx));
        let owner = Target::Serial;
        let serial = Uuid::new_v4().to_string();
        let device = port("COM5", &serial, 0);
        let disconnect = |w: &mut Workspace, cx: &Context<'_, Workspace>| {
            let session = Uuid::new_v4();
            w.serial.monitor.session.connection_id = Some(session);
            w.serial.monitor.session.unique_identity = device.usb_identity.clone();
            w.monitor_disconnected(owner, session, "lost", "COM3".into(), cx);
            w.monitor_disconnected(owner, session, "stale", "COM3".into(), cx);
            assert!(
                !w.serial
                    .monitor
                    .output
                    .buffer
                    .transcript()
                    .contains("stale")
            );
        };
        ws.update(cx, |w, cx| {
            w.update_target_prefs(owner, cx, |s| {
                s.prefs.auto_reconnect = true;
                s.prefs.selected_monitor_port = Some("COM3".into());
            });
            w.serial_devices = vec![device.clone()];
            w.start_task("UART".into(), None, false);
            w.active_task.as_mut().unwrap().uart_port = Some(device.id.clone());
            disconnect(w, cx);
            w.retry_monitor(owner, cx);
            assert_eq!(
                w.serial.monitor.output.buffer.lines().last().unwrap().text,
                w.port_conflict(&device.id).unwrap()
            );
            assert!(w.serial.monitor.session.is_listening());
            assert!(w.serial.monitor.session.begin_send().is_none());
            assert_eq!(w.monitor_owner("COM5"), None);
            assert_eq!(
                w.serial.state.prefs.selected_monitor_port.as_deref(),
                Some("COM3")
            );
        });
        cx.run_until_parked();
        ws.update(cx, |w, cx| {
            w.toggle_serial_monitor(owner, cx);
            assert!(!w.serial.monitor.session.is_listening());
            w.active_task = None;
            w.serial_devices.push(port("COM6", &serial, 0));
        });
        cx.background_executor.advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        ws.update(cx, |w, cx| {
            let monitor = &w.serial.monitor;
            assert_eq!(
                monitor.output.buffer.lines().last().unwrap().text,
                l10n::tr("status.serialStopped")
            );
            disconnect(w, cx);
            w.retry_monitor(owner, cx);
            assert!(!w.serial.monitor.session.is_listening());
            assert_eq!(
                w.serial.monitor.output.buffer.lines().last().unwrap().text,
                l10n::tr("serial.reconnectManually")
            );
            // A delayed retry must rescan instead of acting on stale duplicates.
            disconnect(w, cx);
        });
        cx.run_until_parked();
        cx.background_executor.advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        ws.update(cx, |w, cx| {
            let wait = w.serial.monitor.session.reconnecting.as_ref().unwrap();
            assert!(wait.retry.is_none());
            assert_eq!(
                matching_port(&w.serial_devices, &wait.identity).unwrap(),
                None
            );
            assert_eq!(
                w.serial.state.prefs.selected_monitor_port.as_deref(),
                Some("COM3")
            );
            w.update_target_prefs(owner, cx, |s| s.prefs.auto_reconnect = false);
            assert!(!w.serial.monitor.session.is_listening());
            assert!(
                !PreferencesStore::load_or_default(file)
                    .unwrap()
                    .data()
                    .serial_preferences
                    .auto_reconnect
            );
        });
    }

    #[test]
    fn format_changes_separate_rows_and_reset_incomplete_utf8_ansi_and_hex() {
        let mut monitor = MonitorState::new(false);
        for (format, bytes) in [
            (SerialFormat::Text, &b"first\xe4"[..]),
            (SerialFormat::Hex, &[0xab]),
            (SerialFormat::Text, b"\x1b[31mred\x1b["),
            (SerialFormat::Hex, &[0x31, 0xff]),
        ] {
            let text = monitor.session.decode_received_bytes(bytes, format);
            monitor.output.append_stream(&text);
            monitor.finish_stream();
        }
        assert_eq!(
            monitor.output.buffer.transcript(),
            "first�\nAB\nred\n31 FF\n"
        );
        let lines = monitor.output.buffer.lines();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[3].style_runs, []);
    }
}
