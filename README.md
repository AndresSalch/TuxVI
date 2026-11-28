# TuxVI

TuxVI is a Linux port and compatibility layer focused on booting and running Grand Theft Auto VI (Xbox Series X / Scarlett build) natively on Linux.

## Project Overview

TuxVI aims to run the Xbox Series X title binary natively on Linux without full-system virtualization. The compatibility layer is built around several key components:

### PE / DLL Loader & Runtime (victory-loader)
- **PE / DLL Mapping**: Maps Windows/Xbox PE images.
- **Import Resolution**: Resolves imports for PE files.
- **TLS/TEB Setup**: Sets up TLS and TEB for PE files.
- **MSVC C++11 Magic Statics**: Handles MSVC C++11 magic statics.
- **Linux Signal/Stack Handling**: Provides Linux signal and stack handling.

### High-Level Emulation (victory-hle)
- **Linux Implementations**: Provides Linux implementations of Win32, UCRT, synchronization, file I/O, threading, networking/HTTP stubs, and Xbox GDK runtime APIs.

### Graphics & Presentation (victory-gpu)
- **D3D12 / DXGI Translation**: Translates D3D12 / DXGI to Vulkan (ash) and presents graphics on native Wayland/X11 windows (winit).

## Prerequisites & Build Instructions

### Dependencies
- **Rust Toolchain**: Ensure you have the Rust toolchain installed.
- **Vulkan Drivers/Headers**: Install Vulkan drivers and headers.
- **Wayland/X11 Development Libraries**: Install Wayland and X11 development libraries.

### Build Commands
```sh
git clone https://github.com/avatarmanz/TuxVI
cd TuxVI
cargo build --locked --profile diag -p victory --features diagnostics
scripts/play.ps1 -Exe <path of your copy's executable>
```

## Usage

To run TuxVI with a locally supplied title directory, use the following command:
```sh
scripts/play.ps1 -Exe <path of your copy's executable>
```

### Environment Variables
- **RUST_LOG**: Set the logging level (e.g., `RUST_LOG=debug`).
- **DISPLAY**: Override the display (e.g., `DISPLAY=:0`).

## Current Status & Roadmap

### Working Features
- PE loading
- TLS/threading
- .rpf asset I/O
- D3D12 virtual memory and device/DXGI initialization

### In Progress
- Render target/swapchain bring-up
- First frame presentation

## Legal / Disclaimer

TuxVI contains no copyrighted game assets or proprietary binaries and requires users to supply their own legally obtained files.
