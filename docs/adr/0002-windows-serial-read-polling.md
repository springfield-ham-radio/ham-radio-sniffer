# ADR 0002: Windows serial read polling

## Status

Accepted (2026-12-05)

## Context

On Windows, `serialport` 4.10.1 opens COM ports with a synchronous `CreateFileW` handle (`FILE_ATTRIBUTE_NORMAL`, exclusive share mode). `try_clone` duplicates that handle with `DuplicateHandle`, so both handles reference the same file object. `SetCommTimeouts` is stored on that object; idle `ReadFile` on one handle blocks other I/O on the cloned handle because the driver serializes operations on the shared file object.

The bridge opened one handle for reading and a clone for writing. Reader threads blocked in `read()` with up to a 2 s `COMMTIMEOUTS` window (the writer called `set_timeout(2s)` after open). Forwarded writes waited behind an idle read on the peer port, producing ~2 s stalls per direction — enough to break clone-protocol handshakes (for example Kenwood TH-D74 CR/`?\r` over VSPD).

On Unix, `try_clone` uses `fcntl(F_DUPFD_CLOEXEC)`; `set_timeout` is per-fd and reads use `poll` before `read`, so the same pattern did not stall.

## Decision

1. **Windows read strategy:** Use `ReadStrategy::PollPending` by default on Windows. The reader loop polls `bytes_to_read()` every 1 ms and issues `read` only when the queue is non-empty. Idle ports return `TimedOut` after `READ_POLL_TIMEOUT` (200 ms) without a blocking empty `ReadFile`.
2. **Timeouts:** Open Windows ports once with `WINDOWS_WRITE_TIMEOUT` (2 s) for `SetCommTimeouts`. Do not call `set_timeout` on the cloned writer. Unix keeps `READ_POLL_TIMEOUT` on open and `set_timeout(2s)` on the writer clone (per-object write bound).
3. **Unix unchanged:** `ReadStrategy::Blocking` remains the default on non-Windows targets.
4. **`cfg!` for strategy default:** `ReadStrategy::platform_default()` uses `cfg!(windows)` so both enum variants are exercised at compile time (CI runs clippy with `-D warnings`).

## Alternatives considered

- **Overlapped I/O:** Would require a large Win32-specific layer; cannot be exercised on Linux CI. Deferred unless polling proves insufficient.
- **Second exclusive open:** `CreateFileW` uses exclusive share mode, so a second handle from another open is not available without a different driver integration.
- **Lower read timeout only:** `serialport` maps one timeout to both read and write constants on Windows, so shortening idle reads would also shorten write timeouts.
- **Single I/O thread per port:** Larger bridge refactor; polling fixes the reported bug with a small change.

## Consequences

- Windows forwarding latency drops to roughly poll interval plus kernel I/O (milliseconds instead of seconds).
- While a large `WriteFile` is in progress on a port, polling that port waits; bytes remain queued in the driver. Acceptable for half-duplex clone traffic.
- Live baud changes (`SetCommState`) also avoid contending with a blocking empty read.
- Manual validation on real COM pairs (VSPD/com0com) remains recommended; hosted Windows CI has no serial drivers.