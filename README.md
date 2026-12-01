# TuxVI — Native VIctory Port for Linux (In Development)
[![es](https://img.shields.io/badge/lang-es-red.svg)](https://github.com/AndresSalch/TuxVI/blob/linux-port/README.es.md)

TuxVI is a fork of
[Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD),
based on the original [VIctory](https://github.com/Marvisak/VIctory)
project by Marvisak and its contributors. It is a native Linux port and a
compatibility layer for running the Xbox Series X game binary.

**This repository does not contain any game files, code, or assets.**
You need your own copy of the game. This project is not affiliated with or
endorsed by the game's developer or publisher.

## Fork status

The Linux port is still under active development. The loader, memory and
storage path, graphics backend, audio backend, and input HLE are implemented;
game execution currently stops before the first rendered frame. Tested on a
single machine: Linux x86-64, NVIDIA GeForce RTX 3070, PipeWire, and Vulkan 1.3.

| Component | Status on the Linux test machine |
|------------|-----------------------------------|
| Boot and PE/COFF loading (`victory-loader`) | Working: native PE loader via ELF/mmap, TEB/TLS setup in the GS segment, and TLS callbacks |
| Storage and memory (`victory-hle`) | Working: `memfd`-backed XMem physical pages, `VirtualAlloc`/`VirtualFree` placeholder splitting, and opening all 12 `.rpf` files through DirectStorage |
| Shaders and GPU backend (`victory-shader` + `victory-gpu`) | Unit and GPU test suites pass: RDNA emission to SPIR-V with UBO/SSBO/2D texture sampling and static samplers (218 tests passed); dynamic Vulkan 1.3 rendering, BC1-BC7 textures, storage images, direct swapchain blit, and `PresentX` readback fallback (78 tests passed). Game startup stops before the first frame during an early shader-cache linear arena allocation (`0x144db9277`) |
| Audio (WASAPI backend over PipeWire, with PulseAudio fallback) | Implemented |
| Input (`GameInput` keyboard, mouse, and controller HLE) | Implemented |
| Saves / GDK platform (`XUser` / `XGameSave`) | Implemented: local offline profile and filesystem-backed save containers |

### Changes in this fork compared to upstream

**Platform and PE loader**
- Runs as a native Linux process: an ELF loader maps the game's PE/COFF
  images and configures TEB/TLS state in the GS segment, including TLS
  callbacks.
- Replaces Windows and GDK dependencies with Linux HLE, using `futex` and
  condition variables for synchronization.

**Memory and DirectStorage**
- Uses `memfd`-backed physical memory for XMem pages and Linux mappings for
  the game's virtual memory, including placeholder splitting through
  `VirtualAlloc`/`VirtualFree` HLE.
- DirectStorage opens the game's 12 `.rpf` files through the Linux
  compatibility layer.

**Graphics and shaders**
- Uses `ash` with Vulkan 1.3 instead of DXIL and D3D12; RDNA shader behavior
  is emitted as SPIR-V.
- The GPU backend uses dynamic rendering, deferred command lists, descriptor
  sets, and `PresentX` readback. Shader coverage includes UBO, SSBO, 2D
  texture sampling, and static samplers.

**Audio and input**
- Implements a WASAPI backend over PipeWire (with PulseAudio fallback) and
  GameInput HLE for keyboard, mouse, and controller input.
- Provides a local offline XUser profile and filesystem-backed XGameSave
  containers without Xbox Live or cloud dependencies.

### Running it here

Build and run the Linux port with:

```sh
cargo build -p victory
VICTORY_OUTPUT=1920x1080 VICTORY_RENDER_SCALE=1.0 VICTORY_UPSCALER=6 ./target/debug/victory run --execute --unimplemented zero <path/to/executable>
```

### Known issues

- Game startup stops during an early shader-cache linear arena allocation
  (`0x144db9277`), before rendering any frames.
- Advanced RDNA instructions are still missing, such as UAV image writes and
  dynamic indexing, as well as `BCn` compressed texture formats.
- GDK stubs for `XUser` and `XGameSave` are missing; save games and related
  platform functionality have not yet been implemented.
- `PresentX` currently presents through CPU readback rather than a direct
  copy to the swapchain.

### Credits

- **[VIctory](https://github.com/Marvisak/VIctory)** by Marvisak and its
  contributors is the original project on which this work is based.
  It is distributed under the GPL-3.0-or-later license.
- **[Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD)**
  is the fork from which TuxVI is derived. Incorporated upstream pull request
  contributions are credited in the Git history.
- Development of the Linux port was assisted by
  [Claude Code](https://claude.com/claude-code) and Gemini (Antigravity).

---

| Keys | Controller |
|--------|-------|
| W A S D / I J K L | left / right stick |
| Arrow keys | D-pad |
| Enter, O | A, B |
| Backspace, X, Y | B, X, Y |
| Q / E, Z / C | shoulder buttons, triggers |
| F / H | stick clicks |
| Esc, Tab | Menu, View |

## Commands

```
victory inspect <exe|dll> [--imports] [--exports]
victory census [paths...] [--missing] [--strict]
victory lib-exports <import.lib> [--list]
victory shader-info [paths...] [--verbose] [--disasm]
victory translate [paths...] [--validate] [--pipelines] [--list] [--jobs N]
victory run <exe> [--execute] [--unimplemented trap|zero] [--strict]
            [--console series-x|series-s] [-- <title arguments>]
victory config
```

Logging: `VICTORY_LOG=victory_loader=trace,info` (a release build logs at
the info level and above).

## Debugging

A release build does not include debugging tools. Include them with:

```powershell
cargo build --profile diag -p victory --features diagnostics   # target\diag\victory.exe
```

| Variable | Effect |
|----------|--------|
| `VICTORY_LOG=<target>=debug,...` | debug output and traces |
| `VICTORY_STACKS=20,60` | dump each thread's stack at those seconds |
| `VICTORY_WATCH=<rva>,...` | log a game u32 when it changes |
| `VICTORY_KEYS=30:Enter,35:X` | press keys at those seconds, whether or not the window has focus |
| `VICTORY_CRASH_BREAKPOINTS=1` | adds first-chance exceptions to `crashes.log`, including exceptions a handler may recover from |
| `VICTORY_CRASH_SAVE=<rva>:<len>,...` | saves game memory to the cache directory if a crash occurs |
| `VICTORY_CAPTURE=<dir>` | saves presented frames (powers of two or `VICTORY_CAPTURE_FRAMES=<list>`) |
| `VICTORY_DUMP_TARGETS=1` | together with the two variables above, saves every render target for those frames |
| `VICTORY_D3D12_DEBUG=1` | host debug layer |
| `VICTORY_D3D12_GBV=1` | with the above, GPU-based validation (reports descriptor misuse instead of crashing; slow) |
| `VICTORY_D3D12_DRED=1` | on a GPU crash, reports the affected allocation and in-flight commands |
| `VICTORY_SKIP_PIPELINES=<hash>,...` | skips draws and dispatches, including indirect ones, whose pipeline contains one of the 16-digit shader hashes |
| `VICTORY_GPU_TIMING=1` | with the debug layer, runs and measures each list in a workload separately; logs slow lists and their slowest commands |
| `VICTORY_D3D12_WARP=1` | creates the host device on the software adapter (slow; cannot reset the driver) |
| `VICTORY_SHADER_LOOP_LIMIT=<n>` | limits translated shader loops to `n` iterations per lane instead of 2^20 (uses its own cache entries); if a lower value greatly speeds up world frames, loops reaching the limit are the cause of the slowdown |
| `VICTORY_AUDIO_CAPTURE=<file.wav>` | records audio played by the game (our process only) |
| `VICTORY_XMA_DUMP=<dir>` | saves the context and input of the first 32 XMA voices |

Every build adds unhandled exceptions, panics, and host GPU crashes to
`crashes.log` in the game's data directory.

For a startup breakpoint (`0x80000003`), run the diagnostic build with
`VICTORY_CRASH_BREAKPOINTS=1`. Keep the console output along with the new
entries in `crashes.log`. If a host DLL is rejected, the console output
includes the caller's stack. Rejection is expected for DLLs that are not
allowed by the host policy, including `rpcrt4.dll`.

On Series 1.0.2.1, the absence of `appdata0.rpf` reproduced the breakpoint
at `+0x2237178` before the first window. Restore the file from the same
package and place it next to the game executable. `run --execute` checks
that it can read the RPF9 header before starting this build.

To compare hardware and software rendering, repeat the test with
`VICTORY_D3D12_WARP=1` and check the console for
`host device on the software adapter (WARP)` to confirm that the WARP device
was created. Compare the exception module and offset, stack frames, and
preceding messages across both runs.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
