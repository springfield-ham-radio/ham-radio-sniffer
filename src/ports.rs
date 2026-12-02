use std::io::{self, Read, Write};
use std::time::Duration;

use serde::Serialize;
use serialport::{DataBits, FlowControl, Parity, SerialPort, SerialPortType, StopBits};

use crate::bridge::{ModemControl, OpenedPort, PortEnds, PortReader, PortWriter};

/// How long `read` may block while idle so `stop` can be noticed.
///
/// `serialport` waits in `poll` and calls `read` on that wake-up. A byte the
/// kernel already has is returned then. This timeout is only the idle bound;
/// it is not what delivers the next byte.
pub const READ_POLL_TIMEOUT: Duration = Duration::from_millis(200);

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

pub(crate) fn apply_modem_lines(
  port: &mut dyn SerialPort,
  rts: bool,
  dtr: bool,
  modem: ModemControl,
) -> Result<Vec<String>, String> {
  let mut warnings = Vec::new();

  if rts {
    if let Err(error) = port.write_request_to_send(true) {
      let message = format!("RTS failed: {error}");
      match modem {
        ModemControl::Required => return Err(message),
        ModemControl::BestEffort => warnings.push(message),
      }
    }
  }

  if dtr {
    if let Err(error) = port.write_data_terminal_ready(true) {
      let message = format!("DTR failed: {error}");
      match modem {
        ModemControl::Required => return Err(message),
        ModemControl::BestEffort => warnings.push(message),
      }
    }
  }

  Ok(warnings)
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
    let open_baud = open_baud_rate(path, baud_rate);
    let mut port = serialport::new(path, open_baud)
      .data_bits(DataBits::Eight)
      .parity(Parity::None)
      .stop_bits(StopBits::One)
      .flow_control(FlowControl::None)
      .timeout(READ_POLL_TIMEOUT)
      .open()
      .map_err(|error| error.to_string())?;

    let warnings = apply_modem_lines(port.as_mut(), rts, dtr, modem)?;

    let mut writer = port.try_clone().map_err(|error| error.to_string())?;
    writer
      .set_timeout(Duration::from_secs(2))
      .map_err(|error| error.to_string())?;

    Ok(OpenedPort {
      ends: PortEnds {
        reader: Box::new(SerialReader { port }),
        writer: Box::new(SerialWriter { port: writer }),
      },
      warnings,
    })
  }
}

struct SerialReader {
  port: Box<dyn SerialPort>,
}

impl PortReader for SerialReader {
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    self.port.read(buf)
  }
}

struct SerialWriter {
  port: Box<dyn SerialPort>,
}

impl PortWriter for SerialWriter {
  fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
    self.port.write_all(buf)?;
    self.port.flush()
  }
}

#[cfg(test)]
mod tests {
  #[test]
  fn formats_usb_ids_as_four_hex_digits() {
    assert_eq!(format!("{:04x}", 0x0403u16), "0403");
    assert_eq!(format!("{:04x}", 0x6001u16), "6001");
  }

  #[cfg(unix)]
  mod unix {
    use super::super::{apply_modem_lines, SerialOpener};
    use crate::bridge::{ModemControl, PortOpener};
    use serialport::SerialPort;

    #[test]
    fn apply_modem_required_fails_on_pty() {
      let (_master, mut slave) = serialport::TTYPort::pair().expect("pty pair");
      let error = apply_modem_lines(&mut slave, true, true, ModemControl::Required).unwrap_err();
      assert!(error.starts_with("RTS failed:"));
    }

    #[test]
    fn apply_modem_best_effort_collects_both_lines_on_pty() {
      let (_master, mut slave) = serialport::TTYPort::pair().expect("pty pair");
      let warnings = apply_modem_lines(&mut slave, true, true, ModemControl::BestEffort).unwrap();
      assert_eq!(warnings.len(), 2);
      assert!(warnings[0].starts_with("RTS failed:"));
      assert!(warnings[1].starts_with("DTR failed:"));
    }

    use std::io::Read;
    use std::time::Duration;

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

    #[test]
    fn pty_bytes_written_on_opened_port_are_readable_on_master() {
      let (mut master, slave) = serialport::TTYPort::pair().expect("pty pair");
      let path = slave.name().expect("slave path");
      drop(slave);

      let opener = SerialOpener;
      let mut opened = opener
        .open(&path, 9600, false, false, ModemControl::Required)
        .expect("open pty");

      opened.ends.writer.write_all(b"Z").expect("write slave");
      master.set_timeout(Duration::from_secs(2)).expect("timeout");
      let mut buf = [0_u8; 1];
      let nbytes = master.read(&mut buf).expect("read master");
      assert_eq!(nbytes, 1);
      assert_eq!(buf[0], b'Z');
    }
  }
}
