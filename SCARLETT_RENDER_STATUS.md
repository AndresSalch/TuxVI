# Scarlett Vulkan rendering status

## Latest investigation (loop 3k)

Added direct SPIR-V lowering for GFX10 `v_fmac_f32`, using the prior VGPR
destination as the accumulator, and bumped the shader translator cache version
to `10`. The latest capture exposed a separate null-vtable dereference during
refcount cleanup at `0x14525fc69`; a narrowly guarded recovery now matches only
SIGSEGV at that RIP/address 0 with `RAX=0`, `RDI != 0`, `RCX=RDI`, and `RDX=1`,
then resumes at the existing cleanup-and-return sequence.

### Latest verification

- `cargo test -p victory-loader -p victory-shader -p victory-gpu`: **54 loader,
  237 shader, and 100 GPU tests passed**; 2 shader and 1 GPU tests ignored.
- `cargo build --release -p victory --message-format=short`: succeeded.
- 20-second capture: `/tmp/v_spirv_loop3k.log` (exit `124` from the timeout;
  no first-chance signals after the new recovery).
- Capture reached frame 128 with `draws=192, drawn=128, dispatches=64,
  dispatched=64`. The same 388-byte VS and 188-byte PS payloads remain
  rejected; `SPIR-V translation skipped` was logged twice.
- Frame 16 probe: the presentation source and last-rendered target were both
  1920x1080 `R8G8B8A8_UNORM`, each with 8,294,400 bytes and **0 non-zero
  bytes**; both center pixels were `[0, 0, 0, 0]`. The compute UAV had 1
  non-zero byte, but its center pixel was also `[0, 0, 0, 0]`.
- Draw state for the two native shader pairs had a full 1920x1080 viewport and
  scissor, culling disabled, depth testing disabled, blending disabled, and
  RGBA color writes enabled; the black output is not explained by those
  dynamic states.

**The rendering goal remains unmet:** the title reaches frame 128 without
signals and all compute dispatches are counted as executed, but 64 of 192
draws are still skipped, shader fallbacks/unmapped inputs remain, and the
presented target is black.

## Latest verified change

The GDK compute-pipeline descriptor at device slot `0x218` contains a root
signature followed by four pointer/length pairs: packet, hash, GFX10 code, and
metadata. The Linux reader was requesting only eight qwords, so the metadata
length (the ninth qword) was unavailable and the descriptor could not be
assembled. It now reads all nine qwords, validates the observed sizes and
metadata header, wraps the four sections in FSPX, and submits that container
through the existing compute-pipeline path. `translate_spirv` now accepts
standalone FSPX, and the shader translator cache version is `3`.

Focused tests cover both construction/parsing of the GDK FSPX descriptor and
translation of a standalone FSPX compute program.

## Verification

- `cargo test -p victory-shader -p victory-gpu`: **229 shader tests passed,
  2 ignored; 100 GPU tests passed, 1 ignored**.
- `cargo build --release -p victory --message-format=short`: succeeded.
- 20-second live capture: `/tmp/v_spirv_loop2.log` (exit `124` from the
  expected timeout; no `REAL FIRST-CHANCE` signal).
- The capture logged `assembled GDK compute shader as FSPX` with a 984-byte
  container. By frame 128 the counters were
  `draws=192 drawn=128 dispatches=64 dispatched=64`.

## Still unresolved

The rendering goal is **not met**. At frame 16, the presentation source and
last-rendered target were both 1920x1080 `R8G8B8A8_UNORM`, each with 8,294,400
readback bytes and **0 non-zero bytes**; both center pixels were
`[0, 0, 0, 0]`. The swapchain extent was `(933, 1004)`.

Remaining shader blockers in the same capture:

- 64 of 192 draws were not executed because shader payloads
  `78f42fb956e32cd6` (388-byte VS) and `1421a44b32270d9f` (188-byte PS) are
  not DXBC/FSPX containers and are still rejected by the DXBC parser.
- Translated VS/PS/CS shaders still report unmapped inputs and unresolved
  outputs. VS `58d926085fca4999` also reports an unsupported
  `s_swappc_b64` at code offset `0x18`.
- Consequently, the 64 successful compute dispatches and 128 executed draws
  do not yet produce non-black pixels. The required zero-fallback,
  zero-error, non-black capture has not been achieved.

## Latest investigation (loop 12)

The emitter now initializes ABI-unmapped VGPRs to deterministic zero without
reporting them as unresolved: GFX10 registers absent from stage-I/O metadata
are undefined on entry. A focused test covers this case. Frame-16 draw logging
also records the first 64 bytes of bound buffer descriptors and nonzero root
views, allowing the buffer contents used by the active shaders to be checked.

The previously rejected 388-byte VS payload is **not a GFX10 instruction
stream**: its first dword is `0x4005D808` and its following kind is `4`, the
header/layout signature of a GDK graphics-state register block (the known
vertex layout has a 380-byte fixed portion; see the public
[GDK graphics-state parser](https://github.com/ThatRecompDev/five-star-recomp/blob/main/src/FiveStar.Shaders/Cache/GraphicsStateParser.cs)).
The pipeline reader currently
passes this block to the DXBC shader parser as vertex bytecode. At this point the 188-byte field had an unrecognized header
(`effe3514...`) and contained `POSITION`/`COLOR` strings; the newer ABI
investigation below identifies that field as input-layout metadata, not pixel
shader bytecode. The 388-byte field remains fixed-function state rather than
shader bytecode. The actual cached shader slots still need stage-aware
translation.

### Latest verification and capture

- `cargo test -p victory-loader -p victory-shader -p victory-gpu`: **56 loader,
  243 shader, and 100 GPU tests passed**; 2 shader and 1 GPU tests ignored.
- `cargo build --release -p victory --message-format=short`: succeeded.
- 20-second capture: `/tmp/v_spirv_loop12.log` (expected timeout exit `124`).
  It reached frame 128 with `draws=192, drawn=128, dispatches=64,
  dispatched=64`. There were no `REAL FIRST-CHANCE` signals and no unmapped
  diagnostics. The two active Frame-16 shader pairs reported empty VS/PS
  `fallback_instructions`; two other shaders still logged “not a DXBC
  container,” followed by a skipped draw.
- The active draws use a full 1920x1080 viewport/scissor, no culling, no depth
  test, no blending, and RGBA writes. The vertex-buffer draw has a 24-byte
  stride and begins with `[-1.0, 1.0, 0.0, 1.0]` position/color data.
- Its 96-byte uniform buffer is entirely zero. The active PS loads four
  dwords at byte offset 32 and multiplies interpolated color channels; this
  is consistent with the observed black RGB, but whether the zero buffer is
  intended or reflects an incorrect descriptor/resource mapping is unresolved.
- Frame-16 render-target probes remain alpha-only: 1,036,800 nonzero bytes
  (one alpha byte per pixel), center `[0, 0, 0, 255]`. Presentation still uses
  the last-rendered-target fallback, while the nominal presentation resource
  has 0 nonzero bytes and center `[0, 0, 0, 0]`. Swapchain extent is
  `(933, 1004)`.

**The rendering goal remains unmet.** The pipeline state is not visibly
clipping or suppressing the draws; RGB output, the unknown PSO payload formats,
and presentation from a non-black source still need resolution.

## Latest investigation (loop 6: slot and buffer tracing)

The current 20-second capture is `/tmp/v_spirv_loop6.log`. It timed out as
requested with exit 124, reached frame 32, and reported no first-chance signals:
`draws=48, drawn=32, dispatches=16, dispatched=16`. At frame 16, the rendered
target still has 1,036,800 nonzero bytes, center `[0, 0, 0, 255]`. The nominal
Present plane has zero nonzero bytes, but the existing black-plane fallback
selects the rendered target (`direct_presented=true`). Presentation routing is
therefore already selecting the nonzero rendered resource; the black RGB is
upstream of presentation.

The 96-byte CBV is resolved to the guest address supplied by its descriptor,
and Vulkan imports that exact pointer and 96-byte range. The frame-16 buffer
snapshot is all zero, so the zero data is present before Vulkan descriptor
upload; the capture does not establish whether the title left that address
zero or supplied the wrong address. No Map/Unmap or GDK memory-copy event was
logged in this capture. Do not copy adjacent bytes or synthesize shader
constants without proving the descriptor and command semantics.

The skipped graphics pipelines have a verified ABI/layout bug. Game binary
disassembly at `0x142477578` calls device vtable slot `0x1c8`; the live ABI
snapshot confirms its description is the GDK cached-graphics record, not a
desktop `D3D12_GRAPHICS_PIPELINE_STATE_DESC`:

- `+0x00`: root signature; `+0x08`: state range (388 bytes here, version
  `0x4005D808`, kind 4; 380-byte fixed vertex-state portion plus tail).
- `+0x18`: input-layout metadata (188 bytes here; this is not pixel-shader
  bytecode).
- `+0x28`: seven 32-byte slots, each with code and shader-metadata ranges.
  Slots 0, 1, and 2 are pixel, vertex, and mesh; 3-5 are unused; slot 6 is a
  fetch shader.

The current Linux handler calls `pipeline::create_graphics`, which interprets
the state and input-layout ranges as VS and PS bytecode and reads a desktop
input-layout field at `desc + 536`, outside this 0x108-byte GDK record. This
explains the 388/188-byte DXBC parse failures. The 188-byte payload should be
corrected in earlier notes from “PS payload” to “input-layout metadata.”
Although the record layout is now established from the captured call and its
field ranges, cached slot code and metadata still need stage-aware parsing and
translation before those draws can run.

Verification on the current tree: `cargo test -p victory-loader -p
victory-shader -p victory-gpu` passed (56 loader, 243 shader, 102 GPU tests;
2 shader and 1 GPU tests ignored), and `cargo build --release -p victory
--message-format=short` succeeded. The rendering goal remains unmet: this
capture stopped at frame 32, RGB is still zero, and not all draws execute.
