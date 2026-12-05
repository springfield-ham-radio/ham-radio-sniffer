# Same-computer sniffer setup

Run the sniffer on the same machine as the vendor programming software by inserting a **virtual serial pair** between the app and the sniffer. Open the other end of the pair as `computerPort`; keep the real USB programming cable on `radioPort`.

Virtual pairs carry **bytes only**. They do not propagate **RTS**, **DTR**, or **baud rate** to the other side. Set the initial baud on `radioPort` at start, then call **`POST /api/sniffer/baud`** when the host program switches rate (for clone work, use `port: "radio"`; if a virtual pair enforces baud on both legs, use `port: "both"`). Session status still shows your requested `baudRate` from start; `radioBaudRate` / `computerBaudRate` show live values. The sniffer opens POSIX pseudo-terminals with a neutral line rate so `open` succeeds on macOS.

On the **computer** port, RTS/DTR failures are **warnings** (see `warnings` in status and the log). The session still starts. The **radio** port is **strict** by default: if RTS or DTR cannot be set, that side does not open. For an all-virtual loopback (socat on both sides), pass **`--best-effort-modem`** on the CLI or `"bestEffortModem": true` in `POST /api/sniffer/start` so **both** sides treat RTS/DTR failures as warnings; status includes `bestEffortModem: true`.

`--list-ports` may not list socat links or com0com ports. You can always pass the path or `COM#` name directly to the CLI or API.

### macOS: vendor apps and `/dev/cu.*`

Many Mac programs only enumerate **`/dev/cu.*`** call-out devices, not arbitrary paths under `/tmp`. Socat `link=` symlinks often live outside that list, so the vendor app may not offer them in a picker even though the path works from the CLI.

Options:

- Point the app at a **`/dev/cu.*`** path when one exists for your cable or virtual port.
- Create a symlink under `/dev` only if you accept the security trade-offs of writing there (often requires `sudo`); otherwise pick a path the app already lists.
- If the app cannot see a PTY at all, use a real USB serial device on `computerPort` or run the sniffer on another machine. There is no way to force every vendor binary to open a socat slave.

## macOS / Linux (socat)

Install socat (`brew install socat` on macOS, distro package on Linux).

Terminal 1 — create the pair (stable symlink for the vendor app):

```bash
socat -d -d pty,rawer,echo=0,link=/tmp/sniffer-vendor pty,rawer,echo=0,link=/tmp/sniffer-computer
```

Configure the programming application to use **`/tmp/sniffer-vendor`** (or a `/dev/cu.*` path if the app requires it).

Terminal 2 — sniffer (`radioPort` is your real USB device):

```bash
./ham-radio-sniffer /tmp/sniffer-computer /dev/cu.usbserial-XXXX 9600
```

Linux example for the radio side:

```bash
./ham-radio-sniffer /tmp/sniffer-computer /dev/ttyUSB0 9600
```

HTTP API:

```json
POST /api/sniffer/start
{
  "computerPort": "/tmp/sniffer-computer",
  "radioPort": "/dev/ttyUSB0",
  "baudRate": 9600
}
```

Expect `warnings` in status when the virtual side rejects modem lines (normal for socat).

## Windows (com0com or Eltima VSPD)

Install a virtual pair such as [com0com](https://sourceforge.net/projects/com0com/) (may require test signing on current Windows) or Eltima Virtual Serial Port Driver. In com0com’s setup tools CMD window:

```text
install PortName=COM20 PortName=COM21
```

Point the vendor application at **`COM20`**. Use the programming cable’s COM port from Device Manager as `radioPort` (for example **`COM4`**).

```powershell
.\ham-radio-sniffer.exe COM21 COM4 9600
```

`COM20` and `COM21` are valid above COM9; you may also use `\\.\COM20` if a tool requires it. com0com ports usually appear in `--list-ports` once the pair exists.

## Loopback smoke test (no radio)

Prove bytes cross the sniffer with **no USB cable**. Keep every terminal below **open** for the whole test; closing a PTY or COM handle can look like “peer closed” in the sniffer log.

### macOS / Linux — two socat pairs

**Terminal 1** — pair A (vendor ↔ sniffer computer side):

```bash
socat -d -d pty,rawer,echo=0,link=/tmp/pair1-app pty,rawer,echo=0,link=/tmp/pair1-sniffer
```

**Terminal 2** — pair B (sniffer radio side ↔ reader):

```bash
socat -d -d pty,rawer,echo=0,link=/tmp/pair2-sniffer pty,rawer,echo=0,link=/tmp/pair2-app
```

**Terminal 3** — sniffer on the **inner** ends (`pair1-sniffer` → `pair2-sniffer`):

```bash
./ham-radio-sniffer /tmp/pair1-sniffer /tmp/pair2-sniffer 9600 --best-effort-modem
```

Wait until status shows `computerPortOpen` and `radioPortOpen` both **true**, `bestEffortModem` **true**, and non-empty `warnings` (expected on PTYs).

**Forward (COMPUTER→RADIO)** — writer on the **outer** app side (process must stay running; do not use `printf 'PING' > /tmp/pair1-app`, which closes the PTY immediately):

```bash
socat - /tmp/pair1-app,rawer,echo=0
```

Type `PING` and press Enter (socat keeps the link open).

In another terminal, read the far outer end:

```bash
cat /tmp/pair2-app
```

**Success (forward):** `PING` (and a newline) appears on `pair2-app`. The sniffer log shows `COMPUTER->RADIO` and `bytesComputerToRadio` increases.

**Reverse (RADIO→COMPUTER)** — stop the forward `cat` if it is still running, then read the computer outer end:

```bash
cat /tmp/pair1-app
```

On the radio outer side, write (held-open `socat`, same as forward):

```bash
socat - /tmp/pair2-app,rawer,echo=0
```

Type `PONG` and press Enter.

**Success (reverse):** `PONG` appears on `pair1-app`. The sniffer log shows `RADIO->COMPUTER` and `bytesRadioToComputer` increases.

If nothing appears, confirm terminals stay running and that you used `--best-effort-modem`.

HTTP start for the same layout:

```json
POST /api/sniffer/start
{
  "computerPort": "/tmp/pair1-sniffer",
  "radioPort": "/tmp/pair2-sniffer",
  "baudRate": 9600,
  "bestEffortModem": true
}
```

### Windows — two com0com pairs

```text
install PortName=COM20 PortName=COM21
install PortName=COM22 PortName=COM23
```

Sniffer on the inner ends (`COM21` → `COM22`). Outer ends: `COM20` (app) and `COM23` (far side).

**Terminal 1** — sniffer:

```powershell
.\ham-radio-sniffer.exe COM21 COM22 9600 --best-effort-modem
```

**Terminal 2** — forward and reverse (PowerShell 7; `Add-Type` loads `System.IO.Ports`):

```powershell
Add-Type -AssemblyName System.IO.Ports

function New-SnifferPort([string]$name) {
  $p = [System.IO.Ports.SerialPort]::new($name, 9600, [System.IO.Ports.Parity]::None, 8, [System.IO.Ports.StopBits]::One)
  $p.ReadTimeout = 3000
  $p.WriteTimeout = 3000
  return $p
}

# Forward: COM20 -> COM23 via sniffer
$app = New-SnifferPort 'COM20'
$far = New-SnifferPort 'COM23'
$app.Open()
$far.Open()
$app.Write([byte[]](0x50, 0x49, 0x4E, 0x47), 0, 4)
$buffer = New-Object byte[] 16
$read = $far.Read($buffer, 0, 16)
"forward: $([Text.Encoding]::ASCII.GetString($buffer, 0, $read))"

# Reverse: COM23 -> COM20 via sniffer
$far.Write([byte[]](0x50, 0x4F, 0x4E, 0x47), 0, 4)
$buffer2 = New-Object byte[] 16
$read2 = $app.Read($buffer2, 0, 16)
"reverse: $([Text.Encoding]::ASCII.GetString($buffer2, 0, $read2))"

$app.Close()
$far.Close()
```

**Success:** `forward: PING` and `reverse: PONG`; the sniffer log shows both `COMPUTER->RADIO` and `RADIO->COMPUTER` packets. If `radioPortOpen` is false, add `--best-effort-modem` as above or use a real USB `radioPort` for clone work.