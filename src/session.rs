use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::bridge::{
  BaudChange, BaudChangeError, BridgeConfig, BridgeEvent, ModemControl, PortOpener, RunningBridge,
  Side,
};
use crate::logging::Logger;
use crate::parse::{BaudRequest, StartRequest};

#[derive(Debug)]
pub enum SessionError {
  Conflict,
  Invalid(String),
  NotRunning,
  SideNotOpen(String),
  Failed(String),
}

impl SessionError {
  pub fn status_code(&self) -> u16 {
    match self {
      Self::Conflict | Self::NotRunning | Self::SideNotOpen(_) => 409,
      Self::Invalid(_) => 400,
      Self::Failed(_) => 500,
    }
  }

  pub fn message(&self) -> &str {
    match self {
      Self::Conflict => "Sniffer is already running",
      Self::Invalid(message) => message,
      Self::NotRunning => "Sniffer is not running",
      Self::SideNotOpen(message) => message,
      Self::Failed(message) => message,
    }
  }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Packet {
  id: u64,
  timestamp: String,
  elapsed_ms: u128,
  direction: String,
  data: Vec<u8>,
  description: String,
}

struct Inner {
  running: bool,
  computer_port: Option<String>,
  radio_port: Option<String>,
  baud_rate: Option<u32>,
  log_file: Option<String>,
  started_at: Option<String>,
  packets: Vec<Packet>,
  next_id: u64,
  rts: Option<bool>,
  dtr: Option<bool>,
  warnings: Vec<String>,
  best_effort_modem: Option<bool>,
  bridge: Option<RunningBridge>,
  bridge_control: Option<crate::bridge::BridgeControl>,
  last_log: Option<Value>,
  last_stats: Option<crate::bridge::BridgeStats>,
}

pub struct Session {
  inner: Mutex<Inner>,
  /// Serializes start so two requests cannot both open the ports.
  start_gate: Mutex<()>,
  events: broadcast::Sender<String>,
  opener: Arc<dyn PortOpener>,
  logger: Logger,
}

impl Session {
  pub fn new(opener: Arc<dyn PortOpener>, logger: Logger) -> Arc<Self> {
    let (events, _) = broadcast::channel(256);
    logger.info(&format!(
      "Sniffer logger ready level={}",
      logger.level_name()
    ));
    Arc::new(Self {
      inner: Mutex::new(Inner {
        running: false,
        computer_port: None,
        radio_port: None,
        baud_rate: None,
        log_file: None,
        started_at: None,
        packets: Vec::new(),
        next_id: 1,
        rts: None,
        dtr: None,
        warnings: Vec::new(),
        best_effort_modem: None,
        bridge: None,
        bridge_control: None,
        last_log: None,
        last_stats: None,
      }),
      start_gate: Mutex::new(()),
      events,
      opener,
      logger,
    })
  }

  pub fn subscribe(&self) -> broadcast::Receiver<String> {
    self.events.subscribe()
  }

  pub fn status(&self) -> Value {
    let inner = self.inner.lock().expect("session");
    status_json(&inner)
  }

  pub fn packets(&self) -> Value {
    let inner = self.inner.lock().expect("session");
    json!(inner.packets)
  }

  pub fn log_response(&self) -> Value {
    let inner = self.inner.lock().expect("session");
    let path = inner.log_file.clone();
    let data = inner
      .bridge
      .as_ref()
      .and_then(RunningBridge::log_snapshot)
      .or_else(|| inner.last_log.clone());
    let mut file = serde_json::Map::new();
    if let Some(path) = path {
      file.insert("path".into(), json!(path));
    }
    if let Some(data) = data {
      file.insert("data".into(), data);
    }
    json!({
      "status": status_json(&inner),
      "packets": inner.packets,
      "file": file,
    })
  }

  pub fn start(self: &Arc<Self>, request: StartRequest) -> Result<Value, SessionError> {
    let _gate = self.start_gate.lock().expect("start");
    let config = BridgeConfig::from_request(
      request.computer_port,
      request.radio_port,
      request.baud_rate,
      request.log_file,
      request.rts,
      request.dtr,
      request.best_effort_modem,
    );

    {
      let inner = self.inner.lock().expect("session");
      if inner.running {
        return Err(SessionError::Conflict);
      }
    }

    let (computer, mut warnings) = self.open_side(Side::Computer, &config);
    let (radio, radio_warnings) = self.open_side(Side::Radio, &config);
    warnings.extend(radio_warnings);
    let on_event: Arc<dyn Fn(BridgeEvent) + Send + Sync> = Arc::new({
      let session = Arc::clone(self);
      move |event| session.on_bridge_event(event)
    });
    let bridge = RunningBridge::spawn(
      &config,
      computer,
      radio,
      self.logger.clone(),
      Arc::clone(&on_event),
    );

    let started_at = crate::serial_log::format_iso(std::time::SystemTime::now());
    let mut inner = self.inner.lock().expect("session");
    if inner.running {
      drop(inner);
      return Err(SessionError::Conflict);
    }

    inner.running = true;
    inner.computer_port = Some(config.computer_port);
    inner.radio_port = Some(config.radio_port);
    inner.baud_rate = Some(config.baud_rate);
    inner.log_file = Some(bridge.log_path());
    inner.started_at = Some(started_at);
    inner.packets.clear();
    inner.next_id = 1;
    inner.rts = Some(config.rts);
    inner.dtr = Some(config.dtr);
    inner.warnings = warnings;
    inner.best_effort_modem = Some(config.best_effort_modem);
    inner.last_log = None;
    inner.last_stats = None;
    inner.bridge_control = Some(bridge.control(on_event));
    inner.bridge = Some(bridge);

    let status = status_json(&inner);
    drop(inner);
    self.publish(json!({ "type": "status", "status": status.clone() }));
    self.logger.info("Sniffer session started");
    Ok(status)
  }

  pub fn set_baud(self: &Arc<Self>, request: BaudRequest) -> Result<Value, SessionError> {
    let control = {
      let inner = self.inner.lock().expect("session");
      if !inner.running {
        return Err(SessionError::NotRunning);
      }
      inner
        .bridge_control
        .clone()
        .ok_or(SessionError::NotRunning)?
    };

    control
      .set_baud(request.target, request.baud_rate)
      .map_err(|error| match error {
        BaudChangeError::NotOpen(_) => SessionError::SideNotOpen(error.to_string()),
        BaudChangeError::Failed(message) => SessionError::Failed(message),
      })?;

    Ok(self.status())
  }

  pub fn stop(&self) -> Value {
    let mut inner = self.inner.lock().expect("session");
    if !inner.running && inner.bridge.is_none() {
      return status_json(&inner);
    }

    let stats = inner.bridge.as_ref().map(RunningBridge::stats);
    let log_before = inner.bridge.as_ref().and_then(RunningBridge::log_snapshot);
    let mut bridge = inner.bridge.take();
    inner.running = false;
    inner.last_stats = stats;
    drop(inner);

    let log_after = bridge.as_mut().and_then(RunningBridge::stop);
    let mut inner = self.inner.lock().expect("session");
    inner.last_log = log_after.or(log_before);
    inner.bridge_control = None;
    inner.bridge = None;
    let status = status_json(&inner);
    drop(inner);

    self.logger.info("Sniffer session stopped");
    self.publish(json!({ "type": "status", "status": status.clone() }));
    status
  }

  fn open_side(
    self: &Arc<Self>,
    side: Side,
    config: &BridgeConfig,
  ) -> (Option<crate::bridge::PortEnds>, Vec<String>) {
    let path = match side {
      Side::Computer => config.computer_port.as_str(),
      Side::Radio => config.radio_port.as_str(),
    };
    let modem = match side {
      Side::Computer => ModemControl::BestEffort,
      Side::Radio if config.best_effort_modem => ModemControl::BestEffort,
      Side::Radio => ModemControl::Required,
    };
    self.logger.info(&format!(
      "Opening {} port port={path} baudRate={}",
      side.as_str(),
      config.baud_rate
    ));

    match self
      .opener
      .open(path, config.baud_rate, config.rts, config.dtr, modem)
    {
      Ok(opened) => {
        for warning in &opened.warnings {
          self
            .logger
            .warn(&format!("{} port port={path}: {warning}", side.as_str()));
        }
        let rts_state = opened.rts_modem_log.unwrap_or_else(|| {
          crate::ports::format_modem_line(
            config.rts,
            crate::ports::modem_warnings_failed_rts(&opened.warnings),
          )
        });
        let dtr_state = opened.dtr_modem_log.unwrap_or_else(|| {
          crate::ports::format_modem_line(
            config.dtr,
            crate::ports::modem_warnings_failed_dtr(&opened.warnings),
          )
        });
        self.logger.info(&format!(
          "{} port opened port={path} rts={rts_state} dtr={dtr_state}",
          side.as_str()
        ));
        (Some(opened.ends), opened.warnings)
      }
      Err(error) => {
        self.logger.error(&format!(
          "{} port open failed port={path} error={error}",
          side.as_str()
        ));
        self.publish(json!({
          "type": "error",
          "message": error,
          "source": side.as_str(),
        }));
        (None, Vec::new())
      }
    }
  }

  fn on_bridge_event(self: &Arc<Self>, event: BridgeEvent) {
    match event {
      BridgeEvent::Baud(change) => {
        let mut inner = self.inner.lock().expect("session");
        merge_baud_warnings(&mut inner.warnings, &change);
        self.publish(json!({
          "type": "baud",
          "change": baud_change_json(&change),
        }));
        let status = status_json(&inner);
        drop(inner);
        self.publish(json!({ "type": "status", "status": status }));
      }
      BridgeEvent::Packet(packet) => {
        let mut inner = self.inner.lock().expect("session");
        let recorded = Packet {
          id: inner.next_id,
          timestamp: packet.timestamp,
          elapsed_ms: packet.elapsed_ms,
          direction: packet.direction,
          data: packet.data,
          description: packet.description,
        };
        inner.next_id += 1;
        inner.packets.push(recorded.clone());
        let status = status_json(&inner);
        drop(inner);
        self.publish(json!({ "type": "packet", "packet": recorded }));
        self.publish(json!({ "type": "status", "status": status }));
      }
      BridgeEvent::Error { message, source } => {
        self.publish(json!({
          "type": "error",
          "message": message,
          "source": source.as_str(),
        }));
      }
      BridgeEvent::Stats => {
        let inner = self.inner.lock().expect("session");
        let status = status_json(&inner);
        drop(inner);
        self.publish(json!({ "type": "status", "status": status }));
      }
    }
  }

  fn publish(&self, event: Value) {
    let _ = self.events.send(event.to_string());
  }
}

fn status_json(inner: &Inner) -> Value {
  let stats = inner
    .bridge
    .as_ref()
    .map(RunningBridge::stats)
    .or(inner.last_stats);
  let mut status = serde_json::Map::new();
  status.insert("running".into(), json!(inner.running));
  if let Some(port) = &inner.computer_port {
    status.insert("computerPort".into(), json!(port));
  }
  if let Some(port) = &inner.radio_port {
    status.insert("radioPort".into(), json!(port));
  }
  if let Some(baud) = inner.baud_rate {
    status.insert("baudRate".into(), json!(baud));
  }
  if let Some(path) = &inner.log_file {
    status.insert("logFile".into(), json!(path));
  }
  if let Some(started) = &inner.started_at {
    status.insert("startedAt".into(), json!(started));
  }
  status.insert("packetCount".into(), json!(inner.packets.len()));

  if let Some(stats) = stats {
    status.insert("computerBaudRate".into(), json!(stats.computer_baud_rate));
    status.insert("radioBaudRate".into(), json!(stats.radio_baud_rate));
    status.insert(
      "bytesComputerToRadio".into(),
      json!(stats.bytes_computer_to_radio),
    );
    status.insert(
      "bytesRadioToComputer".into(),
      json!(stats.bytes_radio_to_computer),
    );
    status.insert("writeErrors".into(), json!(stats.write_errors));
    let computer_open = if inner.running {
      stats.computer_port_open
    } else {
      false
    };
    let radio_open = if inner.running {
      stats.radio_port_open
    } else {
      false
    };
    status.insert("computerPortOpen".into(), json!(computer_open));
    status.insert("radioPortOpen".into(), json!(radio_open));
  }

  if let Some(rts) = inner.rts {
    status.insert("rts".into(), json!(rts));
  }
  if let Some(dtr) = inner.dtr {
    status.insert("dtr".into(), json!(dtr));
  }
  if inner.rts.is_some() {
    status.insert("warnings".into(), json!(inner.warnings));
  }
  if let Some(flag) = inner.best_effort_modem {
    status.insert("bestEffortModem".into(), json!(flag));
  }

  Value::Object(status)
}

fn baud_change_json(change: &BaudChange) -> serde_json::Value {
  json!({
    "port": change.port.as_str(),
    "path": change.path,
    "previousBaudRate": change.previous_baud_rate,
    "baudRate": change.baud_rate,
    "applied": change.applied,
    "warnings": change.warnings,
    "elapsedMs": change.elapsed_ms,
    "timestamp": change.timestamp,
  })
}

fn merge_baud_warnings(warnings: &mut Vec<String>, change: &BaudChange) {
  for warning in &change.warnings {
    if !warnings.iter().any(|entry| entry == warning) {
      warnings.push(warning.clone());
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::bridge::{ModemControl, OpenedPort, PortEnds, PortReader, PortWriter};
  use std::sync::{Arc, Mutex};

  struct IdleReader;

  impl PortReader for IdleReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
      std::thread::sleep(std::time::Duration::from_millis(20));
      Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "idle"))
    }
  }

  struct Sink;

  impl PortWriter for Sink {
    fn write_all(&mut self, _buf: &[u8]) -> std::io::Result<()> {
      Ok(())
    }
  }

  struct RecordingWriter {
    baud_log: Arc<Mutex<Vec<u32>>>,
  }

  impl PortWriter for RecordingWriter {
    fn write_all(&mut self, _buf: &[u8]) -> std::io::Result<()> {
      Ok(())
    }

    fn set_baud_rate(&mut self, baud: u32) -> Result<crate::bridge::BaudApplied, String> {
      self.baud_log.lock().expect("baud log").push(baud);
      Ok(crate::bridge::BaudApplied {
        applied: true,
        skipped: false,
        warnings: Vec::new(),
      })
    }
  }

  struct BaudOpener {
    baud_log: Arc<Mutex<Vec<u32>>>,
  }

  impl PortOpener for BaudOpener {
    fn open(
      &self,
      _path: &str,
      _baud_rate: u32,
      _rts: bool,
      _dtr: bool,
      _modem: ModemControl,
    ) -> Result<OpenedPort, String> {
      Ok(OpenedPort {
        ends: PortEnds {
          reader: Box::new(IdleReader),
          writer: Box::new(RecordingWriter {
            baud_log: Arc::clone(&self.baud_log),
          }),
        },
        warnings: Vec::new(),
        rts_modem_log: None,
        dtr_modem_log: None,
      })
    }
  }

  struct OkOpener;

  impl PortOpener for OkOpener {
    fn open(
      &self,
      _path: &str,
      _baud_rate: u32,
      _rts: bool,
      _dtr: bool,
      _modem: ModemControl,
    ) -> Result<OpenedPort, String> {
      Ok(OpenedPort {
        ends: PortEnds {
          reader: Box::new(IdleReader),
          writer: Box::new(Sink),
        },
        warnings: Vec::new(),
        rts_modem_log: None,
        dtr_modem_log: None,
      })
    }
  }

  struct ModemLineOpener;

  impl PortOpener for ModemLineOpener {
    fn open(
      &self,
      _path: &str,
      _baud_rate: u32,
      rts: bool,
      _dtr: bool,
      modem: ModemControl,
    ) -> Result<OpenedPort, String> {
      if rts {
        let message = "RTS failed: simulated".to_string();
        return match modem {
          ModemControl::Required => Err(message),
          ModemControl::BestEffort => Ok(OpenedPort {
            ends: PortEnds {
              reader: Box::new(IdleReader),
              writer: Box::new(Sink),
            },
            warnings: vec![message],
            rts_modem_log: None,
            dtr_modem_log: None,
          }),
        };
      }
      Ok(OpenedPort {
        ends: PortEnds {
          reader: Box::new(IdleReader),
          writer: Box::new(Sink),
        },
        warnings: Vec::new(),
        rts_modem_log: None,
        dtr_modem_log: None,
      })
    }
  }

  #[test]
  fn computer_modem_warnings_still_start_session() {
    let session = Session::new(Arc::new(ModemLineOpener), Logger::quiet());
    let request = StartRequest {
      computer_port: "/dev/computer".into(),
      radio_port: "/dev/radio".into(),
      baud_rate: Some(9600),
      log_file: Some("modem-warn-test.json".into()),
      rts: Some(true),
      dtr: Some(true),
      best_effort_modem: None,
    };

    let status = session.start(request).unwrap();
    assert_eq!(status["running"], true);
    assert_eq!(status["computerPortOpen"], true);
    assert_eq!(status["radioPortOpen"], false);
    let warnings = status["warnings"].as_array().expect("warnings");
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0], "RTS failed: simulated");

    session.stop();
    let _ = std::fs::remove_file("modem-warn-test.json");
  }

  #[test]
  fn radio_modem_failure_leaves_radio_closed() {
    let session = Session::new(Arc::new(ModemLineOpener), Logger::quiet());
    let request = StartRequest {
      computer_port: "/dev/computer-ok".into(),
      radio_port: "/dev/radio".into(),
      baud_rate: Some(9600),
      log_file: Some("modem-radio-test.json".into()),
      rts: Some(true),
      dtr: None,
      best_effort_modem: None,
    };

    let status = session.start(request).unwrap();
    assert_eq!(status["running"], true);
    assert_eq!(status["computerPortOpen"], true);
    assert_eq!(status["radioPortOpen"], false);

    session.stop();
    let _ = std::fs::remove_file("modem-radio-test.json");
  }

  #[test]
  fn best_effort_modem_opens_both_sides_with_warnings() {
    let session = Session::new(Arc::new(ModemLineOpener), Logger::quiet());
    let request = StartRequest {
      computer_port: "/dev/computer".into(),
      radio_port: "/dev/radio".into(),
      baud_rate: Some(9600),
      log_file: Some("modem-best-effort-test.json".into()),
      rts: Some(true),
      dtr: Some(true),
      best_effort_modem: Some(true),
    };

    let status = session.start(request).unwrap();
    assert_eq!(status["running"], true);
    assert_eq!(status["computerPortOpen"], true);
    assert_eq!(status["radioPortOpen"], true);
    assert_eq!(status["bestEffortModem"], true);
    let warnings = status["warnings"].as_array().expect("warnings");
    assert_eq!(warnings.len(), 2);

    session.stop();
    let _ = std::fs::remove_file("modem-best-effort-test.json");
  }

  #[test]
  fn set_baud_requires_running_session() {
    let session = Session::new(Arc::new(OkOpener), Logger::quiet());
    let error = session
      .set_baud(crate::parse::BaudRequest {
        target: crate::bridge::BaudTarget::Radio,
        baud_rate: 57600,
      })
      .unwrap_err();
    assert_eq!(error.status_code(), 409);
  }

  #[test]
  fn set_baud_publishes_sse_baud_event() {
    let baud_log = Arc::new(Mutex::new(Vec::new()));
    let session = Session::new(Arc::new(BaudOpener { baud_log }), Logger::quiet());
    let mut receiver = session.subscribe();
    let request = StartRequest {
      computer_port: "/dev/computer".into(),
      radio_port: "/dev/radio".into(),
      baud_rate: Some(9600),
      log_file: Some("session-baud-sse.json".into()),
      rts: None,
      dtr: None,
      best_effort_modem: None,
    };
    session.start(request).unwrap();
    session
      .set_baud(crate::parse::BaudRequest {
        target: crate::bridge::BaudTarget::Radio,
        baud_rate: 57_600,
      })
      .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    let mut saw_baud = false;
    while std::time::Instant::now() < deadline {
      if let Ok(payload) = receiver.try_recv() {
        let value: Value = serde_json::from_str(&payload).expect("event json");
        if value["type"] == "baud" {
          assert_eq!(value["change"]["baudRate"], 57_600);
          saw_baud = true;
          break;
        }
      }
      std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(saw_baud, "expected SSE baud event");
    session.stop();
    let _ = std::fs::remove_file("session-baud-sse.json");
  }

  struct SkippingBaudWriter;

  impl PortWriter for SkippingBaudWriter {
    fn write_all(&mut self, _buf: &[u8]) -> std::io::Result<()> {
      Ok(())
    }

    fn set_baud_rate(&mut self, baud: u32) -> Result<crate::bridge::BaudApplied, String> {
      let _ = baud;
      Ok(crate::bridge::BaudApplied {
        applied: false,
        skipped: true,
        warnings: Vec::new(),
      })
    }
  }

  struct SkippingBaudOpener;

  impl PortOpener for SkippingBaudOpener {
    fn open(
      &self,
      _path: &str,
      _baud_rate: u32,
      _rts: bool,
      _dtr: bool,
      _modem: ModemControl,
    ) -> Result<OpenedPort, String> {
      Ok(OpenedPort {
        ends: PortEnds {
          reader: Box::new(IdleReader),
          writer: Box::new(SkippingBaudWriter),
        },
        warnings: Vec::new(),
        rts_modem_log: None,
        dtr_modem_log: None,
      })
    }
  }

  #[test]
  fn set_baud_pty_skip_updates_tracked_rate_and_is_noop_when_repeated() {
    let session = Session::new(Arc::new(SkippingBaudOpener), Logger::quiet());
    let request = StartRequest {
      computer_port: "/dev/computer".into(),
      radio_port: "/dev/radio".into(),
      baud_rate: Some(9600),
      log_file: Some("session-baud-pty.json".into()),
      rts: None,
      dtr: None,
      best_effort_modem: None,
    };
    session.start(request).unwrap();
    let first = session
      .set_baud(crate::parse::BaudRequest {
        target: crate::bridge::BaudTarget::Radio,
        baud_rate: 57_600,
      })
      .unwrap();
    assert_eq!(first["radioBaudRate"], 57_600);
    let second = session
      .set_baud(crate::parse::BaudRequest {
        target: crate::bridge::BaudTarget::Radio,
        baud_rate: 57_600,
      })
      .unwrap();
    assert_eq!(second["radioBaudRate"], 57_600);
    let log = session.log_response();
    let events = log["file"]["data"]["events"]
      .as_array()
      .expect("one baud marker");
    assert_eq!(events.len(), 1);
    session.stop();
    let _ = std::fs::remove_file("session-baud-pty.json");
  }

  #[test]
  fn set_baud_changes_live_radio_rate_in_status() {
    let baud_log = Arc::new(Mutex::new(Vec::new()));
    let session = Session::new(Arc::new(BaudOpener { baud_log }), Logger::quiet());
    let request = StartRequest {
      computer_port: "/dev/computer".into(),
      radio_port: "/dev/radio".into(),
      baud_rate: Some(9600),
      log_file: Some("session-baud-test.json".into()),
      rts: None,
      dtr: None,
      best_effort_modem: None,
    };
    session.start(request).unwrap();
    let status = session
      .set_baud(crate::parse::BaudRequest {
        target: crate::bridge::BaudTarget::Radio,
        baud_rate: 57600,
      })
      .unwrap();
    assert_eq!(status["radioBaudRate"], 57600);
    assert_eq!(status["baudRate"], 9600);
    session.stop();
    let _ = std::fs::remove_file("session-baud-test.json");
  }

  #[test]
  fn starts_once_and_rejects_a_second_start() {
    let session = Session::new(Arc::new(OkOpener), Logger::quiet());
    let request = StartRequest {
      computer_port: "/dev/computer".into(),
      radio_port: "/dev/radio".into(),
      baud_rate: Some(19200),
      log_file: Some("session-test.json".into()),
      rts: None,
      dtr: None,
      best_effort_modem: None,
    };

    let status = session.start(request.clone()).unwrap();
    assert_eq!(status["running"], true);
    assert_eq!(status["computerPort"], "/dev/computer");
    assert_eq!(status["radioPort"], "/dev/radio");
    assert_eq!(status["baudRate"], 19200);
    assert_eq!(status["packetCount"], 0);
    assert_eq!(status["rts"], true);
    assert_eq!(status["dtr"], true);

    let error = session.start(request).unwrap_err();
    assert_eq!(error.message(), "Sniffer is already running");
    assert_eq!(error.status_code(), 409);

    let stopped = session.stop();
    assert_eq!(stopped["running"], false);
    assert_eq!(stopped["computerPortOpen"], false);
    assert_eq!(stopped["radioPortOpen"], false);
    let again = session.stop();
    assert_eq!(again["running"], false);
    let _ = std::fs::remove_file("session-test.json");
  }
}
