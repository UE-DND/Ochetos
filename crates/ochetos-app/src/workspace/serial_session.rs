use ochetos_core::error::Result;
use ochetos_core::hardware::{SerialConnection, SerialDecoder, SerialDevice, UsbIdentity};
use ochetos_core::project::SerialSettings;
use ochetos_core::serial_traffic::{SerialFormat, SerialHexView};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use uuid::Uuid;

// Keep raw bytes until the UI chooses the display format. One outstanding
// wake-up per nonempty queue bounds both event count and memory.
#[derive(Default)]
struct PendingRx {
    bytes: VecDeque<u8>,
    received: usize,
}

impl PendingRx {
    const LIMIT: usize = 128 * 1024;

    fn push(&mut self, bytes: &[u8]) -> bool {
        let wake = self.bytes.is_empty() && !bytes.is_empty();
        self.received = self.received.saturating_add(bytes.len());
        let bytes = &bytes[bytes.len().saturating_sub(Self::LIMIT)..];
        let excess = (self.bytes.len() + bytes.len()).saturating_sub(Self::LIMIT);
        self.bytes.drain(..excess);
        self.bytes.extend(bytes);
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
    pub connection_id: Option<Uuid>,
    pub sending: bool,
    pub active_port: Option<String>,
    connection: Option<Arc<SerialConnection>>,
    decoder: SerialDecoder,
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
            connection_id: None,
            sending: false,
            active_port: None,
            connection: None,
            decoder: SerialDecoder::new(),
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
        on_rx: impl Fn() + Send + Sync + 'static,
        on_disconnect: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<()> {
        debug_assert!(!self.is_connected());
        self.reset_decoder();

        let pending = self.pending.clone();
        let conn = SerialConnection::open(
            device.clone(),
            settings,
            move |bytes| {
                let wake = pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(bytes);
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
        self.hex_view = SerialHexView::new();
    }

    /// Complete the last text character and close the current hexadecimal row.
    pub(super) fn finish_decoding(&mut self) -> String {
        self.hex_view = SerialHexView::new();
        self.decoder.finish()
    }

    /// Decode outside the producer lock and report any gap in the byte stream.
    pub(super) fn drain(&mut self, format: SerialFormat) -> (String, bool) {
        let mut batch =
            std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner));
        let lost = batch.received - batch.bytes.len();
        if lost > 0 {
            self.reset_decoder();
            self.total_rx_bytes = self.total_rx_bytes.saturating_add(lost);
        }
        (
            self.decode_received_bytes(batch.bytes.make_contiguous(), format),
            lost > 0,
        )
    }

    pub(super) fn decode_received_bytes(&mut self, bytes: &[u8], format: SerialFormat) -> String {
        self.total_rx_bytes = self.total_rx_bytes.saturating_add(bytes.len());
        match format {
            SerialFormat::Text => self.decoder.append(bytes),
            SerialFormat::Hex => self.hex_view.append(bytes),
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
    fn bursts_share_one_wakeup_and_gaps_break_partial_sequences() {
        let mut session = SerialMonitorSession::new();
        let push = |s: &SerialMonitorSession, bytes: &[u8]| s.pending.lock().unwrap().push(bytes);
        assert!(push(&session, b"abc\xe4"));
        assert_eq!(session.drain(SerialFormat::Text), ("abc".into(), false));
        assert!(push(&session, &[1, 2]));
        let mut tail = vec![b'x'; PendingRx::LIMIT];
        tail[..2].copy_from_slice(&[0xb8, 0xad]);
        assert!(!push(&session, &tail));
        let (text, gap) = session.drain(SerialFormat::Text);
        assert!(gap);
        assert_eq!(text, String::from_utf8_lossy(&tail));
        assert_eq!(session.total_rx_bytes, PendingRx::LIMIT + 6);
        assert!(push(&session, b"discard"));
        session.clear();
        assert!(push(&session, &[0xab]));
        assert_eq!(session.drain(SerialFormat::Hex), ("AB".into(), false));
        assert_eq!(session.total_rx_bytes, 1);
    }
}
