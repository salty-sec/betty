# Python and serial ports

Two tools for lab work: `python`, an interpreter that keeps its state for the whole session, and `serial`, which
talks to hardware on a serial port and keeps a log of every byte. Both live in `betty-tools` (`src/python.rs` and
`src/serial.rs`).

## `python`

**`python`** runs Python code in one interpreter that stays alive for the whole session. Variables, imports and
functions defined in one call are still there in the next, so the model can load a data file once and then look at
it several ways, the way a person works at an interactive prompt. Arguments:

- `code`: the code to run. It can be several lines, with definitions, loops and imports.
- `timeout`: seconds before the code is interrupted (120 by default, at most 600).
- `restart`: start a fresh interpreter first, throwing away everything defined so far. With `restart` and no code, it
  only starts a fresh interpreter.

It changes things, and is judged like `bash` (its kind is "runs commands"): inside a working sandbox it runs without
asking, outside the sandbox it asks first, and plan mode refuses it. Permission rules can name it as `python`; there is
no command to match, so a rule covers the tool as a whole.

What comes back:

- Everything the code printed, on standard output and standard error together, in the order it was written. That
  includes the output of programs the code starts (`subprocess.run(...)`).
- The value of a final bare expression, as `repr` shows it, the same as at the `>>>` prompt: `df.describe()` on the
  last line shows the table. A value of `None` shows nothing. The last value is also kept in `_`.
- When the code raises an exception, the traceback, with the lines of the code it points to. The call is then marked as
  failed, but the interpreter and everything defined before the error are kept. `sys.exit()` raises an exception like
  any other and doesn't end the interpreter.
- Charts: when the code has used `matplotlib.pyplot`, every open figure (four at most) comes back as a PNG picture, for
  a model that can see, and the figures are closed. Charts are drawn off screen (`MPLBACKEND=Agg`), so no window opens.
  This costs nothing when matplotlib isn't used.

Limits:

- Output is bounded. At most 128 KB from the start and 128 KB from the end of what a call prints are kept while it runs
  (so code that prints without end can't fill the memory), and what reaches the model is cut in the middle to fit the
  session's output limit, keeping room for the value or traceback at the end, which matters most. A long value is cut
  to about 10,000 characters and a long traceback to about 20,000.
- Standard input is empty: code that reads it (`input()`) gets end-of-file at once instead of waiting for ever.
- The interpreter starts in the working folder of the first call and stays there (unless the code changes folder).
- A program the code starts in the background can keep printing after the call ends; what it prints then shows up at
  the start of the next call's output.

### Time limits, crashes and cancelling

When the code runs past its time limit, it is interrupted, as Ctrl-C would: `KeyboardInterrupt` is raised in it. If it
stops within a second and a half, the interpreter and its variables are kept, and the result says so. If it doesn't
(it catches the interrupt and carries on, or it is stuck inside a C library), the interpreter and every process it
started are killed, and the next call starts a fresh interpreter. The result says that the variables were lost, so the
model knows to set things up again.

When the interpreter dies by itself (the code calls `os._exit`, a C extension crashes, the system runs out of memory
and kills it), the call says how it ended, and the next call starts a fresh one and says so too.

When the person stops the turn while code is running, the code is left running for the moment; the next call
interrupts it first and says whether it stopped (variables kept) or had to be killed (variables lost). When the
session ends, the interpreter and everything it started are stopped (`Python::stop`).

### The sandbox

The interpreter runs the model's code, so it starts inside the sandbox exactly as `bash` commands do (see
`permissions-and-sandbox.md`): it can read the system, write only in the project and the temporary folders, and has
no network unless the person's settings allow it. An interpreter keeps the rules it started under, so when the person
switches full access on or off during the session, the next call restarts the interpreter under the new rules and
tells the model that its variables are gone. A package that needs to write in your home folder (a cache, say) may
complain inside the sandbox; most fall back to the temporary folder on their own.

### How it works

The interpreter runs a small driver program, written into `python.rs`. Requests go in on standard input as one line
of JSON each. The driver answers on standard output, which it keeps for itself, and points everything the code prints
(Python's own `print`, writes to file descriptors 1 and 2, and programs the code starts) at standard error. Because
the answers travel on their own pipe, nothing the code prints can be mistaken for one: printing JSON, odd control
bytes or anything else is just output. To know where a call's output ends, the driver writes a short mark on standard
error, made from 128 random bits chosen fresh for each call, just before it answers. The code runs in the interpreter's
`__main__` namespace, so classes it defines can be pickled. The interrupt is only acted on while the code is running,
so one that arrives between calls can't upset the driver.

### What it needs

Python 3.8 or later, as `python3`:

- Ubuntu and Debian: `sudo apt install python3`
- Fedora: `sudo dnf install python3`
- Arch: `sudo pacman -S python`

matplotlib is optional, for charts: `sudo apt install python3-matplotlib`, `sudo dnf install python3-matplotlib`,
`sudo pacman -S python-matplotlib`, or `pip install matplotlib` in a virtual environment. When Python isn't installed,
the tool says so and which package to install.

## `serial`

**`serial`** lists, opens, sends to, reads from and closes serial ports: a microcontroller's console, an instrument's
command port, a USB-to-serial adapter. Arguments:

- `action`: `list`, `open`, `send`, `read` or `close`.
- `port`: such as `/dev/ttyUSB0` (or just `ttyUSB0`), or a stable name under `/dev/serial/by-id/`.
- `baud`: the speed, 115200 by default. Standard speeds from 50 to 2,000,000 baud are accepted.
- `data`: what to send.
- `hex`: `data` is hex bytes (`"0d 0a"`, `"0d0a"` and `"0x0d,0x0a"` all work), and what is received is shown as hex,
  16 bytes to a line.
- `newline`: added after `data`: `none` (the default), `"\n"`, `"\r\n"` or `"\r"`.
- `wait_ms`: how long to wait for data, in milliseconds. A `read` waits 1,000 ms by default; a `send` reads the reply
  only when `wait_ms` is given. At most 60,000.
- `max_bytes`: the most bytes one read returns, 16,384 by default and at most 1 MB.

It changes things, so it asks first unless the person's rules allow it, even for `list`. A rule can name the tool
(`serial`) or one port (`serial(/dev/ttyUSB0)`); the port, as given, is what rules match. For `list`, which opens
nothing, rules match the word `list` instead, so `serial(list)` allows listing ports without allowing anything else.

Only real serial devices are opened. Before anything is opened, the port's path is resolved (so a name under
`/dev/serial/by-id/` leads to its device), and it must be a character device directly in `/dev` that the kernel lists
as serial hardware (it has `/sys/class/tty/<name>/device`) or that has a serial port's name: `ttyUSB*`, `ttyACM*`,
`ttyAMA*`, `ttyS*`, `ttyXRUSB*`, `ttyCH343USB*`, `rfcomm*` or `ttyGS*`, each followed by a number. The controlling
terminal (`/dev/tty`), the consoles (`/dev/console`, `/dev/tty1` and so on), pseudo-terminals (`/dev/pts/*`,
`/dev/ptmx`) and every other device are refused. This matters because opening the wrong device does something by
itself: opening the person's own terminal would put it in raw mode and read their keystrokes, and opening
`/dev/watchdog` starts a watchdog that reboots the machine when nobody feeds it.

What each action does:

- **`list`** shows the serial ports there are, without opening any: `/dev/ttyUSB*`, `/dev/ttyACM*`, `/dev/ttyAMA*`,
  `/dev/rfcomm*`, and the `/dev/ttyS*` ports that have real hardware behind them (the kernel creates many that don't),
  plus the stable names under `/dev/serial/by-id/` and the device each leads to. Ports the person isn't allowed to open
  are marked, with how to fix it. It also lists the ports open in this session.
- **`open`** opens a port and sets it up: raw mode (no echo, no line editing, no translation of line ends), the speed
  given, 8 data bits, no parity, one stop bit, no flow control. The port stays open, between calls, until it is closed
  or the session ends. Opening a port that is already open at another speed reopens it at the new one; a speed that
  isn't a standard one is refused first, leaving the open port as it was. The result names the log file (its folder
  is described under The log below).
- **`send`** writes the data, opening the port first if it isn't open yet. With `wait_ms`, it then reads the reply, so
  one call can send a command and see the answer.
- **`read`** returns what arrives: it waits up to `wait_ms` for the first bytes, then keeps reading until nothing has
  come for a tenth of a second, the time is up, or `max_bytes` have arrived. Text is shown as text (a `\r\n` read as a
  line break), with control bytes and bytes that aren't UTF-8 written as escapes such as `\x07`, unless `hex` is set.
- **`close`** closes the port.

Ports are opened without becoming the controlling terminal and without waiting for a modem's carrier signal, and are
locked with `flock`, so two programs that respect the lock (two Betty sessions, or pyserial opened with
`exclusive=True`) can't talk over each other on the same port. Programs that use lock files instead (minicom, screen)
don't see this lock. A device that is unplugged while open is reported as hung up; close the port and open it again
once it is back.

### The log

Every byte sent and received is written to a log, one file per port per session, under
`$XDG_STATE_HOME/betty/serial/` (by default `~/.local/state/betty/serial/`), named after the port and the time the
session started, such as `ttyUSB0-20261220-100405.log`. Each line is one chunk, with the time in UTC to the
millisecond, `>` for bytes sent, `<` for bytes received and `#` for a note (opened, closed), then the bytes: printable
ASCII as it is, every other byte as an escape (`\r`, `\n`, `\t`, `\\`, `\xNN`), so the log shows exactly what went over
the wire even when binary data happens to look like text:

```
2026-12-20T10:04:05.120Z # opened /dev/ttyUSB0 at 115200 baud, 8N1, no flow control
2026-12-20T10:04:05.121Z > AT+GMR\r\n
2026-12-20T10:04:05.180Z < AT version:2.2.0\r\nOK\r\n
```

The log is readable only by its owner, since a device's console can carry passwords. Betty never deletes these logs;
remove old ones when you no longer need them.

### What it needs

Nothing to install: the ports are set up with the system's own terminal calls. Linux only for now; elsewhere the tool
says serial ports aren't supported here.

Your user must be allowed to open the port. Serial devices usually belong to a group: `dialout` on Debian, Ubuntu and
Fedora, `uucp` on Arch. Adding yourself to it is your choice to make, for example `sudo usermod -aG dialout $USER`
(or `uucp` on Arch), and takes effect when you next log in.

The serial tool doesn't run inside the sandbox: it opens the port from Betty itself, which is why it asks first.
