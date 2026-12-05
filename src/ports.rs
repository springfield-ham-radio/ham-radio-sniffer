use std::io::{Read, Write};
use std::time::{Duration, Instant};

use serde::Serialize;
use serialport::{DataBits, FlowControl, Parity, SerialPort, SerialPortType, StopBits};

use crate::bridge::{BaudApplied, ModemControl, OpenedPort, PortEnds, PortReader, PortWriter};

/// Idle bound for reader threads: `TimedOut` after this long with no bytes.
///
/// On Unix, blocking `read` uses this timeout so `stop` can be noticed. On
/// Windows, `PollPending` returns `TimedOut` after this idle window without
/// calling blocking `ReadFile` on an empty queue.
pub const READ_POLL_TIMEOUT: Duration = Duration::from_millis(200);

/// Windows `SetCommTimeouts` write total (open handle and writer clone).
#[cfg(windows)]
pub const WINDOWS_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(1);

/// How an open port waits for inbound bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadStrategy {
  /// Issue blocking `read` with `READ_POLL_TIMEOUT` when idle.
  Blocking,
  /// Poll `bytes_to_read` and only read when data is waiting (Windows).
  PollPending,
}

impl ReadStrategy {
  pub fn platform_default() -> Self {
    if cfg!(windows) {
      Self::PollPending
    } else {
      Self::Blocking
    }
  }
}

/// Port surface used by [`read_when_pending`].
pub(crate) trait PendingReadPort {
  fn pending_byte_count(&mut self) -> std::io::Result<u32>;
  fn read_available(&mut self, buf: &mut [u8]) -> std::io::Result<usize>;
}

struct SerialPortAdapter<'a>(&'a mut dyn SerialPort);

impl PendingReadPort for SerialPortAdapter<'_> {
  fn pending_byte_count(&mut self) -> std::io::Result<u32> {
    self
      .0
      .bytes_to_read()
      .map_err(|error| std::io::Error::other(error.to_string()))
  }

  fn read_available(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
    self.0.read(buf)
  }
}

/// Poll until bytes arrive or idle timeout; avoids blocking reads on an empty queue.
pub(crate) fn read_when_pending_on<P: PendingReadPort>(
  port: &mut P,
  buf: &mut [u8],
  poll_interval: Duration,
  idle_timeout: Duration,
) -> std::io::Result<usize> {
  let deadline = Instant::now() + idle_timeout;
  loop {
    if Instant::now() >= deadline {
      return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "idle"));
    }

    match port.pending_byte_count() {
      Ok(0) => {
        std::thread::sleep(poll_interval);
      }
      Ok(pending) => {
        let limit = buf.len().min(pending as usize);
        return port.read_available(&mut buf[..limit]);
      }
      Err(error) => {
        return Err(std::io::Error::other(error.to_string()));
      }
    }
  }
}

/// Windows: avoid blocking `ReadFile` on an empty queue so peer writes are not stalled.
pub(crate) fn read_when_pending(
  port: &mut dyn SerialPort,
  buf: &mut [u8],
  poll_interval: Duration,
  idle_timeout: Duration,
) -> std::io::Result<usize> {
  read_when_pending_on(
    &mut SerialPortAdapter(port),
    buf,
    poll_interval,
    idle_timeout,
  )
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PortInfo {
  pub path: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub manufacturer: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub serial_number: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub product_id: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub vendor_id: Option<String>,
}

pub fn list_ports() -> Result<Vec<PortInfo>, String> {
  let ports = serialport::available_ports().map_err(|error| error.to_string())?;
  Ok(ports.into_iter().map(map_port).collect())
}

fn map_port(port: serialport::SerialPortInfo) -> PortInfo {
  let mut info = PortInfo {
    path: port.port_name,
    manufacturer: None,
    serial_number: None,
    product_id: None,
    vendor_id: None,
  };

  if let SerialPortType::UsbPort(usb) = port.port_type {
    info.manufacturer = usb.manufacturer.filter(|value| !value.is_empty());
    info.serial_number = usb.serial_number.filter(|value| !value.is_empty());
    info.product_id = Some(format!("{:04x}", usb.pid));
    info.vendor_id = Some(format!("{:04x}", usb.vid));
  }

  info
}

/// Baud passed to `serialport::new` when opening a POSIX pseudo-terminal.
///
/// On macOS, `IOSSIOSPEED` fails on PTYs when baud is non-zero. Session status
/// still records the requested `baudRate` for the real radio port.
pub(crate) fn open_baud_rate(path: &str, baud_rate: u32) -> u32 {
  if is_posix_pty_path(path) {
    0
  } else {
    baud_rate
  }
}

/// True for POSIX PTY device paths (socat slaves). Used for open baud and `read(0)` hangup.
pub fn is_virtual_serial_path(path: &str) -> bool {
  is_posix_pty_path(path)
}

pub(crate) fn is_posix_pty_path(path: &str) -> bool {
  #[cfg(not(unix))]
  {
    let _ = path;
    false
  }
  #[cfg(unix)]
  {
    let resolved =
      std::fs::canonicalize(path).unwrap_or_else(|_| std::path::Path::new(path).to_path_buf());
    let text = resolved.to_string_lossy();
    text.starts_with("/dev/pts/") || text.starts_with("/dev/ttys")
  }
}

#[derive(Debug)]
pub(crate) struct ModemApplyResult {
  pub warnings: Vec<String>,
  pub rts_modem_log: &'static str,
  pub dtr_modem_log: &'static str,
}

/// Whether to call the kernel ioctl for this line. POSIX PTYs skip false clears.
pub(crate) fn should_set_modem_line(path: &str, requested: bool) -> bool {
  requested || !is_posix_pty_path(path)
}

fn apply_one_modem_line(
  line_name: &str,
  requested: bool,
  apply: impl FnOnce(bool) -> Result<(), Box<dyn std::error::Error + Send + Sync>>,
  modem: ModemControl,
) -> Result<(&'static str, Vec<String>), String> {
  if !requested {
    match apply(false) {
      Ok(()) => return Ok(("off", Vec::new())),
      Err(error) => {
        let message = format!("{line_name} failed: {error}");
        return match modem {
          ModemControl::Required => Err(message),
          ModemControl::BestEffort => Ok(("warned", vec![message])),
        };
      }
    }
  }

  match apply(true) {
    Ok(()) => Ok(("applied", Vec::new())),
    Err(error) => {
      let message = format!("{line_name} failed: {error}");
      match modem {
        ModemControl::Required => Err(message),
        ModemControl::BestEffort => Ok(("warned", vec![message])),
      }
    }
  }
}

pub(crate) fn apply_modem_lines(
  path: &str,
  port: &mut dyn SerialPort,
  rts: bool,
  dtr: bool,
  modem: ModemControl,
) -> Result<ModemApplyResult, String> {
  let mut warnings = Vec::new();

  let (rts_log, rts_warnings) = if should_set_modem_line(path, rts) {
    apply_one_modem_line(
      "RTS",
      rts,
      |value| port.write_request_to_send(value).map_err(|e| e.into()),
      modem,
    )?
  } else {
    ("off", Vec::new())
  };
  warnings.extend(rts_warnings);

  let (dtr_log, dtr_warnings) = if should_set_modem_line(path, dtr) {
    apply_one_modem_line(
      "DTR",
      dtr,
      |value| port.write_data_terminal_ready(value).map_err(|e| e.into()),
      modem,
    )?
  } else {
    ("off", Vec::new())
  };
  warnings.extend(dtr_warnings);

  Ok(ModemApplyResult {
    warnings,
    rts_modem_log: rts_log,
    dtr_modem_log: dtr_log,
  })
}

pub fn format_modem_line(requested: bool, failed: bool) -> &'static str {
  if !requested {
    "off"
  } else if failed {
    "warned"
  } else {
    "applied"
  }
}

pub fn modem_warnings_failed_rts(warnings: &[String]) -> bool {
  warnings
    .iter()
    .any(|warning| warning.starts_with("RTS failed"))
}

pub fn modem_warnings_failed_dtr(warnings: &[String]) -> bool {
  warnings
    .iter()
    .any(|warning| warning.starts_with("DTR failed"))
}

pub struct SerialOpener;

impl crate::bridge::PortOpener for SerialOpener {
  fn open(
    &self,
    path: &str,
    baud_rate: u32,
    rts: bool,
    dtr: bool,
    modem: ModemControl,
  ) -> Result<OpenedPort, String> {
    open_serial(
      path,
      baud_rate,
      rts,
      dtr,
      modem,
      ReadStrategy::platform_default(),
    )
  }
}

pub(crate) fn open_serial(
  path: &str,
  baud_rate: u32,
  rts: bool,
  dtr: bool,
  modem: ModemControl,
  read_strategy: ReadStrategy,
) -> Result<OpenedPort, String> {
  let open_baud = open_baud_rate(path, baud_rate);
  #[cfg(windows)]
  let open_timeout = WINDOWS_WRITE_TIMEOUT;
  #[cfg(not(windows))]
  let open_timeout = READ_POLL_TIMEOUT;

  let mut port = serialport::new(path, open_baud)
    .data_bits(DataBits::Eight)
    .parity(Parity::None)
    .stop_bits(StopBits::One)
    .flow_control(FlowControl::None)
    .timeout(open_timeout)
    .open()
    .map_err(|error| error.to_string())?;

  let applied = apply_modem_lines(path, port.as_mut(), rts, dtr, modem)?;

  let mut writer = port.try_clone().map_err(|error| error.to_string())?;
  if !cfg!(windows) {
    writer
      .set_timeout(Duration::from_secs(2))
      .map_err(|error| error.to_string())?;
  }

  Ok(OpenedPort {
    ends: PortEnds {
      reader: Box::new(SerialReader {
        port,
        read_strategy,
      }),
      writer: Box::new(SerialWriter {
        port: writer,
        path: path.to_string(),
        rts,
        dtr,
      }),
    },
    warnings: applied.warnings,
    rts_modem_log: Some(applied.rts_modem_log),
    dtr_modem_log: Some(applied.dtr_modem_log),
  })
}

struct SerialReader {
  port: Box<dyn SerialPort>,
  read_strategy: ReadStrategy,
}

impl PortReader for SerialReader {
  fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
    match self.read_strategy {
      ReadStrategy::Blocking => self.port.read(buf),
      ReadStrategy::PollPending => {
        read_when_pending(self.port.as_mut(), buf, POLL_INTERVAL, READ_POLL_TIMEOUT)
      }
    }
  }
}

struct SerialWriter {
  port: Box<dyn SerialPort>,
  path: String,
  rts: bool,
  dtr: bool,
}

impl PortWriter for SerialWriter {
  fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
    self.port.write_all(buf)?;
    self.port.flush()
  }

  fn set_baud_rate(&mut self, baud: u32) -> Result<BaudApplied, String> {
    if is_posix_pty_path(&self.path) {
      return Ok(BaudApplied {
        applied: false,
        skipped: true,
        warnings: Vec::new(),
      });
    }

    self
      .port
      .set_baud_rate(baud)
      .map_err(|error| error.to_string())?;

    let applied = apply_modem_lines(
      &self.path,
      self.port.as_mut(),
      self.rts,
      self.dtr,
      ModemControl::BestEffort,
    )?;
    Ok(BaudApplied {
      applied: true,
      skipped: false,
      warnings: applied.warnings,
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  mod pending_read_unit {
    use super::{read_when_pending_on, PendingReadPort, POLL_INTERVAL, READ_POLL_TIMEOUT};
    use std::collections::VecDeque;
    use std::io::ErrorKind;
    use std::time::{Duration, Instant};

    struct ScriptPendingPort {
      pending_counts: VecDeque<u32>,
      payloads: VecDeque<Vec<u8>>,
      read_calls: usize,
    }

    impl PendingReadPort for ScriptPendingPort {
      fn pending_byte_count(&mut self) -> std::io::Result<u32> {
        Ok(self.pending_counts.pop_front().unwrap_or(0))
      }

      fn read_available(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.read_calls += 1;
        let chunk = self.payloads.pop_front().expect("payload");
        let count = buf.len().min(chunk.len());
        buf[..count].copy_from_slice(&chunk[..count]);
        Ok(count)
      }
    }

    #[test]
    fn read_when_pending_reads_after_poll_cycles() {
      let mut port = ScriptPendingPort {
        pending_counts: VecDeque::from([0, 0, 2]),
        payloads: VecDeque::from([vec![0x50, 0xbb]]),
        read_calls: 0,
      };
      let mut buf = [0_u8; 8];
      let count =
        read_when_pending_on(&mut port, &mut buf, POLL_INTERVAL, READ_POLL_TIMEOUT).expect("read");
      assert_eq!(count, 2);
      assert_eq!(buf[..2], [0x50, 0xbb]);
      assert_eq!(port.read_calls, 1);
    }

    #[test]
    fn read_when_pending_never_reads_more_than_pending_count() {
      let mut port = ScriptPendingPort {
        pending_counts: VecDeque::from([4]),
        payloads: VecDeque::from([vec![1, 2, 3, 4, 5, 6]]),
        read_calls: 0,
      };
      let mut buf = [0_u8; 8];
      let count =
        read_when_pending_on(&mut port, &mut buf, POLL_INTERVAL, READ_POLL_TIMEOUT).expect("read");
      assert_eq!(count, 4);
      assert_eq!(buf[..4], [1, 2, 3, 4]);
    }

    #[test]
    fn read_when_pending_idle_times_out_without_read_call() {
      let mut port = ScriptPendingPort {
        pending_counts: VecDeque::new(),
        payloads: VecDeque::new(),
        read_calls: 0,
      };
      let started = Instant::now();
      let result = read_when_pending_on(
        &mut port,
        &mut [0_u8; 4],
        POLL_INTERVAL,
        Duration::from_millis(40),
      );
      assert!(result.is_err());
      assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
      assert_eq!(port.read_calls, 0);
      assert!(started.elapsed() >= Duration::from_millis(35));
    }
  }

  #[test]
  fn read_strategy_platform_default_matches_os() {
    let strategy = ReadStrategy::platform_default();
    if cfg!(windows) {
      assert_eq!(strategy, ReadStrategy::PollPending);
    } else {
      assert_eq!(strategy, ReadStrategy::Blocking);
    }
  }

  #[test]
  fn formats_usb_ids_as_four_hex_digits() {
    assert_eq!(format!("{:04x}", 0x0403u16), "0403");
    assert_eq!(format!("{:04x}", 0x6001u16), "6001");
  }

  #[cfg(unix)]
  mod unix {
    use super::super::{
      apply_modem_lines, open_serial, ReadStrategy, SerialOpener, READ_POLL_TIMEOUT,
    };
    use crate::bridge::{ModemControl, PortOpener};
    use crate::ports::should_set_modem_line;
    use serialport::SerialPort;

    #[test]
    fn should_set_modem_line_only_skips_false_on_posix_pty_paths() {
      assert!(should_set_modem_line("/dev/ttyUSB0", false));
      assert!(should_set_modem_line("/dev/ttyUSB0", true));
      assert!(!should_set_modem_line("/dev/pts/7", false));
      assert!(should_set_modem_line("/dev/pts/7", true));
    }
    use std::io::ErrorKind;
    use std::os::unix::io::AsRawFd;
    use std::time::{Duration, Instant};

    #[test]
    fn apply_modem_required_fails_on_pty() {
      let (_master, mut slave) = serialport::TTYPort::pair().expect("pty pair");
      let path = slave.name().expect("pty path");
      let error =
        apply_modem_lines(&path, &mut slave, true, true, ModemControl::Required).unwrap_err();
      assert!(error.starts_with("RTS failed:"));
    }

    #[test]
    fn apply_modem_best_effort_collects_both_lines_on_pty() {
      let (_master, mut slave) = serialport::TTYPort::pair().expect("pty pair");
      let path = slave.name().expect("pty path");
      let applied =
        apply_modem_lines(&path, &mut slave, true, true, ModemControl::BestEffort).unwrap();
      assert_eq!(applied.warnings.len(), 2);
      assert!(applied.warnings[0].starts_with("RTS failed:"));
      assert!(applied.warnings[1].starts_with("DTR failed:"));
    }

    #[test]
    fn posix_pty_skips_false_modem_ioctls() {
      let (_master, mut slave) = serialport::TTYPort::pair().expect("pty pair");
      let path = slave.name().expect("pty path");
      assert!(!should_set_modem_line(&path, false));
      let applied =
        apply_modem_lines(&path, &mut slave, false, false, ModemControl::Required).unwrap();
      assert!(applied.warnings.is_empty());
      assert_eq!(applied.rts_modem_log, "off");
      assert_eq!(applied.dtr_modem_log, "off");
    }

    #[test]
    fn non_posix_path_name_attempts_false_rts_ioctl() {
      let (_master, mut slave) = serialport::TTYPort::pair().expect("pty pair");
      assert!(should_set_modem_line("/dev/ttyUSB0", false));
      match apply_modem_lines(
        "/dev/ttyUSB0",
        &mut slave,
        false,
        false,
        ModemControl::Required,
      ) {
        Ok(applied) => {
          assert_eq!(applied.rts_modem_log, "off");
          assert_eq!(applied.dtr_modem_log, "off");
        }
        Err(error) => {
          assert!(
            error.starts_with("RTS failed:") || error.starts_with("DTR failed:"),
            "expected modem ioctl attempt, got {error}"
          );
        }
      }
    }

    fn set_nonblocking(fd: i32) {
      unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        assert!(flags >= 0, "fcntl F_GETFL failed");
        let status = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        assert_eq!(status, 0, "fcntl F_SETFL O_NONBLOCK failed");
      }
    }

    #[test]
    fn opens_pty_with_modem_warnings() {
      let (master, slave) = serialport::TTYPort::pair().expect("pty pair");
      let path = slave.name().expect("slave path");
      drop(slave);

      let opener = SerialOpener;
      let opened = opener
        .open(&path, 9600, true, true, ModemControl::BestEffort)
        .expect("open pty");
      assert!(!opened.warnings.is_empty());
      drop(opened);
      drop(master);
    }

    fn write_byte_with_deadline(fd: i32, byte: u8, deadline: Instant) {
      set_nonblocking(fd);
      let buf = [byte];
      loop {
        if Instant::now() >= deadline {
          panic!("timeout writing byte to pty");
        }
        let nbytes = unsafe { libc::write(fd, buf.as_ptr().cast(), 1) };
        if nbytes < 0 {
          let error = std::io::Error::last_os_error();
          if error.kind() == ErrorKind::WouldBlock || error.kind() == ErrorKind::Interrupted {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let poll_ms = remaining.as_millis().min(50) as libc::c_int;
            let mut pfd = libc::pollfd {
              fd,
              events: libc::POLLOUT,
              revents: 0,
            };
            let _ = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
            continue;
          }
          panic!("write failed: {error}");
        }
        if nbytes == 1 {
          return;
        }
      }
    }

    fn pty_bytes_written_on_opened_port_are_readable_on_master_body() {
      use std::sync::mpsc::{sync_channel, RecvTimeoutError};

      let (master, slave) = serialport::TTYPort::pair().expect("pty pair");
      let path = slave.name().expect("slave path");
      drop(slave);

      let opener = SerialOpener;
      let opened = opener
        .open(&path, 9600, false, false, ModemControl::Required)
        .expect("open pty");

      let deadline = Instant::now() + Duration::from_secs(2);
      write_byte_with_deadline(master.as_raw_fd(), b'Z', deadline);

      let mut reader = opened.ends.reader;
      let (read_tx, read_rx) = sync_channel(1);
      std::thread::spawn(move || {
        let mut buf = [0_u8; 1];
        let result = reader.read(&mut buf);
        let _ = read_tx.send((result, buf));
      });

      let wait = deadline.saturating_duration_since(Instant::now());
      match read_rx.recv_timeout(wait) {
        Ok((Ok(1), buf)) => assert_eq!(buf[0], b'Z'),
        Ok((Ok(n), _)) => panic!("unexpected read size {n}"),
        Ok((Err(error), _)) => panic!("read on opened slave failed: {error}"),
        Err(RecvTimeoutError::Timeout) => panic!("timeout waiting for byte on opened slave"),
        Err(RecvTimeoutError::Disconnected) => panic!("opened-slave read thread exited early"),
      }
    }

    #[test]
    fn poll_pending_reads_byte_on_pty() {
      let (master, slave) = serialport::TTYPort::pair().expect("pty pair");
      let path = slave.name().expect("slave path");
      drop(slave);

      let opened = open_serial(
        &path,
        9600,
        false,
        false,
        crate::bridge::ModemControl::Required,
        ReadStrategy::PollPending,
      )
      .expect("open pty");

      write_byte_with_deadline(
        master.as_raw_fd(),
        b'Q',
        Instant::now() + Duration::from_secs(2),
      );

      let mut reader = opened.ends.reader;
      let mut buf = [0_u8; 1];
      let count = reader.read(&mut buf).expect("poll pending read");
      assert_eq!(count, 1);
      assert_eq!(buf[0], b'Q');
    }

    #[test]
    fn serial_writer_set_baud_skips_posix_pty() {
      let (_master, slave) = serialport::TTYPort::pair().expect("pty pair");
      let path = slave.name().expect("pty path");
      drop(slave);

      let mut opened = open_serial(
        &path,
        9600,
        false,
        false,
        ModemControl::Required,
        ReadStrategy::Blocking,
      )
      .expect("open pty");

      let applied = opened.ends.writer.set_baud_rate(19_200).expect("set baud");
      assert!(!applied.applied);
      assert!(applied.skipped);
      assert!(applied.warnings.is_empty());
    }

    #[test]
    fn poll_pending_times_out_without_blocking_read() {
      let (_master, slave) = serialport::TTYPort::pair().expect("pty pair");
      let path = slave.name().expect("slave path");
      drop(slave);

      let opened = open_serial(
        &path,
        9600,
        false,
        false,
        crate::bridge::ModemControl::Required,
        ReadStrategy::PollPending,
      )
      .expect("open pty");

      let mut reader = opened.ends.reader;
      let started = Instant::now();
      let result = reader.read(&mut [0_u8; 8]);
      assert!(result.is_err());
      assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
      assert!(started.elapsed() < READ_POLL_TIMEOUT + Duration::from_millis(150));
    }

    #[test]
    fn two_pty_pairs_forward_round_trip() {
      use crate::bridge::{BridgeConfig, BridgeEvent, RunningBridge};
      use crate::logging::Logger;
      use std::io::Read;
      use std::sync::Arc;
      use std::thread;

      let (comp_master, comp_slave) = serialport::TTYPort::pair().expect("computer pair");
      let (mut radio_master, radio_slave) = serialport::TTYPort::pair().expect("radio pair");
      let computer_path = comp_slave.name().expect("computer slave");
      let radio_path = radio_slave.name().expect("radio slave");
      drop(comp_slave);
      drop(radio_slave);

      let computer = open_serial(
        &computer_path,
        9600,
        false,
        false,
        ModemControl::Required,
        ReadStrategy::PollPending,
      )
      .expect("open computer pty");
      let radio = open_serial(
        &radio_path,
        9600,
        false,
        false,
        ModemControl::Required,
        ReadStrategy::PollPending,
      )
      .expect("open radio pty");

      let config = BridgeConfig {
        computer_port: computer_path,
        radio_port: radio_path,
        baud_rate: 9600,
        log_file: "pty-round-trip.json".into(),
        rts: true,
        dtr: true,
        best_effort_modem: false,
        hangup_on_zero_read_computer: true,
        hangup_on_zero_read_radio: true,
        packet_idle: Duration::from_millis(15),
      };

      let mut bridge = RunningBridge::spawn(
        &config,
        Some(computer.ends),
        Some(radio.ends),
        Logger::quiet(),
        Arc::new(|_event: BridgeEvent| {}),
      );

      write_byte_with_deadline(
        comp_master.as_raw_fd(),
        b'X',
        Instant::now() + Duration::from_secs(2),
      );

      let deadline = Instant::now() + Duration::from_secs(2);
      let mut received = None;
      while Instant::now() < deadline {
        let mut buf = [0_u8; 1];
        match radio_master.read(&mut buf) {
          Ok(1) => {
            received = Some(buf[0]);
            break;
          }
          Ok(_) | Err(_) => {
            thread::sleep(Duration::from_millis(5));
          }
        }
      }
      assert_eq!(received, Some(b'X'));
      bridge.stop();
      let _ = std::fs::remove_file("pty-round-trip.json");
    }

    #[test]
    fn pty_bytes_written_on_opened_port_are_readable_on_master() {
      use std::panic::{catch_unwind, AssertUnwindSafe};
      use std::sync::mpsc::{sync_channel, RecvTimeoutError};

      let (done_tx, done_rx) = sync_channel(1);
      std::thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| {
          pty_bytes_written_on_opened_port_are_readable_on_master_body();
        }));
        let _ = done_tx.send(result);
      });

      match done_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => {}
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(RecvTimeoutError::Timeout) => panic!("pty loopback test hung after 5s"),
        Err(RecvTimeoutError::Disconnected) => panic!("pty loopback test thread exited early"),
      }
    }
  }

  #[cfg(windows)]
  mod windows {
    use super::*;

    /// Set `SNIFFER_TEST_COM_PAIR` to `COM3,COM4` (VSPD/com0com) for manual validation.
    #[test]
    #[ignore = "requires paired COM ports (VSPD/com0com)"]
    fn hardware_com_pair_round_trip() {
      use crate::bridge::{BridgeConfig, BridgeEvent, RunningBridge};
      use crate::logging::Logger;
      use std::io::{Read, Write};
      use std::sync::Arc;
      use std::time::{Duration, Instant};

      let raw =
        std::env::var("SNIFFER_TEST_COM_PAIR").expect("set SNIFFER_TEST_COM_PAIR=COM3,COM4 to run");
      let mut parts = raw.split(',');
      let computer_path = parts.next().expect("computer com").to_string();
      let radio_path = parts.next().expect("radio com").to_string();

      let computer = open_serial(
        &computer_path,
        9600,
        false,
        false,
        crate::bridge::ModemControl::Required,
        ReadStrategy::PollPending,
      )
      .expect("open computer com");
      let radio = open_serial(
        &radio_path,
        9600,
        false,
        false,
        crate::bridge::ModemControl::Required,
        ReadStrategy::PollPending,
      )
      .expect("open radio com");

      let config = BridgeConfig {
        computer_port: computer_path.clone(),
        radio_port: radio_path.clone(),
        baud_rate: 9600,
        log_file: "hardware-round-trip.json".into(),
        rts: true,
        dtr: true,
        best_effort_modem: false,
        hangup_on_zero_read_computer: false,
        hangup_on_zero_read_radio: false,
        packet_idle: Duration::from_millis(15),
      };

      let mut bridge = RunningBridge::spawn(
        &config,
        Some(computer.ends),
        Some(radio.ends),
        Logger::quiet(),
        Arc::new(|_event: BridgeEvent| {}),
      );

      let mut injector = serialport::new(&computer_path, 9600)
        .timeout(Duration::from_millis(100))
        .open()
        .expect("injector com");
      let started = Instant::now();
      injector.write_all(&[b'Z']).expect("inject byte");
      injector.flush().expect("flush injector");

      let mut receiver = serialport::new(&radio_path, 9600)
        .timeout(Duration::from_millis(100))
        .open()
        .expect("receiver com");
      let mut buf = [0_u8; 1];
      let count = receiver.read(&mut buf).expect("read forwarded byte");
      assert_eq!(count, 1);
      assert_eq!(buf[0], b'Z');
      assert!(
        started.elapsed() < Duration::from_millis(250),
        "hardware round trip took {:?}",
        started.elapsed()
      );

      bridge.stop();
      let _ = std::fs::remove_file("hardware-round-trip.json");
    }
  }
}
