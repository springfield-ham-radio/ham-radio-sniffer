# Same-computer sniffer setup

Run the sniffer on the same machine as the vendor programming software by inserting a **virtual serial pair** between the app and the sniffer. Open the other end of the pair as `computerPort`; keep the real USB programming cable on `radioPort`.

Virtual pairs carry **bytes only**. They do not propagate **RTS**, **DTR**, or **baud rate** to the other side. Set the baud you need on the real `radioPort`. Session status still shows your requested `baudRate`; the sniffer opens POSIX pseudo-terminals with a neutral line rate so `open` succeeds on macOS.

On the **computer** port, RTS/DTR failures are **warnings** (see `warnings` in status and the log). The session still starts. The **radio** port stays strict: if RTS or DTR cannot be set, that side does not open.

`--list-ports` may not list socat links or com0com ports. You can always pass the path or `COM#` name directly to the CLI or API.

## macOS / Linux (socat)

Install socat (`brew install socat` on macOS, distro package on Linux).

Terminal 1 — create the pair (stable symlink for the vendor app):

```bash
socat -d -d pty,rawer,echo=0,link=/tmp/sniffer-vendor pty,rawer,echo=0,link=/tmp/sniffer-computer
```

Configure the programming application to use **`/tmp/sniffer-vendor`**.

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

## Windows (com0com)

Install [com0com](https://sourceforge.net/projects/com0com/) (may require test signing on current Windows). In the setup tools CMD window:

```text
install PortName=COM20 PortName=COM21
```

Point the vendor application at **`COM20`**. Use the programming cable’s COM port from Device Manager as `radioPort` (for example **`COM4`**).

```powershell
.\ham-radio-sniffer.exe COM21 COM4 9600
```

`COM20` and `COM21` are valid above COM9; you may also use `\\.\COM20` if a tool requires it. com0com ports usually appear in `--list-ports` once the pair exists.

## Loopback smoke test (no radio)

### Windows — two com0com pairs

When SETRTS/SETDTR succeed on both com0com ends, you can bridge two virtual pairs with no USB cable.

```text
install PortName=COM20 PortName=COM21
install PortName=COM22 PortName=COM23
```

In two separate terminals, start the sniffer:

```powershell
.\ham-radio-sniffer.exe COM21 COM22 9600
```

Terminal A — inject bytes toward the “app” end:

```powershell
[System.IO.Ports.SerialPort]::new('COM20', 9600).Open()
# Or use your usual tool to write hex to COM20
```

Terminal B — read what comes out of the far end:

```powershell
# Read from COM23 with a serial terminal, or loop COM23 back with another socat equivalent on Windows
```

Confirm packets in the sniffer log (`COMPUTER->RADIO`) and/or via HamBench. If `radioPortOpen` is false, com0com rejected RTS/DTR on that end — use a real USB `radioPort` for clone work instead.

### macOS / Linux — computer virtual + USB radio

The supported hardware-free check is: socat pair on `computerPort` and a **real** `radioPort`, or only verify that `computerPort` opens with `warnings` while idle.

Full **two socat pairs** with no radio is not supported yet on Unix: both ends behave like PTS devices and the **radio** side still requires RTS/DTR. Use Windows com0com for an all-virtual loopback, or wait for a future `bestEffortModem` option on the radio port (planned follow-up).

### macOS / Linux — two socat pairs (partial check)

Still useful to confirm forwarding into the sniffer on the computer side:

```bash
socat -d -d pty,rawer,echo=0,link=/tmp/pair1-app pty,rawer,echo=0,link=/tmp/pair1-sniffer
socat -d -d pty,rawer,echo=0,link=/tmp/pair2-sniffer pty,rawer,echo=0,link=/tmp/pair2-app
./ham-radio-sniffer /tmp/pair1-sniffer /tmp/pair2-sniffer 9600
printf 'PING' > /tmp/pair1-app
```

If `radioPortOpen` is false, you will see computer-side traffic counted but not forwarded — that confirms virtual computer open and modem warnings; use a real radio port for an end-to-end clone capture.