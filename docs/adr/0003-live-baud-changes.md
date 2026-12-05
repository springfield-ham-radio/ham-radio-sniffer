# ADR 0003: Live baud changes over HTTP

## Status

Accepted (2026-12-05)

## Context

Clone protocols often start at 9600 baud and switch to a higher rate for bulk transfer (for example Kenwood TH-D74). Virtual serial pairs do not propagate baud. HamBench drives the radio through a local sniffer; when the driver runs a `setBaudRate` step on the app port, the sniffer’s radio-side UART must match.

Previously the sniffer applied one `baudRate` from `POST /api/sniffer/start` for both ports until stop.

## Decision

1. **`POST /api/sniffer/baud`** with `{ "port": "radio" | "computer" | "both", "baudRate": <positive int> }`.
2. **Status:** `baudRate` stays the value from start (for saved captures). `radioBaudRate` and `computerBaudRate` reflect live UART settings.
3. **Ordering:** Flush any pending coalesced packet, forward bytes already logged, then change baud under `baud_gate`, then record a capture marker and emit SSE `baud` + `status`. Never call `on_event` while holding `baud_gate` (avoids deadlocks with the coalescer thread).
4. **Writers in `Shared`:** Each side’s `PortWriter` lives in a mutex so HTTP can call `set_baud_rate` while reader threads forward on the peer writer.
5. **RTS/DTR:** After a successful baud `SetCommState` / termios update on a real serial path, re-apply modem lines with best effort (Windows DCB resets DTR/RTS control).
6. **POSIX PTY paths:** Skip the baud ioctl when the path is a POSIX PTY (`applied: false`); still update tracked baud, log, and mark.
7. **Capture markers:** Append to top-level `events` in the SerialLogger JSON (not `SEND`/`RECV` entries) so HamBench and driver log comparison tools stay compatible.

## Errors

- **409** when not running or the target side is not open.
- **500** when the radio port baud ioctl fails (no marker).
- Computer-side ioctl failures become `warnings`; response is still **200** with `applied: false` on the change when applicable.

## Consequences

- HamBench follow-up: call the baud API from `TauriNodeSerialPort` before local `setBaudRate` when the path is the sniffer vendor port.
- Flow control (`rtscts`) at start remains a separate follow-up.
- `metadata.version` in capture files stays `1.0.0`; only the optional `events` array is new.