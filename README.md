# sameframe

Runs Linux (WSL2) Wayland applications as native Windows windows, without copying
their frames. Windows allocates the textures, the applications' frames are rendered
into the same video memory inside WSL, and Windows displays that memory directly.

It is a replacement for the graphical part of WSLg. WSLg can stay enabled: X11 apps,
clipboard and audio still go through it.

## Requirements

- Windows 11 with WSL2, and a GPU with a Direct3D 12 driver.
- Ubuntu 26.04 in WSL (the released Linux binaries are built for it).
- Not supported over Remote Desktop.

Developed on Windows build 26200, kernel `6.18.58.1-microsoft-standard-WSL2`, RTX 3060.

## Install

1. Download `sameframe.exe` from the releases page. It contains everything, including
   the Linux side.
2. Install into WSL:

   ```powershell
   .\sameframe.exe install
   ```

3. Start an application that is installed in WSL (for example `sudo apt install foot`):

   ```powershell
   .\sameframe.exe foot
   ```

Put `sameframe.exe` in a directory on your `PATH` to type just `sameframe`.

If your WSL kernel differs from the prebuilt module's, `sameframe install` builds the
module for it. That takes 20 minutes or more and several GB of disk, once per kernel.
Run `sameframe install` again after a WSL update or after downloading a new release.

## Use

| Command | What it does |
| --- | --- |
| `sameframe <app> [args]` | Runs a Linux app, starting the host in the background if needed |
| `sameframe stop` | Closes every Linux window and the host |
| `sameframe install` | Installs or updates the Linux side |
| `sameframe bench [--uncapped] [--fullscreen]` | Measures frame times and latency, in under 2 s |
| `sameframe doctor` | Checks that sharing and presentation work (run `sameframe stop` first) |
| `sameframe host` | Runs the host in the current console, for debugging |

Options go before the command: `-d <distro>` (default `Ubuntu`), `--xkb-layout L[:V]`,
`--system-mesa` (use the distribution's Mesa for this app), and `--` if the app's name
is one of the commands above.

From a terminal inside WSL, `sameframe-run <app>` works while the host is running.
Apps started from a terminal that was opened with sameframe use it too.

## Games

For native Linux games using OpenGL or OpenGL ES on Wayland:

- A fullscreen game's frames go straight to the screen, skipping the Windows
  compositor, where Windows allows it. `sameframe bench --fullscreen` shows whether it does.
- A game can lock or confine the mouse and read raw mouse movement while its window is
  in front. Alt+Tab frees the mouse.

## Benchmark

```text
sameframe bench: 640x480, D3D12 (NVIDIA GeForce RTX 3060), display 240.0 Hz
                avg    p50    p99    max
frame time     4.16   4.17   4.99   5.27  ms  (240.3 fps, 0 late)
latency        1.97   1.74   5.53   6.26  ms  (commit to Windows compositor, 0 discarded)
screen       0% of frames went straight to the screen
```

- **frame time**: time between frames the app is asked to draw.
- **latency**: from the app's commit until the frame is handed to the Windows
  compositor. The screen shows it at the next refresh.
- **screen**: frames Windows displayed without composing them.

`--fullscreen` measures a fullscreen window. `--uncapped` draws as fast as it can, with
2 ms of CPU and 2 ms of GPU work per frame, like a game without vsync.

## Troubleshooting

- Release builds write no log. To see the host's messages, run `sameframe stop`, then
  `sameframe host` in a console. To see an application's, start it with `sameframe-run`
  in a WSL terminal. Debug builds (`cargo install --debug --path crates/host`) write
  both to `%LOCALAPPDATA%\sameframe\sameframe.log`.
- `sameframe stop`, then `sameframe doctor` names the step that fails.
- An app draws wrongly: try `sameframe --system-mesa <app>` (slower, copies frames).

## How it works

```text
Windows: sameframe.exe                              WSL2: sameframe-compositor
  D3D12 texture -> duplicate into the VM -> token ---> /dev/sameframefd -> fd -> EGLImage
  DirectComposition <- native window <--- present ---- render, wait for the GPU
```

- `sameframefd` is a small kernel module. The stock kernel ignores the message by which
  Windows shares a texture into the VM; the module answers it and turns the token into a
  file descriptor.
- A patched Mesa (`mesa/`, installed to `/opt/sameframe-mesa`) lets applications hand
  GPU buffers to the compositor. The distribution's Mesa is not touched. Apps that draw
  on the CPU work too, with one copy. The app does not wait for its GPU: it sends a
  fence with the buffer, and the compositor waits for it.
- The kernel module and the texture sharing rely on undocumented Windows and kernel
  interfaces, so an update can break them. `sameframe doctor` detects that.

## Not supported

Clipboard sharing with Windows, audio, X11 applications, input methods (IME), touch and
pen, and reconnecting after the host exits. One host runs at a time, for one distribution.

## Build from source

Needs Rust on Windows and inside WSL.

```powershell
cargo install --path crates/host
sameframe install
```

The developer build of `sameframe install` compiles the module, Mesa and the compositor
from this source tree. Released binaries are built only by CI: pushing a `v*` tag
publishes a release.

## Uninstall

In WSL, after `sameframe stop`:

```sh
sudo systemctl disable sameframefd.service
sudo rmmod sameframefd
sudo rm -rf /opt/sameframe /opt/sameframe-mesa /usr/local/lib/sameframefd \
    /usr/local/bin/sameframe-run /etc/systemd/system/sameframefd.service
```

## License

sameframe is licensed under [MIT + No Claude (MITNC-1.0)](LICENSE), a source-available
license (not OSI open source) that grants Anthropic and its affiliates no rights. Two
parts keep their upstream licenses:

- `kmod/sameframefd` is GPL-2.0 (see its `LICENSE`), ported from
  [weaselway/dxgdrm](https://github.com/weaselway/dxgdrm).
- `mesa/` and `crates/compositor/protocols/`, which are built into Mesa, are under
  Mesa's MIT license.
