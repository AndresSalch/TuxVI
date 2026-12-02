//! Pipeline states. Both descriptions start as on PC: the root signature,
//! then the shader stages (five for graphics, one for compute); streams
//! carry the rest of the graphics state as subobjects of the standard
//! types.
//!
//! Host pipelines are made on a pipeline's first draw, not at creation:
//! The title creates some 60,000 pipelines in its first 20
//! seconds and draws with a few dozen (decision 0007, step 3). Shader
//! containers are shared by content hash and translated once, on first
//! use (decision 0003).
//!
//! shortcut: only vertex plus pixel pipelines from streams and compute
//! pipelines get host pipelines; mesh, tessellation and geometry stages,
//! and the plain graphics description, keep their containers only. The 32-byte
//! packet after the header stays zero: titles only copy it inline, which
//! our null command-list limits keep from running.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::{Arc, Mutex, OnceLock};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, PIPELINE, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const PIPELINE_IIDS: [Iid; 4] = [
    guid(
        0x765a30f3,
        0xf624,
        0x4c6f,
        [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
pub(crate) struct Bytecode {
    code: *const u8,
    size: usize,
}

#[repr(C)]
pub(crate) struct GraphicsHead {
    root: This,
    /// Vertex, pixel, domain, hull, geometry.
    stages: [Bytecode; 5],
}

#[repr(C)]
pub(crate) struct ComputeHead {
    root: This,
    stage: Bytecode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InputElement {
    pub(crate) location: u32,
    pub(crate) slot: u32,
    pub(crate) offset: u32,
    pub(crate) format: u32,
    pub(crate) per_instance: bool,
    pub(crate) step_rate: u32,
}

#[cfg(not(windows))]
#[repr(C)]
#[derive(Clone, Copy)]
struct RawInputLayout {
    elements: *const RawInputElement,
    count: u32,
}

#[cfg(not(windows))]
#[repr(C)]
#[derive(Clone, Copy)]
struct RawInputElement {
    semantic_name: *const i8,
    semantic_index: u32,
    format: i32,
    slot: u32,
    aligned_offset: u32,
    classification: i32,
    step_rate: u32,
}

#[cfg(not(windows))]
unsafe fn read_input_layout(layout: *const RawInputLayout) -> Option<Vec<InputElement>> {
    if layout.is_null() {
        return Some(Vec::new());
    }
    // SAFETY: the title passes a layout descriptor.
    let layout = unsafe { layout.read_unaligned() };
    if layout.count == 0 {
        return Some(Vec::new());
    }
    if layout.count > 32 || layout.elements.is_null() {
        return None;
    }
    // SAFETY: the title passes `count` input-element descriptions.
    let raw = unsafe { std::slice::from_raw_parts(layout.elements, layout.count as usize) };
    let mut next = [0u32; 32];
    raw.iter()
        .enumerate()
        .map(|(location, element)| {
            if element.slot >= 32 || !matches!(element.classification, 0 | 1) {
                return None;
            }
            let format = crate::resource::pc_format(element.format as u32);
            let bytes = u32::try_from(crate::resource::element(format)?.0).ok()?;
            let offset = if element.aligned_offset == u32::MAX {
                next[element.slot as usize].checked_next_multiple_of(bytes.clamp(1, 4))?
            } else {
                element.aligned_offset
            };
            next[element.slot as usize] = offset.checked_add(bytes)?;
            Some(InputElement {
                location: location as u32,
                slot: element.slot,
                offset,
                format,
                per_instance: element.classification == 1,
                step_rate: element.step_rate,
            })
        })
        .collect()
}

/// A shader container a title passed, shared by every pipeline with the
/// same bytes.
pub(crate) struct Shader {
    pub(crate) stage: &'static str,
    /// The first 8 bytes of its BLAKE3, as logged.
    pub(crate) hash: String,
    container: Vec<u8>,
    /// Its part in the stand-in for the indirect light.
    #[cfg(windows)]
    pub(crate) ambient: Option<crate::ambient::Role>,
    /// Its part in the light probe (`crate::lightprobe`).
    #[cfg(windows)]
    pub(crate) probe: Option<crate::lightprobe::Role>,
    #[cfg(windows)]
    translated: OnceLock<Option<Translated>>,
    #[cfg(not(windows))]
    spirv: OnceLock<Option<victory_shader::emit::spirv::SpirvShader>>,
}
#[cfg(not(windows))]
impl Shader {
    pub(crate) fn spirv(&self) -> Option<&victory_shader::emit::spirv::SpirvShader> {
        self.spirv
            .get_or_init(|| match crate::spirv_cache::spirv_shader(&self.container) {
                Ok(spv) => {
                    if !spv.fallback_instructions.is_empty() {
                        let native = native_shader_diagnostics(&self.container, self.stage);
                        tracing::warn!(
                            stage = self.stage,
                            hash = %self.hash,
                            fallback_instructions = ?spv.fallback_instructions,
                            native_programs = ?native,
                            "SPIR-V shader has fallback instructions or unresolved values"
                        );
                    }
                    Some(spv)
                }
                Err(e) => {
                    let prefix = self
                        .container
                        .iter()
                        .take(128)
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>();
                    tracing::warn!(
                        stage = self.stage,
                        hash = %self.hash,
                        size = self.container.len(),
                        prefix = %prefix,
                        error = %e,
                        "SPIR-V translation skipped"
                    );
                    None
                }
            })
            .as_ref()
    }
}

#[cfg(not(windows))]
fn native_shader_diagnostics(
    container: &[u8],
    stage: &str,
) -> Option<Vec<(victory_shader::HwStage, String, Vec<String>)>> {
    use victory_shader::{Container, FourCC};

    let programs = if container.starts_with(b"FSPX") {
        victory_shader::native_programs(container).ok()?
    } else {
        let container = Container::parse(container).ok()?;
        let part = container.part(FourCC::DXIL).or(container.part(FourCC::ACCC))?;
        victory_shader::native_programs(part.data).ok()?
    };
    let stage = match stage {
        "vertex" => victory_shader::HwStage::Vs,
        "pixel" => victory_shader::HwStage::Ps,
        "compute" => victory_shader::HwStage::Cs,
        _ => return None,
    };
    Some(
        programs
            .into_iter()
            .filter(|program| program.stage == stage)
            .map(|program| {
                let words = program
                    .code
                    .chunks_exact(4)
                    .take(16)
                    .map(|word| {
                        format!(
                            "{:#010x}",
                            u32::from_le_bytes(word.try_into().expect("4-byte chunk"))
                        )
                    })
                    .collect();
                let metadata = match victory_shader::spill::build(&program) {
                    Ok(ir) => {
                        let raised = victory_shader::io::raise(&ir, &program);
                        let export_defs = raised.as_ref().map(|io| {
                            io.exports
                                .iter()
                                .map(|export| {
                                    (
                                        export.target,
                                        export.values.map(|value| {
                                            value.map(|value| {
                                                let instruction = ir
                                                    .blocks
                                                    .iter()
                                                    .flat_map(|block| &block.insts)
                                                    .find(|inst| {
                                                        inst.writes
                                                            .iter()
                                                            .any(|&(_, written)| written == value)
                                                    })
                                                    .map(|inst| {
                                                        format!(
                                                            "inst offset={:#x} name={} fields={:?}",
                                                            inst.machine.offset,
                                                            inst.name(),
                                                            inst.fields
                                                        )
                                                    });
                                                let definition = instruction.or_else(|| {
                                                    ir.blocks.iter().enumerate().find_map(
                                                        |(block_index, block)| {
                                                            block.phis.iter().find_map(|phi| {
                                                                (phi.value == value).then(|| {
                                                                    format!(
                                                                        "phi block={block_index} offset={:#x} reg={:?} args={:?}",
                                                                        block.offset,
                                                                        phi.reg,
                                                                        phi.args
                                                                    )
                                                                })
                                                            })
                                                        },
                                                    )
                                                });
                                                (value, definition)
                                            })
                                        }),
                                    )
                                })
                                .collect::<Vec<_>>()
                        });
                        let blocks = ir
                            .blocks
                            .iter()
                            .map(|block| {
                                (
                                    block.offset,
                                    &block.preds,
                                    &block.phis,
                                    block.exit,
                                    block
                                        .insts
                                        .iter()
                                        .map(|inst| {
                                            (
                                                inst.machine.offset,
                                                inst.name(),
                                                &inst.fields,
                                                &inst.reads,
                                                &inst.writes,
                                            )
                                        })
                                        .collect::<Vec<_>>(),
                                )
                            })
                            .collect::<Vec<_>>();
                        let input_uses = ir
                            .inputs
                            .iter()
                            .map(|(register, value)| {
                                let uses: Vec<_> = ir
                                    .blocks
                                    .iter()
                                    .flat_map(|block| &block.insts)
                                    .filter(|inst| {
                                        inst.reads.iter().any(|&(_, read)| read == *value)
                                    })
                                    .map(|inst| {
                                        (
                                            inst.machine.offset,
                                            inst.name(),
                                            format!("{:?}", inst.fields),
                                        )
                                    })
                                    .collect();
                                (*register, *value, uses)
                            })
                            .collect::<Vec<_>>();
                        if program.stage == victory_shader::HwStage::Cs {
                            let input_uses = ir
                                .inputs
                                .iter()
                                .map(|(register, value)| {
                                    let uses: Vec<_> = ir
                                        .blocks
                                        .iter()
                                        .flat_map(|block| &block.insts)
                                        .filter(|inst| {
                                            inst.reads.iter().any(|&(_, read)| read == *value)
                                        })
                                        .map(|inst| (inst.machine.offset, inst.name()))
                                        .collect();
                                    (*register, *value, uses)
                                })
                                .collect::<Vec<_>>();
                            format!(
                                "stage_io={:?} root_layout={:?} ir_inputs={:?} ir_input_uses={input_uses:?}",
                                program.io, program.layout, ir.inputs
                            )
                        } else {
                            format!(
                                "stage_io={:?} root_layout={:?} ir_inputs={:?} blocks={blocks:?} ir_input_uses={input_uses:?} raised_io={raised:?} export_defs={export_defs:?}",
                                program.io, program.layout, ir.inputs
                            )
                        }
                    }
                    Err(error) => format!("IR build error: {error}"),
                };
                (program.stage, metadata, words)
            })
            .collect(),
    )
}

impl std::fmt::Debug for Shader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.stage, self.hash)
    }
}

/// Every container seen, by full content hash.
static SHADERS: Mutex<Option<HashMap<[u8; 32], Arc<Shader>>>> = Mutex::new(None);

/// For the memory lines: containers kept and their bytes, translations
/// kept and the bytes of their host code. None of them is ever let go.
static KEPT: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the shader table and the pipeline library keep in memory:
/// containers and their bytes, translations and their bytes, the bytes of
/// the library's file (kept whole while the library lives) and what its
/// last save wrote.
#[cfg(windows)]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn kept() -> [u64; 7] {
    use std::sync::atomic::Ordering::Relaxed;
    [
        KEPT[0].load(Relaxed),
        KEPT[1].load(Relaxed),
        KEPT[2].load(Relaxed),
        KEPT[3].load(Relaxed),
        library::BLOB.load(Relaxed),
        library::SAVED.load(Relaxed),
        library::TRIMMED_BYTES.load(Relaxed),
    ]
}

/// The shared container for `bytes`.
fn shader(stage: &'static str, bytes: &[u8]) -> Arc<Shader> {
    let full = blake3::hash(bytes);
    let mut shaders = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    shaders
        .get_or_insert_with(HashMap::new)
        .entry(*full.as_bytes())
        .or_insert_with(|| {
            KEPT[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[1].fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            Arc::new(Shader {
                stage,
                hash: full.to_hex()[..16].to_owned(),
                container: bytes.to_vec(),
                #[cfg(windows)]
                ambient: (stage == "compute")
                    .then(|| crate::ambient::role(bytes))
                    .flatten(),
                #[cfg(windows)]
                probe: crate::lightprobe::on()
                    .then(|| crate::lightprobe::role(bytes))
                    .flatten(),
                #[cfg(windows)]
                translated: OnceLock::new(),
                #[cfg(not(windows))]
                spirv: OnceLock::new(),
            })
        })
        .clone()
}

/// A translated shader and the console resources its code reads.
#[cfg(windows)]
pub(crate) struct Translated {
    pub(crate) host: victory_shader::emit::HostShader,
    /// A compute program's threads in a group.
    pub(crate) threads: Option<[u32; 3]>,
    pub(crate) used: Vec<victory_shader::UsedResource>,
    pub(crate) tables: crate::draw::TablePlan,
    /// Whether the shader's code can store to buffer memory ([`stores`]);
    /// true when its code is not known.
    pub(crate) stores: bool,
    /// Whether it can store through raw addresses ([`stores_by_address`]).
    pub(crate) stores_by_address: bool,
    /// Whether it stores through a view it picks from the heap by an index,
    /// once asked (`crate::picked`).
    pub(crate) picks: std::sync::atomic::AtomicU8,
}

#[cfg(windows)]
impl Shader {
    /// The translation, made on first use; a shader that does not
    /// translate is logged once.
    pub(crate) fn translated(&self) -> Option<&Translated> {
        self.translated
            .get_or_init(|| {
                let done = {
                    let _translation = crate::timeline::span("pipeline: translate a shader");
                    translate(&self.container)
                };
                // `VICTORY_SHADER_SAVE=<dir>`: each shader as the title gave it (`.cdxil`) and as
                // translated (`.dxil`), by the hash crash reports name it with
                if let Some(dir) = std::env::var_os("VICTORY_SHADER_SAVE") {
                    let dir = std::path::PathBuf::from(dir);
                    let _ = std::fs::create_dir_all(&dir);
                    let stem = format!("{}.{}", self.hash, self.stage);
                    let _ = std::fs::write(dir.join(format!("{stem}.cdxil")), &self.container);
                    if let Ok(t) = &done {
                        let _ = std::fs::write(dir.join(format!("{stem}.dxil")), &t.host.dxil);
                    }
                }
                if let Ok(t) = &done {
                    KEPT[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    KEPT[3].fetch_add(
                        t.host.dxil.len() as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                match &done {
                    Ok(t) => tracing::info!(
                        stage = self.stage,
                        hash = %self.hash,
                        user_data = t.host.user_data.len(),
                        samplers = t.host.samplers.len(),
                        "shader translated"
                    ),
                    Err(e) => tracing::warn!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader does not translate; its pipelines' draws are dropped"
                    ),
                }
                done.ok()
            })
            .as_ref()
    }
}

#[cfg(windows)]
impl Shader {
    /// The console programs of the container; `None` if they are not known.
    pub(crate) fn programs(&self) -> Option<Vec<victory_shader::NativeProgram>> {
        use victory_shader::{Container, FourCC};
        let c = Container::parse(&self.container).ok()?;
        let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))?;
        victory_shader::native_programs(part.data).ok()
    }
}

#[cfg(windows)]
fn translate(container: &[u8]) -> Result<Translated, String> {
    use victory_shader::{Container, FourCC, HwStage};
    // The translation depends on it (a view index past a capped heap).
    crate::descriptor::host::probe_view_limit();
    let c = Container::parse(container).map_err(|e| e.to_string())?;
    let programs = match c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)) {
        Some(part) => victory_shader::native_programs(part.data).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let host = crate::shader_cache::host_shader(container)?;
    let stores = programs.is_empty() || programs.iter().any(stores);
    let threads = programs.iter().find_map(|p| match &p.io {
        victory_shader::native::StageIo::Cs(cs) if cs.threads.iter().all(|&n| n > 0) => {
            Some(cs.threads)
        }
        _ => None,
    });
    let stores_by_address = programs.is_empty() || programs.iter().any(stores_by_address);
    let used = programs
        .into_iter()
        .find(|p| {
            matches!(
                p.stage,
                HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs
            )
        })
        .map(|p| p.used)
        .unwrap_or_default();
    let tables = crate::draw::TablePlan::new(&used, &host.root_indexed_views);
    Ok(Translated {
        host,
        threads,
        used,
        tables,
        stores,
        stores_by_address,
        picks: Default::default(),
    })
}

/// The compute pipelines of the console's ray-tracing structure builder
/// (`XboxBvhBuilder.dll`; its programs are the ones with a spilled
/// user-data table) run **all or none**. Its stages feed each other
/// through memory: a stage that runs on what a dropped stage never wrote
/// computes its store offsets from garbage. The structures lie in plain
/// title memory, between the title's own objects, and a root view has no
/// size, so those stores land on the neighbours (run 98, with 14 of 35
/// stages translated: the title died within a second of the first builder
/// submission, on pointers that had become bounding-box bit patterns).
///
/// So a builder dispatch runs only while every builder pipeline the title
/// has created has a host pipeline; the first builder dispatch makes them
/// all on the spot instead of over the next frames (a stage "still being
/// made" would be a dropped stage). While one cannot be made the builder
/// is off; it is looked at again when the title creates another. A stage
/// that could not be bound stops the stages after it for the rest of that
/// frame and the next ([`builder_rests`]); it turned the builder off for the
/// rest of the run at first.
///
/// shortcut: and only with `VICTORY_BVH_BUILDER=1`, until a run has shown
/// the whole builder and the host side of title memory by address
/// (`memory.rs`) working on a card; nothing reads the structures before
/// the programs that walk them translate.
#[cfg(windows)]
struct Builder {
    pipelines: Vec<Arc<make::Pending>>,
    /// Every one of `pipelines` has a host pipeline.
    whole: bool,
    /// One could not be made, of so many (0: none).
    off: usize,
    /// No stage runs before this frame.
    rests: u64,
}

#[cfg(windows)]
static BUILDER: Mutex<Builder> = Mutex::new(Builder {
    pipelines: Vec::new(),
    whole: false,
    off: 0,
    rests: 0,
});

/// Whether `shaders` are a pipeline of the structure builder.
#[cfg(windows)]
fn of_builder(shaders: &[Arc<Shader>]) -> bool {
    use victory_shader::{Container, FourCC};
    let [shader] = shaders else { return false };
    if shader.stage != "compute" {
        return false;
    }
    let Ok(c) = Container::parse(&shader.container) else {
        return false;
    };
    c.part(FourCC::DXIL)
        .and_then(|part| victory_shader::native_programs(part.data).ok())
        .is_some_and(|programs| programs.iter().any(victory_shader::spill::is_spilled))
}

/// `VICTORY_BVH_QUARANTINE=1`: what the structure builder's stages store
/// stays in the host's copies and is not copied back into title memory. A
/// check for a first run of the whole builder: a stage that stores where
/// it should not can then not reach the title's own objects (run 98), and
/// the programs that walk the structures read the host's copies anyway.
/// shortcut: not a way to run: the title also reads results back (sizes,
/// counters) and gets none, and a copy's pages are overwritten from title
/// memory when the title writes them.
#[cfg(windows)]
pub(crate) fn builder_quarantined(this: This) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    is_builder(this)
        && *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_QUARANTINE").is_some_and(|v| v == "1"))
}

/// Whether the title's pipeline `this` is one of the structure builder's.
#[cfg(windows)]
pub(crate) fn is_builder(this: This) -> bool {
    !this.is_null() && pipeline(this).builder
}

/// A stage of the builder was dropped after all: none runs for the rest of
/// this frame and the next (what it fed is not there).
#[cfg(windows)]
pub(crate) fn builder_rests(why: &'static str) {
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    b.rests = crate::frame::current() + 2;
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
        tracing::warn!(
            why,
            "the ray-tracing structure builder rests for this frame and the next: its stages run all or none"
        );
    }
}

/// At a dispatch of a builder pipeline: whether the builder runs (see
/// [`Builder`]).
#[cfg(windows)]
pub(crate) fn builder_runs() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    if !*ALLOWED.get_or_init(|| std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1")) {
        return false;
    }
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    if b.off == b.pipelines.len() || crate::frame::current() < b.rests {
        return false;
    }
    if b.whole {
        return true;
    }
    let missing: Vec<String> = b
        .pipelines
        .iter()
        .filter(|p| !make::now(p))
        .map(|p| make::hashes(p))
        .collect();
    if !missing.is_empty() {
        b.off = b.pipelines.len();
        tracing::warn!(
            missing = missing.len(),
            of = b.pipelines.len(),
            which = ?missing,
            "the ray-tracing structure builder stays off: not all of its programs have a host pipeline, and its stages run all or none"
        );
        return false;
    }
    b.off = 0;
    tracing::info!(
        pipelines = b.pipelines.len(),
        "the ray-tracing structure builder runs: all of its programs have host pipelines"
    );
    b.whole = true;
    true
}

/// Whether a console program can store to buffer memory: it has a buffer,
/// typed-buffer, scalar-memory, flat or global store or atomic, or code
/// that is not all known (an instruction of those kinds outside our table,
/// an indirect jump, code that does not decode). Stores to textures
/// (image instructions) and to the program's own scratch memory do not
/// count: neither reaches a buffer's host copy. After upstream #413,
/// which leaves scalar-memory stores out and counts image stores.
#[cfg(windows)]
fn stores(program: &victory_shader::NativeProgram) -> bool {
    use victory_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        let name = i.name();
        match i.encoding {
            Encoding::Mubuf
            | Encoding::Mtbuf
            | Encoding::Smem
            | Encoding::Flat
            | Encoding::Global => name.is_none_or(|n| {
                (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")
            }),
            Encoding::Sop1 => name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")),
            _ => false,
        }
    })
}

/// Whether a console program can store to memory through raw addresses
/// (`crate::memory`): a flat or global store or atomic, or code that does
/// not decode. The programs that only walk ray-tracing structures do not,
/// whatever they store through views.
#[cfg(windows)]
fn stores_by_address(program: &victory_shader::NativeProgram) -> bool {
    use victory_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        matches!(i.encoding, Encoding::Flat | Encoding::Global)
            && i.name().is_none_or(|n| {
                (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")
            })
    })
}

#[repr(C)]
struct Pipeline {
    object: Object,
    packet: [u32; 8],
    /// Each used stage's container.
    shaders: Vec<Arc<Shader>>,
    #[cfg(not(windows))]
    input_layout: Vec<InputElement>,
    #[cfg(not(windows))]
    root: Option<crate::root::RootRef>,
    /// Whether a list has bound it yet (its shaders are logged then).
    bound: std::sync::atomic::AtomicBool,
    /// What its host pipeline is made from, and the host pipeline once made
    /// (by a worker: the title may release the pipeline meanwhile).
    #[cfg(windows)]
    host: Arc<make::Pending>,
    /// One of the ray-tracing structure builder's ([`Builder`]).
    #[cfg(windows)]
    builder: bool,
}
const _: () = assert!(offset_of!(Pipeline, packet) == 0x10);

/// Stage names, in description order.
const GRAPHICS_STAGES: [&str; 5] = ["vertex", "pixel", "domain", "hull", "geometry"];

fn pipeline<'a>(this: This) -> &'a Pipeline {
    // SAFETY: the title passes one of our pipelines.
    unsafe { &*this.cast::<Pipeline>() }
}

/// List method: logs each pipeline's shaders the first time a list binds
/// it, so a run lists the shaders its frames need first.
pub(crate) fn bound(this: This) {
    if this.is_null() {
        return;
    }
    let p = pipeline(this);
    if p.bound.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let frame = crate::frame::current();
    for shader in &p.shaders {
        tracing::info!(pipeline = ?this, frame, stage = shader.stage, size = shader.container.len(), hash = %shader.hash, "first bind");
    }
    #[cfg(not(windows))]
    if let Ok(vk) = crate::vulkan::context() {
        let vs = p
            .shaders
            .iter()
            .find(|s| s.stage == "vertex")
            .and_then(|s| s.spirv());
        let ps = p
            .shaders
            .iter()
            .find(|s| s.stage == "pixel")
            .and_then(|s| s.spirv());
        let cs = p
            .shaders
            .iter()
            .find(|s| s.stage == "compute")
            .and_then(|s| s.spirv());
        if let (Some(vs), Some(ps)) = (vs, ps) {
            match vk.create_graphics_pipeline(
                &vs.words,
                &ps.words,
                ash::vk::Format::R8G8B8A8_UNORM,
                0,
            ) {
                Ok(gp) => {
                    tracing::info!(pipeline = ?this, "compiled Xbox VS+PS to Vulkan graphics pipeline");
                    vk.destroy_graphics_pipeline(gp);
                }
                Err(error) => {
                    tracing::warn!(pipeline = ?this, ?error, "Vulkan graphics pipeline creation failed")
                }
            }
        } else if let Some(cs) = cs {
            match vk.create_compute_pipeline(&cs.words, cs.storage_buffers) {
                Ok(cp) => {
                    tracing::info!(pipeline = ?this, "compiled Xbox CS to Vulkan compute pipeline");
                    vk.destroy_compute_pipeline(cp);
                }
                Err(error) => {
                    tracing::warn!(pipeline = ?this, ?error, "Vulkan compute pipeline creation failed")
                }
            }
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn vulkan_shaders(
    this: This,
) -> Option<(
    victory_shader::emit::spirv::SpirvShader,
    victory_shader::emit::spirv::SpirvShader,
)> {
    if this.is_null() {
        return None;
    }
    let pipeline = pipeline(this);
    let vertex = pipeline
        .shaders
        .iter()
        .find(|shader| shader.stage == "vertex")?
        .spirv()?;
    let pixel = pipeline
        .shaders
        .iter()
        .find(|shader| shader.stage == "pixel")?
        .spirv()?;
    Some((vertex.clone(), pixel.clone()))
}

#[cfg(not(windows))]
pub(crate) fn vulkan_shader_hashes(this: This) -> Option<(String, String)> {
    if this.is_null() {
        return None;
    }
    let shaders = &pipeline(this).shaders;
    let vertex = shaders.iter().find(|shader| shader.stage == "vertex")?;
    let pixel = shaders.iter().find(|shader| shader.stage == "pixel")?;
    Some((vertex.hash.clone(), pixel.hash.clone()))
}

#[cfg(not(windows))]
pub(crate) fn vulkan_shader_metadata(this: This) -> Option<(String, String)> {
    if this.is_null() {
        return None;
    }
    let shaders = &pipeline(this).shaders;
    let metadata = |stage: &str| {
        let shader = shaders.iter().find(|shader| shader.stage == stage)?;
        native_shader_diagnostics(&shader.container, stage).map(|diagnostics| format!("{diagnostics:?}"))
    };
    Some((metadata("vertex")?, metadata("pixel")?))
}

#[cfg(not(windows))]
pub(crate) fn vulkan_input_layout(this: This) -> Option<Vec<InputElement>> {
    (!this.is_null()).then(|| pipeline(this).input_layout.clone())
}

#[cfg(not(windows))]
pub(crate) fn root_signature(this: This) -> Option<crate::root::RootRef> {
    (!this.is_null())
        .then(|| pipeline(this).root.clone())
        .flatten()
}

#[cfg(not(windows))]
pub(crate) fn vulkan_compute_shader(
    this: This,
) -> Option<victory_shader::emit::spirv::SpirvShader> {
    if this.is_null() {
        return None;
    }
    let shader = pipeline(this)
        .shaders
        .iter()
        .find(|shader| shader.stage == "compute")?
        .spirv()?;
    Some(shader.clone())
}

#[cfg(not(windows))]
pub(crate) fn vulkan_compute_shader_hash(this: This) -> Option<String> {
    if this.is_null() {
        return None;
    }
    pipeline(this)
        .shaders
        .iter()
        .find(|shader| shader.stage == "compute")
        .map(|shader| shader.hash.clone())
}

/// The host pipeline of a title pipeline; `None` if one of its shaders does
/// not translate, the host refuses it, or it is still being made (its first
/// use starts that, see [`make`]).
#[cfg(windows)]
pub(crate) fn host_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    make::ready(&pipeline(this).host)
}

/// Host pipelines queued and not made yet.
#[cfg(windows)]
pub(crate) fn making() -> u64 {
    make::waiting()
}

/// Draws and dispatches dropped since the last [`take_drops`], by reason
/// (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
static DROPS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Shader hashes as printed in the pipeline diagnostics.
#[cfg(all(windows, feature = "diagnostics"))]
fn parse_skip_hashes(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .filter_map(|hash| {
            if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Some(hash.to_ascii_lowercase())
            } else {
                tracing::warn!(
                    hash,
                    "VICTORY_SKIP_PIPELINES expects 16-digit shader hashes"
                );
                None
            }
        })
        .collect()
}

#[cfg(all(windows, feature = "diagnostics"))]
fn skipped_shader(p: &Pipeline) -> Option<&str> {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    let hashes = HASHES.get_or_init(|| {
        let value = std::env::var("VICTORY_SKIP_PIPELINES").unwrap_or_default();
        parse_skip_hashes(&value)
    });
    if hashes.is_empty() {
        return None;
    }
    p.shaders
        .iter()
        .find(|shader| hashes.contains(&shader.hash))
        .map(|shader| shader.hash.as_str())
}

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn is_skipped(this: This) -> bool {
    !this.is_null() && skipped_shader(pipeline(this)).is_some()
}

/// Counts a draw or dispatch of `this` intentionally skipped or dropped
/// for want of a host pipeline (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_drop(this: This) {
    let why = if this.is_null() {
        Some("no pipeline set".to_owned())
    } else {
        let p = pipeline(this);
        skipped_shader(p)
            .map(|hash| format!("skipped shader {hash}"))
            .or_else(|| make::missing(&p.host))
    };
    if let Some(why) = why {
        note_why(why);
    }
}

/// Counts a draw or dispatch dropped for `why` (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_why(why: String) {
    crate::capture::op(0, || format!("DROPPED {why}"));
    let mut drops = DROPS.lock().unwrap_or_else(|e| e.into_inner());
    *drops
        .get_or_insert_with(HashMap::new)
        .entry(why)
        .or_default() += 1;
}

/// The drops counted since the last call, most first (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn take_drops() -> Vec<(String, u64)> {
    let drops = DROPS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut drops: Vec<(String, u64)> = drops.into_iter().flatten().collect();
    // Frame reports only show the first 40 reasons. Keep ties ordered so
    // a HashMap iteration order change cannot change which reasons appear.
    drops.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drops
}

/// The stage's container, if it has one.
fn copy(stage: &'static str, code: &Bytecode) -> Option<Arc<Shader>> {
    if code.code.is_null() || code.size == 0 {
        return None;
    }
    // SAFETY: the title passes `size` bytes of shader code.
    Some(shader(stage, unsafe {
        std::slice::from_raw_parts(code.code, code.size)
    }))
}

fn hand_out(
    shaders: Vec<Arc<Shader>>,
    #[cfg(windows)] graphics: Option<Box<host::GraphicsState>>,
    #[cfg(not(windows))] input_layout: Vec<InputElement>,
    #[cfg(not(windows))] root: Option<crate::root::RootRef>,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::trace!(?shaders, "pipeline state");
    #[cfg(windows)]
    let host = Arc::new(make::Pending::new(shaders.clone(), graphics));
    #[cfg(windows)]
    known::note(host.key(), &shaders, host.graphics.as_deref());
    #[cfg(windows)]
    make::early(&host);
    #[cfg(windows)]
    let builder = of_builder(&shaders);
    #[cfg(windows)]
    if builder {
        // Another stage: the group is looked at again at its next dispatch.
        let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
        b.pipelines.push(host.clone());
        b.whole = false;
    }
    let pipeline = Box::new(Pipeline {
        object: Object::new(&FUNCTIONS),
        packet: [0; 8],
        #[cfg(windows)]
        host,
        #[cfg(windows)]
        builder,
        shaders,
        #[cfg(not(windows))]
        input_layout,
        #[cfg(not(windows))]
        root,
        bound: std::sync::atomic::AtomicBool::new(false),
    });
    object::hand_out(PIPELINE, pipeline, iid, &PIPELINE_IIDS, out)
}

/// Device method.
pub(crate) extern "win64" fn create_graphics(
    _: This,
    desc: *const GraphicsHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    #[cfg(not(windows))]
    // D3D12_GRAPHICS_PIPELINE_STATE_DESC::InputLayout starts at byte 536.
    let Some(input_layout) = (unsafe {
        read_input_layout(
            std::ptr::from_ref(desc)
                .cast::<u8>()
                .add(536)
                .cast::<RawInputLayout>(),
        )
    }) else {
        return E_INVALIDARG;
    };
    let stages = GRAPHICS_STAGES.iter().zip(&desc.stages);
    let shaders = stages.filter_map(|(s, c)| copy(s, c)).collect();
    hand_out(
        shaders,
        #[cfg(windows)]
        None,
        #[cfg(not(windows))]
        input_layout,
        #[cfg(not(windows))]
        crate::root::RootRef::retain(desc.root),
        iid,
        out,
    )
}

/// Device method.
pub(crate) extern "win64" fn create_compute(
    _: This,
    desc: *const ComputeHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    hand_out(
        copy("compute", &desc.stage).into_iter().collect(),
        #[cfg(windows)]
        None,
        #[cfg(not(windows))]
        Vec::new(),
        #[cfg(not(windows))]
        crate::root::RootRef::retain(desc.root),
        iid,
        out,
    )
}

#[cfg(not(windows))]
pub(crate) fn create_compute_fspx(
    root: This,
    code: &[u8],
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    hand_out(
        vec![shader("compute", code)],
        Vec::new(),
        crate::root::RootRef::retain(root),
        iid,
        out,
    )
}

/// Device method 0x1f0: the plain compute description plus console
/// extensions `(desc, extension count, extensions, iid, out)`.
/// shortcut: the extensions (console shader settings) are ignored, as is
/// the rest of the description.
pub(crate) extern "win64" fn create_compute_x(
    this: This,
    desc: *const ComputeHead,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_compute(this, desc, iid, out)
}

/// A pipeline described as a stream: its size and the subobjects, each a
/// type then its data, padded to 8 bytes.
#[repr(C)]
pub(crate) struct StreamDesc {
    size: usize,
    stream: *const u8,
}

/// A subobject type's size (type included), and the stage it is if it is a
/// shader. The console numbers amplification and mesh shaders 23 and 24
/// (PC: 24 and 25); its own types from 25 on are not sized yet.
fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
    let stage = |name| Some((24, Some(name)));
    match kind {
        1 => stage("vertex"),
        2 => stage("pixel"),
        3 => stage("domain"),
        4 => stage("hull"),
        5 => stage("geometry"),
        6 => stage("compute"),
        23 => stage("amplification"),
        24 => stage("mesh"),
        0 => Some((16, None)),
        12 | 19 => Some((24, None)),
        7 | 15 => Some((40, None)),
        8 => Some((336, None)),
        10 => Some((48, None)),
        11 => Some((56, None)),
        17 => Some((16, None)),
        21 => Some((64, None)),
        22 => Some((32, None)),
        9 | 13 | 14 | 16 | 18 | 20 => Some((8, None)),
        _ => None,
    }
}

/// Device method: a pipeline from a stream; the shaders are kept, and the
/// graphics state for the host pipeline.
pub(crate) extern "win64" fn create_stream(
    _: This,
    desc: *const StreamDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return E_INVALIDARG;
    }
    let mut shaders = Vec::new();
    #[cfg(windows)]
    let mut graphics = host::GraphicsState::default();
    #[cfg(not(windows))]
    let mut input_layout = Vec::new();
    #[cfg(not(windows))]
    let mut root = None;
    let mut at = 0;
    while at + 8 <= desc.size {
        // SAFETY: inside the stream the title passes.
        let kind = unsafe { desc.stream.add(at).cast::<u32>().read_unaligned() };
        let Some((size, stage)) = subobject(kind) else {
            tracing::warn!(
                kind,
                at,
                "pipeline subobject of unknown size; the rest is ignored"
            );
            break;
        };
        if let Some(stage) = stage {
            // SAFETY: a shader subobject has its bytecode at +8.
            let code = unsafe { &*desc.stream.add(at + 8).cast::<Bytecode>() };
            shaders.extend(copy(stage, code));
        }
        #[cfg(not(windows))]
        if kind == 0 {
            // SAFETY: root-signature stream subobjects contain an interface pointer.
            let root_this = unsafe { desc.stream.add(at + 8).cast::<This>().read_unaligned() };
            root = crate::root::RootRef::retain(root_this);
        }
        #[cfg(not(windows))]
        if kind == 12 {
            // SAFETY: the input-layout subobject stores its descriptor at +8.
            let Some(layout) =
                (unsafe { read_input_layout(desc.stream.add(at + 8).cast::<RawInputLayout>()) })
            else {
                return E_INVALIDARG;
            };
            input_layout = layout;
        }
        #[cfg(windows)]
        // SAFETY: a whole subobject of this kind lies at `at`.
        unsafe {
            graphics.read(kind, desc.stream.add(at))
        };
        at += size;
    }
    hand_out(
        shaders,
        #[cfg(windows)]
        Some(Box::new(graphics)),
        #[cfg(not(windows))]
        input_layout,
        #[cfg(not(windows))]
        root,
        iid,
        out,
    )
}

extern "win64" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &PIPELINE_IIDS).then_some(this);
    object::answer(PIPELINE, iid, found, out)
}
extern "win64" fn release(this: This) -> u32 {
    object::release_boxed::<Pipeline>(this)
}

/// IUnknown 3, object 4, device child 1, pipeline 3.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<PIPELINE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

#[cfg(windows)]
pub(crate) mod host;
#[cfg(windows)]
pub mod known;
#[cfg(windows)]
mod library;
#[cfg(windows)]
mod make;

/// Lets the pipeline library's mapped file go from memory when no pipeline
/// has loaded for a while (`library::trim`); called by the host's sweep.
#[cfg(windows)]
pub(crate) fn trim_library() {
    library::trim();
}

/// The pipeline library's part of the report when the host device is
/// removed (`library::removal_note`).
#[cfg(windows)]
pub(crate) fn library_removal_note() -> String {
    library::removal_note()
}

/// Keeps compiled host pipelines, and the list of title pipelines to start
/// early, in `dir` (a folder of the cache) across runs.
pub fn use_pipeline_cache(dir: std::path::PathBuf) {
    #[cfg(windows)]
    library::use_pipeline_cache(dir);
    #[cfg(not(windows))]
    crate::vulkan::set_pipeline_cache_dir(dir);
}

/// Saves the pipeline cache now if anything was added (at the end of a run).
pub fn save_pipeline_cache() {
    #[cfg(windows)]
    {
        library::save(true);
        known::flush();
    }
    #[cfg(not(windows))]
    crate::vulkan::save_pipeline_cache();
}

#[cfg(test)]
mod tests {
    #[cfg(all(windows, feature = "diagnostics"))]
    #[test]
    fn skip_hashes_accepts_full_hashes_only() {
        assert!(super::parse_skip_hashes(" , ").is_empty());
        assert_eq!(
            super::parse_skip_hashes(" 0123456789ABCDEF, 0123456789abcde, xyz, 0011223344556677,"),
            ["0123456789abcdef", "0011223344556677"]
        );
    }

    use super::*;
    use crate::object::{S_OK, slot};

    fn shaders(p: This) -> Vec<(&'static str, Vec<u8>)> {
        pipeline(p)
            .shaders
            .iter()
            .map(|s| (s.stage, s.container.clone()))
            .collect()
    }

    #[test]
    fn pipelines_keep_their_shaders() {
        let (vs, ps) = ([1u8, 2, 3], [4u8; 5]);
        let none = || Bytecode {
            code: std::ptr::null(),
            size: 0,
        };
        let desc = GraphicsHead {
            root: std::ptr::null(),
            stages: [
                Bytecode {
                    code: vs.as_ptr(),
                    size: vs.len(),
                },
                Bytecode {
                    code: ps.as_ptr(),
                    size: ps.len(),
                },
                none(),
                none(),
                none(),
            ],
        };
        #[cfg(not(windows))]
        let backing = {
            let mut backing = vec![0u64; 80];
            let desc_ptr = backing.as_mut_ptr().cast::<GraphicsHead>();
            // SAFETY: the backing allocation is 640 bytes, the full standard
            // graphics PSO description, and the header fits at its start.
            unsafe {
                desc_ptr.write(desc);
                desc_ptr
                    .cast::<u8>()
                    .add(536)
                    .cast::<RawInputLayout>()
                    .write_unaligned(RawInputLayout {
                        elements: std::ptr::null(),
                        count: 0,
                    });
            }
            backing
        };
        #[cfg(not(windows))]
        let desc_ptr = backing.as_ptr().cast::<GraphicsHead>();
        #[cfg(windows)]
        let desc_ptr = &desc;
        let mut p = std::ptr::null();
        assert_eq!(
            create_graphics(std::ptr::null(), desc_ptr, &PIPELINE_IIDS[0], &mut p),
            S_OK
        );
        assert_eq!(
            shaders(p),
            [("vertex", vs.to_vec()), ("pixel", ps.to_vec())]
        );
        // A second pipeline with the same pixel shader shares its container.
        let mut q = std::ptr::null();
        create_graphics(std::ptr::null(), desc_ptr, &PIPELINE_IIDS[0], &mut q);
        assert!(Arc::ptr_eq(
            &pipeline(p).shaders[1],
            &pipeline(q).shaders[1]
        ));
        assert_eq!(slot::<extern "win64" fn(This) -> u32>(p, 0x10)(p), 0);
    }

    #[cfg(not(windows))]
    #[test]
    fn reads_vertex_input_formats_slots_and_appended_offsets() {
        let elements = [
            RawInputElement {
                semantic_name: std::ptr::null(),
                semantic_index: 0,
                format: 6,
                slot: 0,
                aligned_offset: 0,
                classification: 0,
                step_rate: 0,
            },
            RawInputElement {
                semantic_name: std::ptr::null(),
                semantic_index: 1,
                format: 28,
                slot: 0,
                aligned_offset: u32::MAX,
                classification: 0,
                step_rate: 0,
            },
            RawInputElement {
                semantic_name: std::ptr::null(),
                semantic_index: 0,
                format: 34,
                slot: 1,
                aligned_offset: 0,
                classification: 1,
                step_rate: 1,
            },
        ];
        let layout = RawInputLayout {
            elements: elements.as_ptr(),
            count: elements.len() as u32,
        };
        // SAFETY: the layout and its elements remain alive for the call.
        let parsed = unsafe { read_input_layout(&layout) }.expect("valid input layout");
        assert_eq!(
            parsed,
            [
                InputElement {
                    location: 0,
                    slot: 0,
                    offset: 0,
                    format: 6,
                    per_instance: false,
                    step_rate: 0,
                },
                InputElement {
                    location: 1,
                    slot: 0,
                    offset: 12,
                    format: 28,
                    per_instance: false,
                    step_rate: 0,
                },
                InputElement {
                    location: 2,
                    slot: 1,
                    offset: 0,
                    format: 34,
                    per_instance: true,
                    step_rate: 1,
                },
            ]
        );
    }

    /// The stream layout the title builds (title+0x86f090): root
    /// signature, five shader slots (the first a mesh shader), blend, sample
    /// mask, rasterizer, depth-stencil 1, sample description, input layout,
    /// topology, render target and depth formats: 0x2b0 bytes.
    #[test]
    fn streams_yield_their_shaders() {
        let (ms, ps) = ([9u8; 7], [4u8; 5]);
        let mut stream = vec![0u8; 0x2b0];
        let mut put = |at: usize, v: u64| stream[at..at + 8].copy_from_slice(&v.to_le_bytes());
        for (at, kind) in [
            (0x10, 24),
            (0x28, 2),
            (0x40, 3),
            (0x58, 4),
            (0x70, 5),
            (0x88, 8),
            (0x1d8, 9),
            (0x1e0, 10),
            (0x210, 21),
            (0x250, 17),
            (0x260, 12),
            (0x278, 14),
            (0x280, 15),
            (0x2a8, 16),
        ] {
            put(at, kind);
        }
        put(0x18, ms.as_ptr() as u64);
        put(0x20, ms.len() as u64);
        put(0x30, ps.as_ptr() as u64);
        put(0x38, ps.len() as u64);
        // Topology type 3 (triangles), one render target of format 28.
        put(0x278, 14 | 3 << 32);
        put(0x280, 15 | 28 << 32);
        put(0x2a0, 1 << 32);
        #[cfg(not(windows))]
        let input = RawInputElement {
            semantic_name: std::ptr::null(),
            semantic_index: 0,
            format: 6,
            slot: 2,
            aligned_offset: 4,
            classification: 0,
            step_rate: 0,
        };
        #[cfg(not(windows))]
        // SAFETY: this is the input-layout descriptor storage at subobject +8.
        unsafe {
            stream
                .as_mut_ptr()
                .add(0x268)
                .cast::<RawInputLayout>()
                .write_unaligned(RawInputLayout {
                    elements: std::ptr::from_ref(&input),
                    count: 1,
                });
        }
        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut p = std::ptr::null();
        let hr = create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p);
        assert_eq!(hr, S_OK);
        assert_eq!(shaders(p), [("mesh", ms.to_vec()), ("pixel", ps.to_vec())]);
        #[cfg(windows)]
        {
            let g = pipeline(p).host.graphics.as_deref().unwrap();
            assert_eq!(g.topology.0, 3);
            assert_eq!(
                (g.targets.NumRenderTargets, g.targets.RTFormats[0].0),
                (1, 28)
            );
        }
        #[cfg(not(windows))]
        assert_eq!(
            vulkan_input_layout(p).unwrap(),
            [InputElement {
                location: 0,
                slot: 2,
                offset: 4,
                format: 6,
                per_instance: false,
                step_rate: 0,
            }]
        );
    }
}
