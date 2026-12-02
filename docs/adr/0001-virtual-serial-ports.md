# ADR 0001: Virtual serial ports on the same computer

## Status

Accepted (2026-12-02)

## Context

Clone-protocol sniffing traditionally places the sniffer on a separate computer between a debug cable and a programming cable. Developers want the sniffer on the **same** machine as the vendor software, using a virtual serial pair (socat on Unix, com0com on Windows). Pseudo-terminals often reject `TIOCMSET` / modem-line ioctls, which caused `SerialOpener` to fail before the bridge started.

## Decision

1. **Computer port:** After a successful `open`, apply RTS/DTR with **best effort**. Failures become `warnings` (logged and exposed in session status). The port stays open.
2. **Radio port:** RTS/DTR remain **required**. Failure aborts that side’s open (existing error event); session may still run with one side closed.
3. **POSIX PTY open baud:** For paths under `/dev/pts/` or `/dev/ttys` (after canonicalization), call `serialport::new` with baud `0` so macOS skips `IOSSIOSPEED`. Status still records the user’s `baudRate` for the real radio port.
4. **Peer hang-up:** `read` returning `Ok(0)` on a port ends that reader thread instead of spinning.
5. **Discovery:** Do not change `list_ports`; manual paths and COM names continue to work.
6. **Windows COM paths:** Rely on `serialport`’s existing `\\.\` prefix handling; no extra normalization.

## Consequences

- Session status may include `warnings: string[]` when `rts` is present.
- HamBench and other clients should treat `warnings` as informational; `rts`/`dtr` are the **requested** levels, not a guarantee on virtual devices.
- All-virtual **loopback** on Unix needs a future radio-side best-effort flag if both ends are PTYs.
- Embedding in HamBench, in-process PTY pairs, and an optional HTTP cargo feature are **out of scope** for this ADR (documented as follow-ups).