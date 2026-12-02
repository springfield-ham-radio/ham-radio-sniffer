# ADR 0001: Virtual serial ports on the same computer

## Status

Accepted (2026-12-02)

## Context

Clone-protocol sniffing traditionally places the sniffer on a separate computer between a debug cable and a programming cable. Developers want the sniffer on the **same** machine as the vendor software, using a virtual serial pair (socat on Unix, com0com on Windows). Pseudo-terminals often reject `TIOCMSET` / modem-line ioctls, which made opening the computer-side virtual port fail under strict RTS/DTR unless we relaxed that side.

## Decision

1. **Computer port:** After a successful `open`, apply RTS/DTR with **best effort**. Failures become `warnings` (logged and exposed in session status). The port stays open.
2. **Radio port:** RTS/DTR remain **required** unless `bestEffortModem` is set (CLI `--best-effort-modem`, HTTP `bestEffortModem: true`). Then the radio port uses the same best-effort behavior as the computer port.
3. **POSIX PTY open baud:** For paths under `/dev/pts/` or `/dev/ttys` (after canonicalization), call `serialport::new` with baud `0` so macOS skips `IOSSIOSPEED`. Status still records the user’s `baudRate` for the real radio port.
4. **Peer hang-up:** On POSIX PTY / virtual paths only, `read` returning `Ok(0)` ends that reader thread instead of spinning. Real UART paths ignore `Ok(0)` so USB adapters are unaffected by transient zero-length reads.
5. **Discovery:** Do not change `list_ports`; manual paths and COM names continue to work.
6. **Windows COM paths:** Rely on `serialport`’s existing `\\.\` prefix handling; no extra normalization.
7. **Logging:** Port-open log lines report RTS/DTR as `off`, `applied`, or `warned` (not only the requested boolean).

## Consequences

- Session status may include `warnings: string[]` when modem lines fail on either side (with `bestEffortModem`, both sides can contribute).
- Status may include `bestEffortModem: true` when the loopback / all-virtual mode is active.
- HamBench and other clients should treat `warnings` as informational; `rts`/`dtr` are the **requested** levels, not a guarantee on virtual devices.
- All-virtual **loopback** on Unix requires `bestEffortModem` when both ends are PTYs.
- Embedding in HamBench, in-process PTY pairs, and an optional HTTP cargo feature are **out of scope** for this ADR (documented as follow-ups).