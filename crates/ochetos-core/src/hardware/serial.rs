use super::{DeviceDiscovery, SerialDevice};
use crate::command_runner::CancelToken;
use crate::error::{ErrorCode, OchetosError, Result};
use crate::l10n;
use crate::project::{Parity, SerialSettings};
use serial2::{CharSize, FlowControl, SerialPort, StopBits};
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Active serial connection with concurrent reading, single-writer 5s stall-checked send,
/// and deterministic handle-release barrier on close.
pub struct SerialConnection {
    pub device: SerialDevice,
    writer: Mutex<Option<Arc<SerialPort>>>,
    closed: Arc<AtomicBool>,
    reader_id: std::thread::ThreadId,
    reader_thread: Mutex<Option<JoinHandle<()>>>,
}

impl SerialConnection {
    /// Opens and configures `device` exclusively using `settings`.
    pub fn open(
        device: SerialDevice,
        settings: &SerialSettings,
        receive: impl Fn(&[u8]) + Send + Sync + 'static,
        disconnected: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::open_checked(device, settings, |_| Ok(()), receive, disconnected)
    }

    /// Checks the current inventory immediately before opening the selected port.
    /// A reconnect can reject newly ambiguous devices before changing port settings.
    pub fn open_checked(
        device: SerialDevice,
        settings: &SerialSettings,
        check: impl FnOnce(&[SerialDevice]) -> Result<()>,
        receive: impl Fn(&[u8]) + Send + Sync + 'static,
        disconnected: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<Self> {
        settings.validate()?;
        let devices = DeviceDiscovery::serial()?;
        check(&devices)?;
        if !devices.contains(&device) {
            return Err(OchetosError::coded(
                ErrorCode::DeviceNotFound,
                "core.hardware.serialDisconnected",
            ));
        }

        let port = SerialPort::open(&device.id, |mut cfg: serial2::Settings| {
            cfg.set_raw();
            cfg.set_char_size(CharSize::Bits8);
            cfg.set_flow_control(FlowControl::None);
            cfg.set_parity(match settings.parity {
                Parity::None => serial2::Parity::None,
                Parity::Even => serial2::Parity::Even,
                Parity::Odd => serial2::Parity::Odd,
            });
            cfg.set_stop_bits(if settings.stop_bits == 2 {
                StopBits::Two
            } else {
                StopBits::One
            });
            cfg.set_baud_rate(settings.baud)?;
            Ok(cfg)
        })
        .map_err(|e| map_serial_open_error(&e, &device))?;

        // Windows opens COM ports exclusively in SerialPort::open.
        #[cfg(target_os = "macos")]
        Self::configure_exclusive(&port, &device)?;
        Self::from_open_port(device, port, receive, disconnected)
    }

    pub(crate) fn from_open_port(
        device: SerialDevice,
        mut port: SerialPort,
        receive: impl Fn(&[u8]) + Send + Sync + 'static,
        disconnected: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<Self> {
        // Short read timeout allows the reader loop to observe `closed` cleanly on close().
        port.set_read_timeout(Duration::from_millis(80))
            .map_err(|e| map_serial_open_error(&e, &device))?;
        port.set_write_timeout(Duration::from_millis(250))?;

        let port = Arc::new(port);
        let closed = Arc::new(AtomicBool::new(false));

        let read_port = port.clone();
        let read_closed = closed.clone();
        let read_device = device.clone();
        let handle = std::thread::Builder::new()
            .name("ochetos-serial-rx".into())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                while !read_closed.load(Ordering::Acquire) {
                    match read_port.read(&mut buf) {
                        Ok(n) if n > 0 => receive(&buf[..n]),
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::TimedOut
                                    | ErrorKind::WouldBlock
                                    | ErrorKind::Interrupted
                            ) => {}
                        Ok(_) | Err(_) => {
                            if !read_closed.swap(true, Ordering::AcqRel) {
                                let msg = l10n::tr_args(
                                    "core.hardware.serialPortDisconnected",
                                    &[&read_device.label],
                                );
                                disconnected(&msg);
                            }
                            break;
                        }
                    }
                }
            })
            .map_err(|e| OchetosError::Io(e.to_string()))?;

        Ok(Self {
            device,
            writer: Mutex::new(Some(port)),
            closed,
            reader_id: handle.thread().id(),
            reader_thread: Mutex::new(Some(handle)),
        })
    }

    #[cfg(target_os = "macos")]
    fn configure_exclusive(port: &SerialPort, device: &SerialDevice) -> Result<()> {
        use std::os::unix::io::AsRawFd;
        const TIOCEXCL: libc::c_ulong = 0x2000_740d;
        // SAFETY: the borrowed descriptor stays open and TIOCEXCL takes no argument.
        let res = unsafe { libc::ioctl(port.as_raw_fd(), TIOCEXCL) };
        if res != 0 {
            let err = std::io::Error::last_os_error();
            return Err(map_serial_open_error(&err, device));
        }
        Ok(())
    }

    /// Writes `bytes` synchronously with a 5-second progress stall deadline.
    pub fn send(&self, bytes: &[u8]) -> Result<()> {
        self.send_cancellable(bytes, &CancelToken::new())
    }

    /// Writes one payload, checking for cancellation between driver writes.
    /// A cancelled transfer may have sent a prefix of the payload.
    pub fn send_cancellable(&self, bytes: &[u8], cancel: &CancelToken) -> Result<()> {
        cancel.check()?;
        let send_err =
            || OchetosError::tr_args("core.hardware.serialSendFailed", &[&self.device.label]);
        // Hold the only writer for the full payload. Close waits for this guard,
        // while competing sends fail immediately instead of interleaving bytes.
        let writer = self.writer.try_lock().map_err(|_| send_err())?;
        let port = writer.as_ref().ok_or_else(send_err)?;
        let mut offset = 0usize;
        let mut deadline = Instant::now() + Duration::from_secs(5);
        while offset < bytes.len() {
            cancel.check()?;
            if self.closed.load(Ordering::Acquire) {
                return Err(send_err());
            }
            match port.write(&bytes[offset..]) {
                Ok(n) if n > 0 => {
                    offset += n;
                    deadline = Instant::now() + Duration::from_secs(5);
                }
                Err(e)
                    if !matches!(
                        e.kind(),
                        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                    ) =>
                {
                    return Err(send_err());
                }
                Ok(_) | Err(_) => {
                    if Instant::now() >= deadline {
                        return Err(send_err());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        drop(writer);
        cancel.check()
    }

    /// Stops writes and waits for the reader to release the port. When called
    /// from a reader callback, the reader exits as soon as the callback returns.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        // A callback may initiate close while another thread is joining it.
        // Leave the handle available to external callers and serialize their joins.
        if self.reader_id != std::thread::current().id() {
            let mut reader = self
                .reader_thread
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(handle) = reader.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for SerialConnection {
    fn drop(&mut self) {
        self.close();
    }
}

fn map_serial_open_error(err: &std::io::Error, device: &SerialDevice) -> OchetosError {
    match err.kind() {
        ErrorKind::PermissionDenied | ErrorKind::ResourceBusy => OchetosError::coded_args(
            ErrorCode::PortBusy,
            "core.hardware.serialOpenFailed",
            &[&device.label],
        ),
        ErrorKind::NotFound => OchetosError::coded(
            ErrorCode::DeviceNotFound,
            "core.hardware.serialDisconnected",
        ),
        _ => OchetosError::tr_args(
            "core.hardware.serialConfigFailed",
            &[&device.label, &err.to_string()],
        ),
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::io::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    fn serial_pair() -> std::io::Result<(SerialDevice, SerialPort, UnixStream)> {
        let (stream_a, stream_b) = UnixStream::pair()?;
        stream_a.set_nonblocking(true)?;
        stream_b.set_read_timeout(Some(Duration::from_secs(2)))?;
        let port_a = SerialPort::from(OwnedFd::from(stream_a));

        let dev = SerialDevice {
            id: "/dev/cu.test".into(),
            label: "cu.test".into(),
            registry_id: 1,
            is_usb: true,
            product_name: None,
            usb_identity: None,
        };
        Ok((dev, port_a, stream_b))
    }

    #[test]
    fn reader_callback_can_close_before_external_handle_release() {
        let (dev, port, mut peer) = serial_pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let conn = Arc::new_cyclic(|weak: &std::sync::Weak<SerialConnection>| {
            let owner = weak.clone();
            SerialConnection::from_open_port(
                dev,
                port,
                move |_| {
                    owner.upgrade().unwrap().close();
                    tx.send(()).unwrap();
                },
                |_| {},
            )
            .unwrap()
        });
        peer.write_all(b"x").unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        conn.close();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn cancellation_interrupts_a_stalled_writer_without_interleaving_payloads() {
        let (dev, port, mut peer) = serial_pair().unwrap();
        let conn = SerialConnection::from_open_port(dev, port, |_| {}, |_| {}).unwrap();
        let cancel = CancelToken::new();
        let payload = vec![0x5a; 4 * 1024 * 1024];
        std::thread::scope(|scope| {
            let transfer = scope.spawn(|| conn.send_cancellable(&payload, &cancel));
            let mut byte = [0];
            peer.read_exact(&mut byte).unwrap();
            assert_eq!(byte, [0x5a]);
            assert!(conn.send(b"concurrent").is_err());
            cancel.cancel();
            assert_eq!(transfer.join().unwrap(), Err(OchetosError::Cancelled));
        });
        conn.close();
        let mut rest = Vec::new();
        peer.read_to_end(&mut rest).unwrap();
        assert!(rest.len() + 1 < payload.len());
        assert!(rest.iter().all(|&byte| byte == 0x5a));
    }

    #[test]
    fn full_duplex_pty_roundtrip_and_post_close_send_rejection() {
        let (dev, port_a, mut stream_b) = serial_pair().unwrap();
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let conn = SerialConnection::from_open_port(
            dev,
            port_a,
            move |bytes| {
                let _ = tx.send(bytes.to_vec());
            },
            |_| {},
        )
        .unwrap();

        let cancel = CancelToken::new();
        cancel.cancel();
        assert_eq!(
            conn.send_cancellable(b"discard", &cancel),
            Err(OchetosError::Cancelled)
        );
        conn.send(b"PING").unwrap();
        let mut read_buf = [0u8; 16];
        let n = stream_b.read(&mut read_buf).unwrap();
        assert_eq!(&read_buf[..n], b"PING");

        stream_b.write_all(b"PONG").unwrap();
        let received = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(received, b"PONG");

        conn.close();
        assert_eq!(stream_b.read(&mut read_buf).unwrap(), 0);
        assert!(conn.send(b"AFTER").is_err());
    }
}
