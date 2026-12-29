use ochetos_core::error::Result;
use ochetos_core::hardware::{SerialConnection, SerialDecoder, SerialDevice, UsbIdentity};
use ochetos_core::project::SerialSettings;
use ochetos_core::serial_traffic::{SerialFormat, SerialHexView};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;
use uuid::Uuid;

// Keep raw bytes until the UI chooses the display format. One outstanding
// wake-up per nonempty queue bounds both event count and memory.
#[derive(Default)]
struct PendingRx {
    bytes: VecDeque<u8>,
    // Exclusive byte offsets in this burst, coalesced at millisecond precision.
    times: VecDeque<(usize, u128)>,
    received: usize,
}

impl PendingRx {
    const LIMIT: usize = 128 * 1024;

    fn push(&mut self, bytes: &[u8], millis: u128) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let wake = self.bytes.is_empty();
        self.received = self.received.saturating_add(bytes.len());
        let bytes = &bytes[bytes.len().saturating_sub(Self::LIMIT)..];
        let excess = (self.bytes.len() + bytes.len()).saturating_sub(Self::LIMIT);
        self.bytes.drain(..excess);
        self.bytes.extend(bytes);
        let lost = self.received - self.bytes.len();
        while self.times.front().is_some_and(|&(end, _)| end <= lost) {
            self.times.pop_front();
        }
        if let Some((end, time)) = self.times.back_mut()
            && *time == millis
        {
            *end = self.received;
        } else {
            self.times.push_back((self.received, millis));
        }
        wake
    }
}

/// Only the original USB interface can resume an interrupted session.
pub struct Reconnect {
    pub(super) identity: UsbIdentity,
    /// Last known port name, shown even if the system reuses the path.
    pub label: String,
    pub(super) busy: bool,
    pub(super) retry: Option<gpui_kit::Task<()>>,
}

pub struct SerialMonitorSession {
    /// A pending retry owns no handle and cannot send data.
    pub reconnecting: Option<Reconnect>,
    pub(super) unique_identity: Option<UsbIdentity>,
    pending: Arc<Mutex<PendingRx>>,
    pub(super) started: Instant,
    pub connection_id: Option<Uuid>,
    pub sending: bool,
    pub active_port: Option<String>,
    connection: Option<Arc<SerialConnection>>,
    decoder: SerialDecoder,
    partial_since: Option<u128>,
    hex_view: SerialHexView,
    pub total_rx_bytes: usize,
    pub total_tx_bytes: usize,
}

impl SerialMonitorSession {
    pub fn new() -> Self {
        Self {
            reconnecting: None,
            unique_identity: None,
            pending: Arc::default(),
            started: Instant::now(),
            connection_id: None,
            sending: false,
            active_port: None,
            connection: None,
            decoder: SerialDecoder::new(),
            partial_since: None,
            hex_view: SerialHexView::new(),
            total_rx_bytes: 0,
            total_tx_bytes: 0,
        }
    }

    pub const fn is_connected(&self) -> bool {
        self.connection.is_some()
    }

    /// Keep the port selection and framing locked while waiting for the device.
    pub const fn is_listening(&self) -> bool {
        self.is_connected() || self.reconnecting.is_some()
    }

    pub fn connect(
        &mut self,
        id: Uuid,
        device: &SerialDevice,
        settings: &SerialSettings,
        check: impl FnOnce(&[SerialDevice]) -> Result<()>,
        on_rx: impl Fn() + Send + Sync + 'static,
        on_disconnect: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<()> {
        debug_assert!(!self.is_connected());
        self.reset_decoder();

        // A replug continues the same timeline, including the disconnected interval.
        if self.reconnecting.is_none() {
            self.started = Instant::now();
        }
        let started = self.started;
        let pending = self.pending.clone();
        let conn = SerialConnection::open_checked(
            device.clone(),
            settings,
            check,
            move |bytes| {
                let millis = started.elapsed().as_millis();
                let wake = pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(bytes, millis);
                if wake {
                    on_rx();
                }
            },
            on_disconnect,
        )?;
        self.reconnecting = None;
        self.connection_id = Some(id);
        self.active_port = Some(device.id.clone());
        self.connection = Some(Arc::new(conn));
        Ok(())
    }

    pub fn disconnect(&mut self) {
        if let Some(conn) = self.connection.take() {
            conn.close();
        }
        self.reconnecting = None;
        self.unique_identity = None;
        self.connection_id = None;
        self.sending = false;
        self.active_port = None;
    }

    /// Discard pending bytes and restart the hex grid for an empty console.
    pub fn clear(&mut self) {
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = PendingRx::default();
        self.total_rx_bytes = 0;
        self.total_tx_bytes = 0;
        self.reset_decoder();
    }

    fn reset_decoder(&mut self) {
        self.decoder = SerialDecoder::new();
        self.partial_since = None;
        self.hex_view = SerialHexView::new();
    }

    /// Complete the last text character and close the current hexadecimal row.
    pub(super) fn finish_decoding(&mut self) -> Option<(String, u128)> {
        self.hex_view = SerialHexView::new();
        self.partial_since
            .take()
            .map(|time| (self.decoder.finish(), time))
    }

    /// Decode outside the producer lock and report any gap in the byte stream.
    pub(super) fn drain(&mut self, format: SerialFormat, mut append: impl FnMut(&str, bool, u128)) {
        let mut batch =
            std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner));
        let lost = batch.received - batch.bytes.len();
        if lost > 0 {
            self.reset_decoder();
        }
        self.total_rx_bytes = self.total_rx_bytes.saturating_add(batch.received);
        let bytes = batch.bytes.make_contiguous();
        let mut start = 0;
        for (end, millis) in batch.times {
            let end = end - lost;
            let chunk = &bytes[start..end];
            let gap = start == 0 && lost > 0;
            match format {
                SerialFormat::Hex => append(&self.hex_view.append(chunk), gap, millis),
                SerialFormat::Text => {
                    let text = self.decoder.append(chunk);
                    let mut rest = text.as_str();
                    // Only the first character can belong to an earlier read.
                    // New rows after it must use this read's timestamp.
                    if let Some(ch) = rest.chars().next()
                        && let Some(time) = self.partial_since.take()
                    {
                        let (first, tail) = rest.split_at(ch.len_utf8());
                        append(first, false, time);
                        rest = tail;
                    }
                    if self.decoder.has_partial_character() {
                        self.partial_since.get_or_insert(millis);
                    }
                    if gap || !rest.is_empty() {
                        append(rest, gap, millis);
                    }
                }
            }
            start = end;
        }
    }

    pub fn begin_send(&mut self) -> Option<(Uuid, Arc<SerialConnection>)> {
        if self.sending {
            return None;
        }
        let (id, port) = (self.connection_id?, self.connection.clone()?);
        self.sending = true;
        Some((id, port))
    }

    pub const fn record_sent(&mut self, len: usize) {
        self.total_tx_bytes = self.total_tx_bytes.saturating_add(len);
        // A local TX echo starts its own row, even during a partial RX hex row.
        self.hex_view = SerialHexView::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_changes_separate_rows_and_reset_incomplete_utf8_ansi_and_hex() {
        use crate::workspace::MonitorState;
        let mut monitor = MonitorState::new(false);
        for (format, bytes) in [
            (SerialFormat::Text, &b"first\xe4"[..]),
            (SerialFormat::Hex, &[0xab]),
            (SerialFormat::Text, b"\x1b[31mred\x1b["),
            (SerialFormat::Hex, &[0x31, 0xff]),
        ] {
            monitor.session.pending.lock().unwrap().push(bytes, 10);
            monitor.drain_rx(format);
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

    #[test]
    fn split_and_unfinished_characters_keep_the_time_of_the_first_byte() {
        use crate::workspace::MonitorState;
        let mut monitor = MonitorState::new(true);
        let pending = monitor.session.pending.clone();
        let receive = |bytes: &[u8], time| pending.lock().unwrap().push(bytes, time);
        receive(b"start\n\xe4", 2);
        monitor.drain_rx(SerialFormat::Text);
        receive(b"\xb8", 5);
        receive(b"\xad\nnext\n\xf0", 9);
        receive(b"\x9f", 13);
        monitor.drain_rx(SerialFormat::Text);
        monitor.finish_stream();
        assert_eq!(
            monitor.output.transcript(),
            "+00:00:00.002  start\n+00:00:00.002  中\n+00:00:00.009  next\n+00:00:00.009  �\n"
        );
        monitor.output.open_find(false);
        monitor.output.set_query("00.009".into());
        assert_eq!(monitor.output.search_results.matches.len(), 2);
    }

    #[test]
    fn timestamps_survive_batched_reads_format_changes_and_search_toggles() {
        use crate::workspace::MonitorState;
        use ochetos_workbench::search::MatchField;

        let mut monitor = MonitorState::new(false);
        let pending = monitor.session.pending.clone();
        let receive = |bytes: &[u8], time| pending.lock().unwrap().push(bytes, time);
        assert!(receive(b"\x1b[31mfirst", 7));
        assert!(!receive(b" part\r\nsecond\x1b[0m\n", 3_723_004));
        monitor.drain_rx(SerialFormat::Text);
        monitor.finish_stream();
        assert!(receive(&[0; 15], 3_724_005));
        assert!(!receive(&[0xaa, 0xbb], 3_724_009));
        monitor.drain_rx(SerialFormat::Hex);
        let tab = &mut monitor.output;
        let hex = "00 ".repeat(15);
        let plain = format!("first part\nsecond\n{hex}AA\nBB");
        assert_eq!(tab.transcript(), plain);
        tab.open_find(false);
        tab.set_query("01:02:04".into());
        assert_eq!(tab.search_results.matches, []);
        tab.set_timestamps(true);
        let timed = format!(
            "+00:00:00.007  first part\n+01:02:03.004  second\n+01:02:04.005  {hex}AA\n+01:02:04.009  BB"
        );
        assert_eq!(tab.transcript(), timed);
        assert_eq!(tab.search_results.matches.len(), 2);
        let current = tab.selected_match.as_ref().unwrap();
        assert_eq!(current.field, MatchField::Timestamp);
        assert_eq!(current.line_id, 3);
        assert_eq!(current.range, 1..9);
        tab.set_timestamps(false);
        assert_eq!(tab.transcript(), plain);
        assert_eq!(tab.selected_match, None);
        assert_eq!(tab.search_results.matches, []);
        tab.set_timestamps(true);
        tab.close_find();
        tab.auto_follow = true;
        tab.set_timestamps(false);
        assert!(tab.auto_follow);
        assert_eq!(tab.selected_match, None);
        tab.set_timestamps(true);
        tab.open_find(false);
        assert_eq!(tab.search_results.matches.len(), 2);
        tab.clear();
        assert_eq!(tab.transcript(), "");
        assert_eq!(tab.buffer.transcript(), "");
    }

    #[test]
    fn bursts_share_one_wakeup_and_gaps_break_partial_sequences() {
        let mut session = SerialMonitorSession::new();
        let push =
            |s: &SerialMonitorSession, bytes: &[u8]| s.pending.lock().unwrap().push(bytes, 1);
        assert!(push(&session, b"abc\xe4"));
        session.drain(SerialFormat::Text, |text, gap, _| {
            assert_eq!((text, gap), ("abc", false));
        });
        assert!(push(&session, &[1, 2]));
        let mut tail = vec![b'x'; PendingRx::LIMIT];
        tail[..2].copy_from_slice(&[0xb8, 0xad]);
        assert!(!push(&session, &tail));
        let mut output = String::new();
        session.drain(SerialFormat::Text, |text, gap, _| {
            assert!(gap);
            output.push_str(text);
        });
        assert_eq!(output, String::from_utf8_lossy(&tail));
        assert_eq!(session.total_rx_bytes, PendingRx::LIMIT + 6);
        assert!(push(&session, b"discard"));
        session.clear();
        assert!(push(&session, &[0xab]));
        output.clear();
        session.drain(SerialFormat::Hex, |text, gap, _| {
            assert!(!gap);
            output.push_str(text);
        });
        assert_eq!(output, "AB");
        assert_eq!(session.total_rx_bytes, 1);
    }
}
