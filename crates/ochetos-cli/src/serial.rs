use crate::args::{
    FlashMethodArg, GlobalArgs, LineEndingArg, MonitorAfterFlashArgs, SerialAction,
    SerialConfigArgs, SerialPortArgs, SerialSendPayloadArgs, TargetArgs,
};
use crate::commands::{ensure_tools, flash_options, inst_cube};
use crate::output::{
    CommandFailure, OutputMode, check_stdout, emit_event, insert_opt, serial_device_json,
};
use crate::target::resolve_flash_connection;
use ochetos_core::cli_support::read_line_cancellable;
use ochetos_core::command_runner::{CancelToken, ToolLog};
use ochetos_core::cube_cli::ChipConnection;
use ochetos_core::error::{ErrorCode, OchetosError, Result};
use ochetos_core::hardware::{DeviceDiscovery, SerialConnection, SerialDecoder, SerialDevice};
use ochetos_core::l10n;
use ochetos_core::project::{FlashMethod, ProjectConfiguration, SerialSettings};
use ochetos_core::serial_traffic::{SerialCommand, SerialFormat, SerialHexView};
use ochetos_core::stm32_workflow::{
    STM32Workflow, WorkflowAction, WorkflowContext, WorkflowEvent, WorkflowInteraction,
};
use regex::Regex;
use serde_json::{Value, json};
use std::io::{IsTerminal, Read, Write};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const DEFAULT_JSON_OUTPUT_BYTES: usize = 64 * 1024;
const RX_COALESCE_BYTES: usize = 1024;
// Each driver read holds at most 4096 bytes. Bound the backlog during flashing
// and when a slow stdout consumer stalls the monitor.
const MONITOR_QUEUE_CAPACITY: usize = 4096;

const RX_COALESCE_TIME: Duration = Duration::from_millis(50);

enum MonitorEvent {
    Input(Result<Option<String>>),
    Bytes(Vec<u8>),
    Disconnected(String),
}

#[derive(Clone)]
struct MonitorSender {
    tx: mpsc::SyncSender<MonitorEvent>,
    overflow: Arc<AtomicBool>,
}

impl MonitorSender {
    // Never block the driver callback. Closing the port joins the reader thread.
    fn publish(&self, event: MonitorEvent) {
        if matches!(self.tx.try_send(event), Err(mpsc::TrySendError::Full(_))) {
            self.overflow.store(true, Ordering::Relaxed);
        }
    }
}

struct OpenSerial {
    conn: SerialConnection,
    events: MonitorSender,
    rx: mpsc::Receiver<MonitorEvent>,
}

impl OpenSerial {
    fn open(device: SerialDevice, settings: &SerialSettings) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel(MONITOR_QUEUE_CAPACITY);
        let events = MonitorSender {
            tx,
            overflow: Arc::default(),
        };
        let data = events.clone();
        let disconnect = events.clone();
        let conn = SerialConnection::open(
            device,
            settings,
            move |chunk| data.publish(MonitorEvent::Bytes(chunk.to_vec())),
            move |msg| disconnect.publish(MonitorEvent::Disconnected(msg.to_string())),
        )?;
        Ok(Self { conn, events, rx })
    }
}

/// Prepared post-flash serial monitor handle (opened early on SWD to avoid missing boot logs).
pub struct PendingSerialMonitor {
    device: SerialDevice,
    settings: SerialSettings,
    stop: StopSpec,
    open: Option<OpenSerial>,
}

impl MonitorAfterFlashArgs {
    /// Validate monitoring settings before building or accessing a device.
    pub fn settings(&self) -> Result<SerialSettings> {
        let mut settings = SerialSettings::default();
        if let Some(baud) = self.baud {
            settings.baud = baud;
            settings.validate()?;
        }
        Ok(settings)
    }
}

impl PendingSerialMonitor {
    /// Reserve the port only after target confirmation. SWD can capture early boot output.
    pub fn prepare(
        args: MonitorAfterFlashArgs,
        settings: SerialSettings,
        open_before_flash: bool,
    ) -> std::result::Result<Option<Self>, CommandFailure> {
        if args.duration.is_none() && args.until.is_none() {
            return Ok(None);
        }
        let port_args = SerialPortArgs {
            port: args.port,
            usb_sn: None,
        };
        let device = resolve_serial_port(&port_args)?;
        let stop = StopSpec {
            duration: args.duration,
            lines: None,
            bytes: None,
            until: args.until,
            until_regex: None,
        };
        let open = if open_before_flash {
            Some(OpenSerial::open(device.clone(), &settings)?)
        } else {
            None
        };
        Ok(Some(Self {
            device,
            settings,
            stop,
            open,
        }))
    }

    /// Capture serial output after a verified flash, reopening a shared UART if needed.
    pub fn finish(
        self,
        mode: OutputMode,
        cancel: &CancelToken,
    ) -> std::result::Result<Value, CommandFailure> {
        cancel.check()?;
        check_stdout()?;
        let open = match self.open {
            Some(already) => already,
            None => OpenSerial::open(self.device, &self.settings)?,
        };
        monitor_open(
            open,
            SerialFormat::Text,
            false,
            None,
            &self.stop,
            false,
            DEFAULT_JSON_OUTPUT_BYTES,
            mode,
            cancel,
        )
        .map_err(CommandFailure::from_error)
    }
}

struct ResetInteraction {
    connection: ChipConnection,
}

impl WorkflowInteraction for ResetInteraction {
    fn select_flash_connection(&self, _method: FlashMethod) -> Result<(ChipConnection, usize)> {
        Ok((self.connection.clone(), 1))
    }

    fn check_tools(&self, _build: bool, _programmer: bool, _cancel: &CancelToken) -> Result<()> {
        Ok(())
    }

    fn receive(&self, _event: WorkflowEvent) {}
}

#[derive(Default)]
struct StopSpec {
    duration: Option<Duration>,
    lines: Option<NonZeroUsize>,
    bytes: Option<NonZeroUsize>,
    until: Option<String>,
    until_regex: Option<Regex>,
}

#[derive(Default)]
struct MatchWindow {
    text: String,
    // After eviction, one preceding character supplies context for regex boundaries.
    start: usize,
}

impl StopSpec {
    const fn has_any(&self) -> bool {
        self.duration.is_some()
            || self.lines.is_some()
            || self.bytes.is_some()
            || self.until.is_some()
            || self.until_regex.is_some()
    }

    // A single driver read may contain both the last requested byte/line and the
    // start of the next message. Count, decode and search only the accepted prefix.
    fn accept<'a>(
        &self,
        data: &'a [u8],
        bytes: &mut usize,
        lines: &mut usize,
    ) -> (&'a [u8], Option<&'static str>) {
        let mut reason = None;
        let mut len = data.len();
        if let Some(limit) = self.bytes
            && let remaining = limit.get().saturating_sub(*bytes)
            && remaining <= len
        {
            len = remaining;
            reason = Some("bytes");
        }
        for (i, byte) in data[..len].iter().enumerate() {
            if *byte == b'\n' {
                *lines = lines.saturating_add(1);
                if self.lines.is_some_and(|limit| *lines >= limit.get()) {
                    len = i + 1;
                    reason = Some("lines");
                    break;
                }
            }
        }
        *bytes = bytes.saturating_add(len);
        (&data[..len], reason)
    }

    fn matches(&self, window: &mut MatchWindow, text: &str) -> bool {
        if text.is_empty() || !self.waits_for_match() {
            return false;
        }
        window.text.push_str(text);
        let buffer = &mut window.text;
        if let Some(needle) = &self.until {
            if buffer.contains(needle) {
                return true;
            }
            // Only a suffix shorter than the literal can straddle the next read.
            let keep = needle.len().saturating_sub(1);
            let cut = buffer.ceil_char_boundary(buffer.len().saturating_sub(keep));
            buffer.drain(..cut);
        } else if let Some(regex) = &self.until_regex {
            if regex.is_match_at(buffer, window.start) {
                return true;
            }
            if buffer.len() > 64 * 1024 {
                // Never let a sliding window invent a start of stream, line or word.
                let start = buffer.ceil_char_boundary(buffer.len() - 32 * 1024);
                let context = buffer.floor_char_boundary(start - 1);
                buffer.drain(..context);
                window.start = start - context;
            }
        }
        false
    }

    const fn waits_for_match(&self) -> bool {
        self.until.is_some() || self.until_regex.is_some()
    }
}

/// Run a serial command and preserve its name on errors.
pub fn run(
    action: SerialAction,
    global: &GlobalArgs,
    mode: OutputMode,
    cancel: &CancelToken,
) -> std::result::Result<(&'static str, Value), CommandFailure> {
    let quiet = global.quiet;
    match action {
        SerialAction::List => {
            let ports = DeviceDiscovery::serial()
                .map_err(|e| CommandFailure::from_error(e).with_command("serial.list"))?;
            if mode == OutputMode::Human {
                for p in &ports {
                    writeln!(std::io::stdout().lock(), "{}\t{}", p.id, p.label).map_err(|err| {
                        CommandFailure::from_error(err.into()).with_command("serial.list")
                    })?;
                }
            }
            let serial = ports.iter().map(serial_device_json).collect::<Vec<_>>();
            let mut data = serde_json::Map::new();
            if !serial.is_empty() {
                data.insert("serial".into(), Value::Array(serial));
            }
            Ok(("serial.list", Value::Object(data)))
        }
        SerialAction::Send {
            port,
            config,
            payload,
            line_ending,
        } => {
            let cmd = "serial.send";
            let res = (|| -> std::result::Result<Value, CommandFailure> {
                let settings = build_settings(&config)?;
                let bytes = encode_send_payload(&payload, line_ending)?;
                cancel.check()?;
                let device = resolve_serial_port(&port)?;
                let conn = SerialConnection::open(device, &settings, |_| {}, |_| {})?;
                cancel.check()?;
                conn.send_cancellable(&bytes, cancel)?;
                if mode == OutputMode::Human && !quiet {
                    let message = l10n::tr_args(
                        "cli.serialSent",
                        &[&bytes.len().to_string(), &conn.device.id],
                    );
                    writeln!(std::io::stdout().lock(), "{message}").map_err(OchetosError::from)?;
                }
                Ok(json!({"port": conn.device.id, "txBytes": bytes.len()}))
            })();
            res.map(|data| (cmd, data))
                .map_err(|failure| failure.with_command(cmd))
        }
        SerialAction::Monitor {
            port,
            config,
            format,
            timestamp,
            send,
            send_hex,
            send_file,
            line_ending,
            duration,
            lines,
            bytes,
            until,
            until_regex,
            max_bytes,
            reset,
            probe_sn,
            swd_mode,
            swd_freq_khz,
            interactive,
        } => {
            let cmd = "serial.monitor";
            let res = (|| -> std::result::Result<Value, CommandFailure> {
                let regex = until_regex
                    .as_deref()
                    .map(|pat| {
                        Regex::new(pat).map_err(|_| {
                            OchetosError::coded_args(
                                ErrorCode::InvalidArgs,
                                "cli.invalidRegex",
                                &[pat],
                            )
                        })
                    })
                    .transpose()?;
                let stop = StopSpec {
                    duration,
                    lines,
                    bytes,
                    until,
                    until_regex: regex,
                };
                if !interactive && !stop.has_any() {
                    return Err(OchetosError::coded(
                        ErrorCode::InvalidArgs,
                        "cli.missingMonitorStop",
                    )
                    .into());
                }
                if interactive && !std::io::stdin().is_terminal() {
                    return Err(OchetosError::coded(
                        ErrorCode::InvalidArgs,
                        "cli.interactiveRequiresTty",
                    )
                    .into());
                }

                let settings = build_settings(&config)?;
                let initial_tx = encode_optional_send(
                    send.as_deref(),
                    send_hex.as_deref(),
                    send_file.as_deref(),
                    line_ending,
                )?;
                let reset_plan = if reset {
                    let hw = TargetArgs {
                        method: Some(FlashMethodArg::Swd),
                        probe_sn,
                        swd_mode,
                        swd_freq_khz,
                        ..Default::default()
                    };
                    let opts = flash_options(&hw)?;
                    let cli = inst_cube(global)?;
                    ensure_tools(&cli, false, true, cancel)?;
                    let (conn, method) = resolve_flash_connection(&hw, Some(FlashMethod::Swd))?;
                    Some((cli, conn, method, opts))
                } else {
                    None
                };

                cancel.check()?;
                let device = resolve_serial_port(&port)?;
                cancel.check()?;
                let open = OpenSerial::open(device, &settings)?;

                if let Some((cli, connection, method, options)) = reset_plan {
                    let cfg = ProjectConfiguration {
                        flash: method,
                        flash_options: options,
                        ..Default::default()
                    };
                    let ctx = WorkflowContext {
                        project: None,
                        configuration: cfg,
                        cube: Some(cli),
                        confirmed_target: None,
                        target_connection: Some(connection.clone()),
                        configure_fresh: false,
                    };
                    let interaction = ResetInteraction { connection };
                    let log: ToolLog = Arc::new(move |chunk: &str| {
                        if mode == OutputMode::Human && !quiet {
                            crate::output::write_stderr(format_args!("{chunk}"));
                        }
                    });
                    STM32Workflow::new().execute(
                        WorkflowAction::ResetTarget,
                        &ctx,
                        &interaction,
                        cancel,
                        &log,
                    )?;
                }

                let max_json_bytes = max_bytes.map_or(DEFAULT_JSON_OUTPUT_BYTES, NonZeroUsize::get);
                monitor_open(
                    open,
                    format.to_core(),
                    timestamp,
                    initial_tx.as_deref(),
                    &stop,
                    interactive,
                    max_json_bytes,
                    mode,
                    cancel,
                )
                .map_err(CommandFailure::from_error)
            })();
            res.map(|data| (cmd, data))
                .map_err(|failure| failure.with_command(cmd))
        }
    }
}

fn output_prefix(text: &str, format: SerialFormat, remaining: usize) -> &str {
    if text.len() <= remaining {
        return text;
    }
    let cut = text.floor_char_boundary(remaining);
    let prefix = &text[..cut];
    if format == SerialFormat::Text {
        return prefix;
    }
    // SerialHexView emits ASCII byte pairs separated by spaces or line breaks.
    if prefix.ends_with(|c: char| c.is_ascii_hexdigit()) && text.as_bytes()[cut].is_ascii_hexdigit()
    {
        prefix[..cut - 1].trim_suffix(' ')
    } else {
        prefix.trim_suffix(' ')
    }
}

#[expect(clippy::too_many_arguments)]
fn monitor_open(
    open: OpenSerial,
    format: SerialFormat,
    timestamp: bool,
    initial_tx: Option<&[u8]>,
    stop: &StopSpec,
    interactive: bool,
    max_json_bytes: usize,
    mode: OutputMode,
    cancel: &CancelToken,
) -> Result<Value> {
    let OpenSerial {
        conn,
        events: MonitorSender { tx, overflow },
        rx,
    } = open;
    let start = Instant::now();
    let mut tx_bytes = 0usize;
    let mut send = |payload: &[u8]| -> Result<()> {
        cancel.check()?;
        check_stdout()?;
        conn.send_cancellable(payload, cancel)?;
        tx_bytes = tx_bytes.saturating_add(payload.len());
        if mode == OutputMode::Jsonl {
            let data = match format {
                SerialFormat::Text => String::from_utf8_lossy(payload).into_owned(),
                SerialFormat::Hex => SerialCommand::format_hex(payload),
            };
            emit_event(
                mode,
                "tx",
                json!({
                    "tsMs": start.elapsed().as_millis() as u64,
                    "data": data,
                    "bytes": payload.len(),
                }),
            );
        }
        Ok(())
    };

    if let Some(payload) = initial_tx {
        send(payload)?;
    }

    if interactive {
        // Only the monitor owns the port. A blocked stdin read cannot keep it
        // alive after a timeout, and input errors reach the terminal result.
        let tx_cancel = cancel.clone();
        std::thread::Builder::new()
            .name("ochetos-cli-stdin".into())
            .spawn(move || {
                while !tx_cancel.is_cancelled() {
                    let input = read_line_cancellable(&tx_cancel);
                    let finished = !matches!(input, Ok(Some(_)));
                    if tx.send(MonitorEvent::Input(input)).is_err() || finished {
                        break;
                    }
                }
            })?;
    } else {
        drop(tx);
    }

    let mut decoder = SerialDecoder::new();
    let mut hex_view = SerialHexView::new();
    let mut rx_bytes = 0usize;
    let mut rx_lines = 0usize;
    let mut matched_window = MatchWindow::default();
    let mut json_output = String::new();
    let mut json_truncated = false;
    let mut batch = RxBatch::default();
    let mut line_start = true;

    let mut display_rx = |text: &str, elapsed: Duration, batch: &mut RxBatch| -> Result<()> {
        match mode {
            OutputMode::Jsonl => {
                batch.push(text, elapsed);
                while let Some(event) = batch.take_ready(elapsed, format) {
                    emit_event(mode, "rx", event);
                }
            }
            OutputMode::Json if !json_truncated => {
                let remaining = max_json_bytes.saturating_sub(json_output.len());
                let prefix = output_prefix(text, format, remaining);
                json_output.push_str(prefix);
                json_truncated = prefix.len() < text.len();
            }
            OutputMode::Json => {}
            OutputMode::Human => {
                let mut out = std::io::stdout().lock();
                if timestamp {
                    write_timestamped(&mut out, &mut line_start, text, elapsed)?;
                } else {
                    out.write_all(text.as_bytes())?;
                }
                out.flush()?;
            }
        }
        Ok(())
    };

    let stop_reason = loop {
        let elapsed = start.elapsed();
        let wait = batch.wait(elapsed);
        if wait.is_zero() {
            batch.flush();
        }
        if cancel.is_cancelled() {
            break Err(OchetosError::Cancelled);
        }
        if let Err(err) = check_stdout() {
            break Err(err);
        }
        if overflow.load(Ordering::Relaxed) {
            break Err(OchetosError::coded(ErrorCode::Io, "cli.serialOverflow"));
        }
        if stop.duration.is_some_and(|limit| elapsed >= limit) {
            if stop.waits_for_match() {
                break Err(OchetosError::Timeout {
                    message: l10n::tr("cli.serialUntilTimeout"),
                    result: None,
                });
            }
            break Ok("duration");
        }

        let wait = stop
            .duration
            .map_or(wait, |limit| limit.saturating_sub(elapsed).min(wait));
        let chunk = match rx.recv_timeout(wait) {
            Ok(MonitorEvent::Bytes(chunk)) => chunk,
            Ok(MonitorEvent::Input(Ok(Some(line)))) => {
                batch.flush();
                if let Err(err) = send(line.as_bytes()) {
                    break Err(err);
                }
                continue;
            }
            Ok(MonitorEvent::Input(Ok(None))) => break cancel.check().map(|()| "closed"),
            Ok(MonitorEvent::Input(Err(err))) => break Err(err),
            Ok(MonitorEvent::Disconnected(msg)) => {
                break Err(OchetosError::coded_msg(ErrorCode::DeviceNotFound, msg));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(OchetosError::coded(
                    ErrorCode::DeviceNotFound,
                    "core.hardware.serialDisconnected",
                ));
            }
        };
        let (chunk, reason) = stop.accept(&chunk, &mut rx_bytes, &mut rx_lines);
        let mut text = if format == SerialFormat::Text || stop.waits_for_match() {
            decoder.append(chunk)
        } else {
            String::new()
        };
        if reason.is_some() {
            text.push_str(&decoder.finish());
        }
        let matched = stop.matches(&mut matched_window, &text);
        let display = match format {
            SerialFormat::Text => text,
            SerialFormat::Hex => hex_view.append(chunk),
        };
        if !display.is_empty() {
            display_rx(&display, start.elapsed(), &mut batch)?;
        }
        if matched {
            break Ok("matched");
        }
        if let Some(reason) = reason {
            break Ok(reason);
        }
    };

    // Preserve the original monitor error if writing the decoder tail also fails.
    let trailing = decoder.finish();
    let tail_result = if format == SerialFormat::Text && !trailing.is_empty() {
        display_rx(&trailing, start.elapsed(), &mut batch)
    } else {
        Ok(())
    };
    batch.flush();
    let stop_reason = stop_reason?;
    tail_result?;
    check_stdout()?;
    cancel.check()?;
    let mut payload = serde_json::Map::new();
    payload.insert("port".into(), json!(conn.device.id));
    payload.insert("rxBytes".into(), json!(rx_bytes));
    if tx_bytes > 0 {
        payload.insert("txBytes".into(), json!(tx_bytes));
    }
    payload.insert("lines".into(), json!(rx_lines));
    payload.insert("stopReason".into(), json!(stop_reason));
    if mode == OutputMode::Json {
        if !json_output.is_empty() {
            insert_opt(&mut payload, "output", Some(json!(json_output)));
        }
        if json_truncated {
            payload.insert("truncated".into(), json!(true));
        }
    }
    Ok(Value::Object(payload))
}

// Timestamp logical lines, even if a driver read carries several lines or
// splits a CRLF. The prefix belongs to the first fragment of each line.
fn write_timestamped(
    out: &mut impl Write,
    line_start: &mut bool,
    text: &str,
    elapsed: Duration,
) -> std::io::Result<()> {
    for part in text.split_inclusive('\n') {
        if *line_start {
            write!(out, "[{:>6}ms] ", elapsed.as_millis())?;
        }
        out.write_all(part.as_bytes())?;
        *line_start = part.ends_with('\n');
    }
    Ok(())
}

#[derive(Default)]
struct RxBatch {
    text: String,
    first: Duration,
}

impl RxBatch {
    const fn wait(&self, now: Duration) -> Duration {
        if self.text.is_empty() {
            RX_COALESCE_TIME
        } else {
            RX_COALESCE_TIME.saturating_sub(now.saturating_sub(self.first))
        }
    }

    fn push(&mut self, text: &str, now: Duration) {
        if self.text.is_empty() {
            self.first = now;
        }
        self.text.push_str(text);
    }

    fn take_ready(&mut self, now: Duration, format: SerialFormat) -> Option<Value> {
        let end = if self.text.len() >= RX_COALESCE_BYTES {
            // One read may expand to 12 KiB in HEX mode. Leave the remainder
            // for the next event, without splitting a character or byte pair.
            output_prefix(&self.text, format, RX_COALESCE_BYTES).len()
        } else if self.wait(now).is_zero() {
            self.text.len()
        } else {
            self.text.rfind('\n')? + 1
        };
        let event = json!({"tsMs": self.first.as_millis() as u64, "data": &self.text[..end]});
        self.text.drain(..end);
        self.first = now;
        Some(event)
    }

    fn flush(&mut self) {
        if !self.text.is_empty() {
            emit_event(
                OutputMode::Jsonl,
                "rx",
                json!({"tsMs": self.first.as_millis() as u64, "data": self.text}),
            );
            self.text.clear();
        }
    }
}

fn resolve_serial_port(args: &SerialPortArgs) -> std::result::Result<SerialDevice, CommandFailure> {
    let devices = DeviceDiscovery::serial()?;
    select_serial_from_list(args.port.as_deref(), args.usb_sn.as_deref(), &devices)
}

/// Resolve explicit port identifiers first and reject ambiguous automatic choices.
pub fn select_serial_from_list(
    port: Option<&str>,
    usb_sn: Option<&str>,
    devices: &[SerialDevice],
) -> std::result::Result<SerialDevice, CommandFailure> {
    let kind = l10n::tr("cli.kind.serial");
    let hint = "--port / --usb-sn";
    let ambiguous = |matches: &[&SerialDevice]| {
        CommandFailure::from_error(OchetosError::coded_args(
            ErrorCode::DeviceAmbiguous,
            "cli.deviceAmbiguous",
            &[&kind, hint],
        ))
        .with_data(json!({
            "candidates": matches
                .iter()
                .map(|d| serial_device_json(d))
                .collect::<Vec<_>>()
        }))
    };
    if port.is_some() || usb_sn.is_some() {
        let matched: Vec<_> = devices
            .iter()
            .filter(|d| {
                port.is_none_or(|id| {
                    if cfg!(target_os = "windows") {
                        d.id.eq_ignore_ascii_case(id)
                    } else {
                        d.id == id
                    }
                }) && usb_sn.is_none_or(|sn| {
                    d.usb_identity
                        .as_ref()
                        .is_some_and(|u| u.serial_number == sn)
                })
            })
            .collect();
        return match matched.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(CommandFailure::from_error(OchetosError::coded_args(
                ErrorCode::DeviceNotFound,
                "cli.deviceNotFound",
                &[&kind],
            ))),
            many => Err(ambiguous(many)),
        };
    }
    let usb: Vec<&SerialDevice> = devices.iter().filter(|d| d.is_usb).collect();
    match (usb.as_slice(), devices) {
        ([one], _) => Ok((*one).clone()),
        ([], [one]) => Ok(one.clone()),
        ([], []) => Err(CommandFailure::from_error(OchetosError::coded_args(
            ErrorCode::DeviceNotFound,
            "cli.deviceNotFound",
            &[&kind],
        ))),
        (many, _) if many.len() > 1 => Err(ambiguous(many)),
        (_, all) => {
            let refs: Vec<&SerialDevice> = all.iter().collect();
            Err(ambiguous(&refs))
        }
    }
}

fn build_settings(args: &SerialConfigArgs) -> Result<SerialSettings> {
    let settings = SerialSettings {
        baud: args.baud,
        parity: args.parity.to_core(),
        stop_bits: args.stop_bits,
    };
    settings.validate()?;
    Ok(settings)
}

fn encode_send_payload(
    payload: &SerialSendPayloadArgs,
    line_ending: LineEndingArg,
) -> Result<Vec<u8>> {
    encode_optional_send(
        payload.text.as_deref(),
        payload.hex.as_deref(),
        payload.file.as_deref(),
        line_ending,
    )?
    .ok_or_else(|| OchetosError::coded(ErrorCode::InvalidArgs, "core.serial.invalidPayloadSize"))
}

fn encode_optional_send(
    text: Option<&str>,
    hex: Option<&str>,
    file: Option<&Path>,
    line_ending: LineEndingArg,
) -> Result<Option<Vec<u8>>> {
    if let Some(t) = text {
        let cmd = SerialCommand {
            input: t.to_string(),
            format: SerialFormat::Text,
            line_ending: line_ending.to_core(),
        };
        return cmd.payload().map(Some);
    }
    if let Some(h) = hex {
        let cmd = SerialCommand {
            input: h.to_string(),
            format: SerialFormat::Hex,
            line_ending: line_ending.to_core(),
        };
        return cmd.payload().map(Some);
    }
    if let Some(path) = file {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(SerialCommand::MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        bytes.extend_from_slice(line_ending.to_core().bytes());
        if !(1..=SerialCommand::MAX_BYTES).contains(&bytes.len()) {
            return Err(OchetosError::coded(
                ErrorCode::InvalidArgs,
                "core.serial.invalidPayloadSize",
            ));
        }
        return Ok(Some(bytes));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_queue_preserves_the_first_chunk_and_reports_loss_after_drain() {
        let (tx, rx) = mpsc::sync_channel(1);
        let sender = MonitorSender {
            tx,
            overflow: Arc::default(),
        };
        let driver = sender.clone();
        driver.publish(MonitorEvent::Bytes(vec![1]));
        assert!(!sender.overflow.load(Ordering::Relaxed));
        driver.publish(MonitorEvent::Bytes(vec![2]));
        assert!(matches!(rx.try_recv(), Ok(MonitorEvent::Bytes(data)) if data == [1]));
        driver.publish(MonitorEvent::Bytes(vec![3]));
        assert!(sender.overflow.load(Ordering::Relaxed));
    }

    #[test]
    fn timestamps_follow_lines_across_fragmented_and_combined_reads() {
        let mut output = Vec::new();
        let mut start = true;
        for (ms, text) in [(1, "boot"), (4, "ing\r"), (5, "\nready\n\nnext"), (7, "!")] {
            write_timestamped(&mut output, &mut start, text, Duration::from_millis(ms)).unwrap();
        }
        assert_eq!(
            output,
            b"[     1ms] booting\r\n[     5ms] ready\n[     5ms] \n[     5ms] next!"
        );
    }

    #[test]
    fn jsonl_limits_large_reads_without_losing_characters_or_hex_pairs() {
        for (format, text) in [
            (SerialFormat::Text, "串口🛠".repeat(410)),
            (
                SerialFormat::Hex,
                SerialHexView::new().append(&[0x5e; 4096]),
            ),
        ] {
            let mut batch = RxBatch::default();
            batch.push(&text, Duration::ZERO);
            let mut received = String::new();
            while let Some(event) = batch.take_ready(Duration::ZERO, format) {
                let data = event["data"].as_str().unwrap();
                assert!((1..=RX_COALESCE_BYTES).contains(&data.len()));
                if format == SerialFormat::Hex {
                    assert!(data.split_ascii_whitespace().all(|pair| pair == "5E"));
                }
                received.push_str(data);
            }
            assert!(batch.text.len() < RX_COALESCE_BYTES);
            received.push_str(&batch.text);
            assert_eq!(received, text);
        }
    }

    #[test]
    fn streaming_rx_has_a_deadline_and_timestamps_the_remaining_suffix() {
        let mut batch = RxBatch::default();
        let ms = Duration::from_millis;
        batch.push("a", ms(5));
        batch.push("b\n后", ms(25));
        assert_eq!(
            batch.take_ready(ms(25), SerialFormat::Text),
            Some(json!({"tsMs":5,"data":"ab\n"}))
        );
        batch.push("续", ms(74));
        assert_eq!(batch.wait(ms(74)), ms(1));
        assert_eq!(batch.take_ready(ms(74), SerialFormat::Text), None);
        assert_eq!(
            batch.take_ready(ms(75), SerialFormat::Text),
            Some(json!({"tsMs":25,"data":"后续"}))
        );
        assert_eq!(batch.wait(ms(80)), ms(50));
    }

    #[test]
    fn first_serial_limit_trims_the_read_and_excludes_later_matches() {
        let mut stop = StopSpec {
            bytes: NonZeroUsize::new(14),
            lines: NonZeroUsize::new(2),
            until: Some("later".into()),
            ..StopSpec::default()
        };
        let (mut bytes, mut lines) = (0, 0);
        let mut window = MatchWindow::default();
        let (first, reason) = stop.accept(b"one\r\nt", &mut bytes, &mut lines);
        assert_eq!(reason, None);
        assert!(!stop.matches(&mut window, str::from_utf8(first).unwrap()));
        let (last, reason) = stop.accept(b"wo\nlater\n", &mut bytes, &mut lines);
        assert_eq!((last, reason), (&b"wo\n"[..], Some("lines")));
        assert_eq!((bytes, lines), (9, 2));
        assert!(!stop.matches(&mut window, str::from_utf8(last).unwrap()));
        stop.lines = NonZeroUsize::new(4);
        let (last, reason) = stop.accept(b"1\n234\n5", &mut bytes, &mut lines);
        assert_eq!((last, reason), (&b"1\n234"[..], Some("bytes")));
        assert_eq!((bytes, lines), (14, 3));
    }

    #[test]
    fn evicting_regex_history_does_not_create_false_boundaries() {
        let chunk = format!("{}测READY{}", "x".repeat(33_000), "y".repeat(32 * 1024 - 5));
        for pattern in [r"\AREADY", r"(?m)^READY", r"\bREADY"] {
            let stop = StopSpec {
                until_regex: Some(Regex::new(pattern).unwrap()),
                ..StopSpec::default()
            };
            let mut window = MatchWindow::default();
            assert!(!stop.matches(&mut window, &chunk));
            assert!(!stop.matches(&mut window, "next"));
            assert_eq!(stop.matches(&mut window, "\nREADY"), pattern != r"\AREADY");
        }
        let stop = StopSpec {
            until_regex: Some(Regex::new(r"(?m)^READYy+done").unwrap()),
            ..StopSpec::default()
        };
        let mut window = MatchWindow::default();
        assert!(!stop.matches(&mut window, &chunk.replace('测', "\n")));
        assert!(stop.matches(&mut window, "done"));
    }

    #[test]
    fn json_limits_keep_codepoints_and_complete_hex_bytes_across_reads() {
        assert_eq!(output_prefix("a界b", SerialFormat::Text, 3), "a");
        let mut hex = SerialHexView::new();
        let head = hex.append(&[0xaa, 0x12]);
        let next = hex.append(&[0xf0, 0x00]);
        for (n, expected) in ["", "", "AA", "AA", "AA", "AA 12"].into_iter().enumerate() {
            assert_eq!(output_prefix(&head, SerialFormat::Hex, n), expected);
        }
        assert_eq!(output_prefix(&next, SerialFormat::Hex, 2), "");
        assert_eq!(output_prefix(&next, SerialFormat::Hex, 5), " F0");
        assert_eq!(output_prefix("FF\nBB", SerialFormat::Hex, 4), "FF\n");
    }

    #[test]
    fn serial_matches_across_unicode_reads_and_before_window_eviction() {
        let mut stop = StopSpec {
            until: Some("就绪".into()),
            ..StopSpec::default()
        };
        let mut window = MatchWindow::default();
        assert!(!stop.matches(&mut window, &format!("{}就", "测".repeat(25_000))));
        assert_eq!(window.text, "就");
        assert!(stop.matches(&mut window, "绪"));
        stop.until = None;
        stop.until_regex = Some(Regex::new("start.*finish").unwrap());
        window = MatchWindow::default();
        assert!(!stop.matches(&mut window, &format!("start{}", "x".repeat(65_530))));
        assert!(stop.matches(&mut window, "finish"));
    }
}
