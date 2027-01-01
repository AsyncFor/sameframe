# sameframe: notes for coding agents

Linux Wayland apps in native Windows windows, sharing GPU textures instead of copying
frames. `README.md` has the user view.

## Layout

| Path | Runs on | What |
| --- | --- | --- |
| `crates/host` | Windows | `sameframe.exe`: CLI, windows, D3D, presentation, input, `install`, `doctor` |
| `crates/compositor` | WSL | Smithay compositor rendering into the host's textures |
| `crates/bench` | WSL | `sameframe bench` client |
| `crates/protocol` | both | Messages between host and compositor (postcard over a Hyper-V socket) |
| `kmod/sameframefd` | WSL kernel | `/dev/sameframefd`: token to dxg resource fd (GPL-2.0) |
| `mesa/` | WSL | Patches against `mesa-26.0.8` |
| `scripts/guest` | WSL | Build, install and launch scripts |
| `.github/workflows/ci.yml` | CI | Builds everything; `v*` tags release |

Every source file starts with a `//!` line saying what it owns.

## Build and check

Windows (the default workspace members are `protocol` and `host`):

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo install --path crates/host
```

WSL (`compositor` and `bench` only build on Linux). Keep the target directory off the
Windows drive:

```sh
CARGO_TARGET_DIR=$HOME/.cache/sameframe/target \
  cargo clippy -p sameframe-compositor -p sameframe-bench --all-targets -- -D warnings
```

## Verify

`sameframe install` updates WSL from the source tree. Then, in order of scope:

1. `sameframe doctor --stage claim`: the kernel module (needs `sameframe stop` first).
2. `sameframe doctor`: presentation, pixel contents, 300 frames with a reallocation.
3. `sameframe bench`, `bench --uncapped` and `bench --fullscreen`: end to end, under 2 s
   each. Compare before and after for performance work.
4. A real app: `sameframe weston-simple-egl`; the output says `client buffer: dmabuf`.

Only debug builds of the host write `%LOCALAPPDATA%\sameframe\sameframe.log`
(`cargo install --debug --path crates/host`). With a release build, run
`sameframe host` in a console, redirected to a file if needed.

## Rules

- Do not run `sameframe install` or `install.sh` while something else builds or starts
  the host: a half-updated compositor fails with protocol errors.
- The developer's desktop is in use. Do not send synthetic input, take focus or capture
  the whole screen. Capture and message only sameframe's own windows.
- A change to `ToHost`/`ToGuest` bumps `VERSION` in `crates/protocol`. Host and compositor
  are always installed together.
- No binaries in git. Releases come from CI only: bump `version` in `Cargo.toml`, push,
  wait for green, then push the tag `vX.Y.Z`.
- Shell scripts, patches and C sources use LF (`.gitattributes`).

## Invariants

Host:

- The window procedure re-enters: hold no `RefCell` borrow across a Win32 call.
- Other threads wake the UI thread with `PostMessageW` to the message-only window, never
  `PostThreadMessageW`: modal move and resize loops drop thread messages.
- The D3D11 device is single threaded: touch it on the UI thread only. Texture creation
  and `D3DKMTDuplicateHandle` (blocks up to 5 s) run on the allocation worker.
- Clip the cursor only while the window is in front; `WM_KILLFOCUS` releases it without
  waiting for the guest.

Compositor:

- Never wait for the GPU on the event loop; the fence thread does.
- A host buffer is busy from rendering until `Released`. Client buffers sampled by a
  frame are held until the GPU is done.
- `protocols/sameframe-sync-v1.xml` is compiled into Mesa too (patch 0003).

Kernel module:

- Call dxgkrnl symbols through `static_call` (IBT forbids indirect calls into them).
- It must be built with the kernel.org gcc 13.2.0 toolchain, or the kernel rejects the
  symbol CRCs (`build-kmod.sh` fetches it).
- Do not install under `/lib/modules`: on WSL it is an overlay that loses writes.

## CI and releases

- `KERNEL_RELEASE` in `ci.yml` selects the prebuilt module's kernel. Update it when WSL
  ships a new kernel, and add that kernel's CRCs (below). Without them every build
  compiles the whole kernel, about an hour on a hosted runner.
- `kmod/symvers/<release>.symvers` holds the CRCs of the symbols the module imports. To
  make one, run `build-kmod.sh` on that kernel without the file, then in WSL:
  ```sh
  work=~/.cache/sameframe/kmod
  modprobe --dump-modversions $work/module/sameframefd.ko |
    awk 'NR == FNR { used[$2]; next } $2 in used' - $work/linux-msft-wsl-*/Module.symvers \
    >kmod/symvers/$(uname -r).symvers
  ```
  A module that starts importing a new symbol fails with `undefined!`: regenerate the file.
- Mesa is cached by its patches and build script.
- Do not add a `concurrency` group that cancels runs.
- A release is one `sameframe.exe` with a tarball of `scripts/guest`, `kmod` and
  `prebuilt/` appended, followed by its length and `SFBUNDLE`
  (`crates/host/src/install.rs`).
