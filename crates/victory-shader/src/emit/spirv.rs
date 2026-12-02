//! SPIR-V 1.3 binary emission from Xbox Series GFX10 SSA IR (`victory-shader`).
use crate::ShaderError;
use crate::dxbc::{Container, FourCC};
use crate::gfx10::{Fields, Operand};
use crate::io::{self, Input, Interp, Io, Target};
use crate::ir::{EXEC, Inst, Program, Reg, Value};
use crate::native::{HwStage, NativeProgram};
use crate::resource::{self, Address, Descriptor, Resources, Role, Site, Source};
use crate::structure;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpirvShader {
    pub stage: HwStage,
    pub words: Vec<u32>,
    pub descriptors: Vec<SpirvDescriptor>,
    pub storage_buffers: u32,
    pub group_size: (u32, u32, u32),
    pub fallback_instructions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpirvDescriptor {
    pub site: Site,
    pub role: Role,
    pub static_sampler: bool,
    pub set: u32,
    pub binding: u32,
    pub kind: SpirvDescriptorKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpirvDescriptorKind {
    UniformBuffer,
    StorageBuffer,
    SampledImage2d,
    SampledImage3d,
    SampledImageCube,
    SampledImage2dArray,
    StorageImage1d,
    StorageImage2d,
    StorageImage3d,
    StorageImage1dArray,
    StorageImage2dArray,
    Sampler,
}
pub fn translate_spirv(container: &[u8]) -> Result<SpirvShader, ShaderError> {
    let native = if container.starts_with(b"FSPX") {
        crate::native_programs(container)?.into_iter().next()
    } else {
        let c = Container::parse(container)?;
        let dxil = c
            .part(FourCC::DXIL)
            .or(c.part(FourCC::ACCC))
            .ok_or(ShaderError::Malformed("no DXIL part"))?;
        crate::native_programs(dxil.data)?
            .into_iter()
            .find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Cs))
    }
    .ok_or(ShaderError::Unsupported {
        offset: 0,
        what: "stage not yet supported for SPIR-V",
    })?;
    let p = crate::spill::build(&native)?;
    let st = structure::structure(&p);
    let res = resource::track(&p, &native.layout, native.stage, st.as_ref().ok())?;
    let io = io::raise(&p, &native)?;
    emit_spirv(&native, &p, &io, &res)
}
pub fn emit_spirv(
    native: &NativeProgram,
    p: &Program,
    io: &Io,
    res: &Resources,
) -> Result<SpirvShader, ShaderError> {
    let group_size = match &native.io {
        crate::native::StageIo::Cs(cs) => (cs.threads[0], cs.threads[1], cs.threads[2]),
        _ => (1, 1, 1),
    };
    let descriptors = descriptor_bindings(native, p, res)?;
    let mut b = SpirvBuilder::new_with_io(native.stage, group_size, io);
    b.declare_resources(&descriptors);
    b.declare_root_constants(root_constant_inputs(native, res));
    b.elided_descriptor_loads = descriptor_load_sites(p, res);
    b.root_parameter_inputs = res
        .params
        .iter()
        .filter_map(|&(value, parameter, dword)| {
            let root = native.layout.get(parameter)?;
            Some((value, (root.root, root.slot, dword)))
        })
        .collect();
    b.lower_program(p, io)?;
    let fallback_instructions = std::mem::take(&mut b.fallback_instructions);
    Ok(SpirvShader {
        stage: native.stage,
        words: b.finish(),
        storage_buffers: descriptors
            .iter()
            .filter(|descriptor| descriptor.kind == SpirvDescriptorKind::StorageBuffer)
            .count() as u32,
        descriptors,
        group_size,
        fallback_instructions,
    })
}

fn descriptor_load_sites(program: &Program, resources: &Resources) -> HashSet<Site> {
    let descriptor_sites: HashSet<_> = resources
        .descriptors
        .iter()
        .map(|descriptor| descriptor.site)
        .collect();
    let mut loads = HashMap::<Site, Vec<(u8, Site)>>::new();
    for descriptor in &resources.descriptors {
        if let Source::Loaded { load, first } = &descriptor.source {
            loads
                .entry(*load)
                .or_default()
                .push((*first, descriptor.site));
        }
    }

    loads
        .into_iter()
        .filter_map(|(load, descriptors)| {
            let instruction = program.blocks.get(load.0)?.insts.get(load.1)?;
            let only_descriptor_uses = descriptors.iter().all(|&(first, descriptor_site)| {
                (first..first.saturating_add(4)).all(|index| {
                    let Some((_, value)) = instruction.writes.get(usize::from(index)) else {
                        return false;
                    };
                    !program.blocks.iter().enumerate().any(|(block_index, block)| {
                        block
                            .insts
                            .iter()
                            .enumerate()
                            .any(|(inst_index, inst)| {
                                inst.reads.iter().any(|&(_, read)| read == *value)
                                    && (block_index, inst_index) != descriptor_site
                                    && !descriptor_sites.contains(&(block_index, inst_index))
                            })
                            || block
                                .phis
                                .iter()
                                .any(|phi| phi.args.contains(value))
                    })
                })
            });
            only_descriptor_uses.then_some(load)
        })
        .collect()
}

fn root_constant_inputs(native: &NativeProgram, resources: &Resources) -> Vec<(Value, u32)> {
    resources
        .params
        .iter()
        .filter_map(|&(value, parameter, dword)| {
            let root = native.layout.get(parameter)?;
            if root.root != crate::native::RootType::Constants || dword >= root.sgprs {
                return None;
            }
            let offset = native
                .layout
                .iter()
                .filter(|previous| {
                    previous.root == crate::native::RootType::Constants && previous.slot < root.slot
                })
                .try_fold(0u32, |offset, previous| offset.checked_add(previous.sgprs))?;
            Some((value, offset.checked_add(dword)?))
        })
        .collect()
}

fn program_input_is_read(program: &Program, value: Value) -> bool {
    let reads_value = |inst: &Inst, operand: &Operand| match *operand {
        Operand::Vector { reg, .. } => inst.read(Reg::V(reg)) == Some(value),
        Operand::Scalar { code, .. } => inst.read(Reg::S(code)) == Some(value),
        _ => false,
    };
    program.blocks.iter().any(|block| {
        block.phis.iter().any(|phi| phi.args.contains(&value))
            || block.insts.iter().any(|inst| match &inst.fields {
                Fields::Sop { src, .. } | Fields::Valu(crate::gfx10::Valu { src, .. }) => {
                    src.iter().any(|operand| reads_value(inst, operand))
                }
                Fields::Smem { base, soffset, .. } => {
                    reads_value(inst, base) || reads_value(inst, soffset)
                }
                Fields::Vintrp { src, .. } => reads_value(inst, src),
                Fields::Ds { addr, data, .. } => {
                    addr.iter()
                        .chain(data)
                        .any(|operand| reads_value(inst, operand))
                }
                Fields::Buffer {
                    data,
                    addr,
                    rsrc,
                    soffset,
                    ..
                } => {
                    reads_value(inst, addr)
                        || reads_value(inst, rsrc)
                        || reads_value(inst, soffset)
                        || (inst.name().starts_with("buffer_store_")
                            && data.as_ref().is_some_and(|operand| reads_value(inst, operand)))
                }
                Fields::Image {
                    data,
                    addr,
                    rsrc,
                    sampler,
                    ..
                } => {
                    addr.iter().any(|operand| reads_value(inst, operand))
                        || reads_value(inst, rsrc)
                        || sampler.as_ref().is_some_and(|operand| reads_value(inst, operand))
                        || (inst.name().starts_with("image_store")
                            && reads_value(inst, data))
                }
                Fields::Flat {
                    addr,
                    data,
                    saddr,
                    ..
                } => {
                    addr.as_ref().is_some_and(|operand| reads_value(inst, operand))
                        || saddr.as_ref().is_some_and(|operand| reads_value(inst, operand))
                        || (inst.name().starts_with("flat_store")
                            && data.as_ref().is_some_and(|operand| reads_value(inst, operand)))
                }
                Fields::Exp { src, .. } => src
                    .iter()
                    .flatten()
                    .any(|operand| reads_value(inst, operand)),
                Fields::Sopp { .. } => false,
            })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DescriptorProvenance {
    Address(Address),
    Constant(Vec<u32>),
}

fn descriptor_address(
    descriptor: &Descriptor,
    resources: &Resources,
) -> Option<DescriptorProvenance> {
    descriptor_source(&descriptor.source, resources)
}

fn converged_descriptor_sources<'a>(
    sources: impl Iterator<Item = &'a Source>,
    resources: &Resources,
) -> Option<DescriptorProvenance> {
    let mut resolved = sources.map(|source| descriptor_source(source, resources));
    let first = resolved.next()??;
    resolved
        .all(|source| source.as_ref() == Some(&first))
        .then_some(first)
}

fn descriptor_source(source: &Source, resources: &Resources) -> Option<DescriptorProvenance> {
    match source {
        Source::Loaded { load, .. } => resources.scalar.iter().find_map(|&(site, address)| {
            (site == *load).then_some(DescriptorProvenance::Address(address))
        }),
        Source::Fetched { load, .. } => resources.scalar.iter().find_map(|&(site, address)| {
            (site == *load).then_some(DescriptorProvenance::Address(address))
        }),
        Source::Built { address, .. } => Some(DescriptorProvenance::Address(*address)),
        Source::Constant(words) => Some(DescriptorProvenance::Constant(words.clone())),
        Source::Phi { args, .. } | Source::Select { args, .. } | Source::Lanes { args, .. } => {
            converged_descriptor_sources(args.iter(), resources)
        }
        Source::LanePhi { args, .. } => {
            converged_descriptor_sources(args.iter().flatten(), resources)
        }
    }
}

fn inline_sampler_binding(stage: HwStage, index: usize) -> Option<u32> {
    // Keep inline samplers above the usual root-table binding range.
    const BASE: u32 = 1024;
    const STAGE_STRIDE: u32 = 64;
    let stage_index = match stage {
        HwStage::Ls => 0,
        HwStage::Hs => 1,
        HwStage::Es => 2,
        HwStage::Gs => 3,
        HwStage::Vs => 4,
        HwStage::Ps => 5,
        HwStage::Ms => 6,
        HwStage::Cs => 7,
    };
    let index = u32::try_from(index).ok()?;
    (index < STAGE_STRIDE).then_some(BASE + stage_index * STAGE_STRIDE + index)
}

fn descriptor_bindings(
    native: &NativeProgram,
    program: &Program,
    resources: &Resources,
) -> Result<Vec<SpirvDescriptor>, ShaderError> {
    let mut bindings = Vec::new();
    let mut inline_sampler_index = 0;
    for descriptor in &resources.descriptors {
        let inst = &program.blocks[descriptor.site.0].insts[descriptor.site.1];
        let Some(provenance) = descriptor_address(descriptor, resources) else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "a resource descriptor with dynamic or unresolved provenance",
            });
        };
        let (address, root, set, binding, static_sampler) = match provenance {
            DescriptorProvenance::Constant(_) if descriptor.role == Role::Sampler => {
                let Some(binding) = inline_sampler_binding(native.stage, inline_sampler_index)
                else {
                    return Err(ShaderError::Unsupported {
                        offset: inst.machine.offset,
                        what: "too many inline static samplers",
                    });
                };
                inline_sampler_index += 1;
                (None, None, 0, binding, true)
            }
            DescriptorProvenance::Constant(_) => {
                return Err(ShaderError::Unsupported {
                    offset: inst.machine.offset,
                    what: "a non-sampler descriptor with constant provenance",
                });
            }
            DescriptorProvenance::Address(address) => {
                if address.dynamic.is_some() {
                    return Err(ShaderError::Unsupported {
                        offset: inst.machine.offset,
                        what: "dynamically indexed Vulkan descriptors",
                    });
                }
                let Some(root) = native.layout.get(address.param) else {
                    return Err(ShaderError::Unsupported {
                        offset: inst.machine.offset,
                        what: "a descriptor not sourced from a root parameter",
                    });
                };
                let (set, binding) = match root.root {
                    crate::native::RootType::Table => {
                        let stride = if descriptor.role == Role::Sampler {
                            16
                        } else {
                            32
                        };
                        if !address.offset.is_multiple_of(stride) {
                            return Err(ShaderError::Unsupported {
                                offset: inst.machine.offset,
                                what: "a misaligned descriptor-table address",
                            });
                        }
                        (u32::from(root.slot), address.offset / stride)
                    }
                    crate::native::RootType::Descriptor => (u32::from(root.slot), 0),
                    crate::native::RootType::ImmediateSampler => {
                        (u32::from(root.slot), root.base_register)
                    }
                    _ => {
                        return Err(ShaderError::Unsupported {
                            offset: inst.machine.offset,
                            what: "a descriptor from an unsupported root parameter",
                        });
                    }
                };
                (
                    Some(address),
                    Some(root),
                    set,
                    binding,
                    root.root == crate::native::RootType::ImmediateSampler,
                )
            }
        };
        let kind = match (&inst.fields, descriptor.role) {
            (Fields::Image { dim, .. }, Role::Resource)
                if inst.name().starts_with("image_store") =>
            {
                match *dim {
                    0 => SpirvDescriptorKind::StorageImage1d,
                    1 => SpirvDescriptorKind::StorageImage2d,
                    2 => SpirvDescriptorKind::StorageImage3d,
                    4 => SpirvDescriptorKind::StorageImage1dArray,
                    5 => SpirvDescriptorKind::StorageImage2dArray,
                    _ => {
                        return Err(ShaderError::Unsupported {
                            offset: inst.machine.offset,
                            what: "an unsupported Vulkan storage-image dimension",
                        });
                    }
                }
            }
            (Fields::Image { dim: 1, .. }, Role::Resource) => SpirvDescriptorKind::SampledImage2d,
            (Fields::Image { dim: 2, .. }, Role::Resource) => SpirvDescriptorKind::SampledImage3d,
            (Fields::Image { dim: 3, .. }, Role::Resource) => SpirvDescriptorKind::SampledImageCube,
            (Fields::Image { dim: 5, .. }, Role::Resource) => {
                SpirvDescriptorKind::SampledImage2dArray
            }
            (Fields::Image { .. }, Role::Sampler) => SpirvDescriptorKind::Sampler,
            (Fields::Image { .. }, Role::Resource) => {
                return Err(ShaderError::Unsupported {
                    offset: inst.machine.offset,
                    what: "an unsupported Vulkan image dimension or store",
                });
            }
            (Fields::Buffer { .. } | Fields::Smem { .. }, Role::Resource) => {
                let used_as_cbv = match (root, address) {
                    (Some(root), Some(address)) => native.used.iter().any(|used| {
                        used.slot == root.slot
                            && used.kind == crate::native::ResourceType::Cbv
                            && (root.root == crate::native::RootType::Descriptor
                                || used.table_offset_dwords == address.offset / 4)
                    }),
                    _ => false,
                };
                if used_as_cbv {
                    SpirvDescriptorKind::UniformBuffer
                } else {
                    SpirvDescriptorKind::StorageBuffer
                }
            }
            _ => {
                return Err(ShaderError::Unsupported {
                    offset: inst.machine.offset,
                    what: "a resource descriptor used by an unsupported instruction",
                });
            }
        };
        if let Some(previous) = bindings
            .iter()
            .find(|previous: &&SpirvDescriptor| previous.set == set && previous.binding == binding)
        {
            if previous.kind != kind {
                return Err(ShaderError::Unsupported {
                    offset: inst.machine.offset,
                    what: "incompatible resource types sharing a Vulkan descriptor binding",
                });
            }
        }
        bindings.push(SpirvDescriptor {
            site: descriptor.site,
            role: descriptor.role,
            static_sampler,
            set,
            binding,
            kind,
        });
    }
    bindings.sort_by_key(|descriptor| (descriptor.set, descriptor.binding, descriptor.site));
    Ok(bindings)
}

fn inline_const_bits(code: u8) -> u32 {
    match code {
        128..=192 => (code - 128) as u32,
        193..=208 => (-(code as i32 - 192)) as u32,
        240 => 0.5f32.to_bits(),
        241 => (-0.5f32).to_bits(),
        242 => 1.0f32.to_bits(),
        243 => (-1.0f32).to_bits(),
        244 => 2.0f32.to_bits(),
        245 => (-2.0f32).to_bits(),
        246 => 4.0f32.to_bits(),
        247 => (-4.0f32).to_bits(),
        248 => core::f32::consts::FRAC_1_PI.to_bits(),
        _ => 0,
    }
}
struct SpirvBuilder {
    stage: HwStage,
    next_id: u32,
    header: Vec<u32>,
    annotations: Vec<u32>,
    decls: Vec<u32>,
    body: Vec<u32>,
    consts: HashMap<u32, u32>,
    vals: HashMap<Value, u32>,
    descriptor_vars: HashMap<(Site, Role), u32>,
    image_types: HashMap<SpirvDescriptorKind, u32>,
    sampled_image_types: HashMap<SpirvDescriptorKind, u32>,
    descriptor_kinds: HashMap<(Site, Role), SpirvDescriptorKind>,
    descriptor_sets: HashSet<u32>,
    input_locations: HashMap<u8, u32>,
    output_locations: HashMap<u32, u32>,
    color_outputs: HashMap<u8, u32>,
    input_vertex_id: Option<u32>,
    input_instance_id: Option<u32>,
    input_primitive_id: Option<u32>,
    input_frag_coord: Option<u32>,
    interfaces: Vec<u32>,
    input_values: HashMap<(u8, u8), u32>,
    root_constant_inputs: Vec<(Value, u32)>,
    root_parameter_inputs: HashMap<Value, (crate::native::RootType, u8, u32)>,
    elided_descriptor_loads: HashSet<Site>,
    root_constant_var: Option<u32>,
    root_constant_ptr_u32: Option<u32>,
    fallback_instructions: Vec<String>,
    ty_sampler: Option<u32>,
    vector_types: HashMap<(u32, u32), u32>,
    ty_i32: Option<u32>,
    ty_v2i32: Option<u32>,
    ty_storage_block: Option<u32>,
    ty_storage_ptr_u32: Option<u32>,
    ty_storage_ptr_block: Option<u32>,
    ty_uniform_ptr_v4: Option<u32>,
    ty_uniform_v4u32: Option<u32>,
    ty_bool: u32,
    ty_void: u32,
    ty_fn: u32,
    ty_u32: u32,
    ty_f32: u32,
    ty_v4: u32,
    ty_in_v4: u32,
    ty_out_v4: u32,
    ty_in_i32: u32,
    ty_v3_u32: u32,
    ty_in_v3_u32: u32,
    input_workgroup_id: Option<u32>,
    input_local_invocation_id: Option<u32>,
    group_size: (u32, u32, u32),
    fn_main: u32,
    var_pos: u32,
    var_col: u32,
    ext_glsl: u32,
}
impl SpirvBuilder {
    fn id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
    fn op(dst: &mut Vec<u32>, opcode: u16, args: &[u32]) {
        dst.push((((args.len() + 1) as u32) << 16) | (opcode as u32));
        dst.extend_from_slice(args);
    }
    #[cfg(test)]
    fn new(stage: HwStage, group_size: (u32, u32, u32)) -> Self {
        Self::new_with_io(stage, group_size, &Io::default())
    }

    fn new_with_io(stage: HwStage, group_size: (u32, u32, u32), io: &Io) -> Self {
        let mut s = Self {
            stage,
            next_id: 1,
            header: Vec::new(),
            annotations: Vec::new(),
            decls: Vec::new(),
            body: Vec::new(),
            consts: HashMap::new(),
            vals: HashMap::new(),
            descriptor_vars: HashMap::new(),
            image_types: HashMap::new(),
            sampled_image_types: HashMap::new(),
            descriptor_kinds: HashMap::new(),
            descriptor_sets: HashSet::new(),
            input_locations: HashMap::new(),
            output_locations: HashMap::new(),
            color_outputs: HashMap::new(),
            input_vertex_id: None,
            input_instance_id: None,
            input_primitive_id: None,
            input_frag_coord: None,
            interfaces: Vec::new(),
            input_values: HashMap::new(),
            root_constant_inputs: Vec::new(),
            root_parameter_inputs: HashMap::new(),
            elided_descriptor_loads: HashSet::new(),
            root_constant_var: None,
            root_constant_ptr_u32: None,
            fallback_instructions: Vec::new(),
            ty_sampler: None,
            vector_types: HashMap::new(),
            ty_i32: None,
            ty_v2i32: None,
            ty_storage_block: None,
            ty_storage_ptr_u32: None,
            ty_storage_ptr_block: None,
            ty_uniform_ptr_v4: None,
            ty_uniform_v4u32: None,
            ty_bool: 0,
            ty_void: 0,
            ty_fn: 0,
            ty_u32: 0,
            ty_f32: 0,
            ty_v4: 0,
            ty_in_v4: 0,
            ty_out_v4: 0,
            ty_in_i32: 0,
            ty_v3_u32: 0,
            ty_in_v3_u32: 0,
            input_workgroup_id: None,
            input_local_invocation_id: None,
            group_size,
            fn_main: 0,
            var_pos: 0,
            var_col: 0,
            ext_glsl: 0,
        };
        s.fn_main = s.id();
        s.ext_glsl = s.id();
        s.ty_void = s.id();
        s.ty_fn = s.id();
        s.ty_u32 = s.id();
        s.ty_bool = s.id();
        s.ty_f32 = s.id();
        s.ty_v4 = s.id();
        s.ty_in_v4 = s.id();
        s.ty_out_v4 = s.id();
        Self::op(&mut s.header, 17, &vec![1]);
        Self::op(&mut s.header, 17, &[55]);
        Self::op(&mut s.header, 17, &[56]);
        Self::op(
            &mut s.header,
            11,
            &[s.ext_glsl, 0x4c534c47, 0x6474732e, 0x3035342e, 0],
        );
        Self::op(&mut s.header, 14, &vec![0, 1]);
        Self::op(&mut s.decls, 19, &[s.ty_void]);
        Self::op(&mut s.decls, 33, &[s.ty_fn, s.ty_void]);
        Self::op(&mut s.decls, 21, &[s.ty_u32, 32, 0]);
        Self::op(&mut s.decls, 20, &[s.ty_bool]);
        Self::op(&mut s.decls, 22, &[s.ty_f32, 32]);
        Self::op(&mut s.decls, 23, &[s.ty_v4, s.ty_f32, 4]);
        Self::op(&mut s.decls, 32, &[s.ty_in_v4, 1, s.ty_v4]);
        Self::op(&mut s.decls, 32, &[s.ty_out_v4, 3, s.ty_v4]);
        let i32_ty = s.int32_type();
        s.ty_in_i32 = s.id();
        Self::op(&mut s.decls, 32, &[s.ty_in_i32, 1, i32_ty]);
        s.ty_v3_u32 = s.id();
        Self::op(&mut s.decls, 23, &[s.ty_v3_u32, s.ty_u32, 3]);
        s.ty_in_v3_u32 = s.id();
        Self::op(
            &mut s.decls,
            32,
            &[s.ty_in_v3_u32, 1, s.ty_v3_u32],
        );

        if stage == HwStage::Vs {
            s.var_pos = s.interface_var(s.ty_out_v4, None, Some(0));
            let output = s.interface_var(s.ty_out_v4, Some(0), None);
            s.output_locations.insert(0, output);
            s.var_col = *s.output_locations.get(&0).expect("location zero output");
        } else if stage == HwStage::Ps {
            s.var_col = s.interface_var(s.ty_out_v4, Some(0), None);
            s.color_outputs.insert(0, s.var_col);
            s.input_frag_coord = Some(s.interface_var(s.ty_in_v4, None, Some(15)));
            let input = s.interface_var(s.ty_in_v4, Some(0), None);
            s.input_locations.insert(0, input);
        } else if stage == HwStage::Cs {
            s.input_workgroup_id = Some(s.interface_var(s.ty_in_v3_u32, None, Some(26)));
            s.input_local_invocation_id = Some(s.interface_var(s.ty_in_v3_u32, None, Some(27)));
        } else {
            s.var_pos = 0;
            s.var_col = 0;
        }

        for &(_, input) in &io.inputs {
            match input {
                Input::VertexId if stage == HwStage::Vs && s.input_vertex_id.is_none() => {
                    s.input_vertex_id = Some(s.interface_var(s.ty_in_i32, None, Some(42)));
                }
                Input::InstanceId if stage == HwStage::Vs && s.input_instance_id.is_none() => {
                    s.input_instance_id = Some(s.interface_var(s.ty_in_i32, None, Some(43)));
                }
                Input::PrimitiveId if s.input_primitive_id.is_none() => {
                    s.input_primitive_id = Some(s.interface_var(s.ty_in_i32, None, Some(7)));
                }
                Input::Position(_) if stage == HwStage::Ps && s.input_frag_coord.is_none() => {
                    s.input_frag_coord = Some(s.interface_var(s.ty_in_v4, None, Some(15)));
                }
                Input::Attribute { row, .. } => {
                    s.input_location(row);
                }
                _ => {}
            }
        }
        for (_, interp) in &io.interps {
            let row = match interp {
                Interp::Interpolated { attribute, .. }
                | Interp::Vertex { attribute, .. }
                | Interp::Weighted { attribute } => Some(attribute.row),
            };
            if let Some(row) = row {
                s.input_location(row);
            }
        }
        for export in &io.exports {
            match export.target {
                Target::Param { row, .. } | Target::PrimitiveParam { row, .. }
                    if stage == HwStage::Vs =>
                {
                    s.output_location(u32::from(row));
                }
                Target::Color(index) if stage == HwStage::Ps => {
                    s.color_output(index);
                }
                Target::Position(0) if stage == HwStage::Vs && s.var_pos == 0 => {
                    s.var_pos = s.interface_var(s.ty_out_v4, None, Some(0));
                }
                _ => {}
            }
        }
        if stage == HwStage::Vs && s.var_pos == 0 {
            s.var_pos = s.interface_var(s.ty_out_v4, None, Some(0));
        }
        if stage == HwStage::Vs {
            let mut entry = vec![0, s.fn_main, 0x6e69616d, 0];
            entry.extend_from_slice(&s.interfaces);
            Self::op(&mut s.header, 15, &entry);
        } else if stage == HwStage::Ps {
            let mut entry = vec![4, s.fn_main, 0x6e69616d, 0];
            entry.extend_from_slice(&s.interfaces);
            Self::op(&mut s.header, 15, &entry);
            Self::op(&mut s.header, 16, &[s.fn_main, 7]);
        } else {
            let mut entry = vec![5, s.fn_main, 0x6e69616d, 0];
            entry.extend_from_slice(&s.interfaces);
            Self::op(&mut s.header, 15, &entry);
            Self::op(
                &mut s.header,
                16,
                &[
                    s.fn_main,
                    17,
                    group_size.0.max(1),
                    group_size.1.max(1),
                    group_size.2.max(1),
                ],
            );
        }
        s
    }

    fn interface_var(&mut self, pointer: u32, location: Option<u32>, builtin: Option<u32>) -> u32 {
        let variable = self.id();
        Self::op(&mut self.decls, 59, &[pointer, variable, if pointer == self.ty_out_v4 { 3 } else { 1 }]);
        if let Some(location) = location {
            Self::op(&mut self.annotations, 71, &[variable, 30, location]);
        }
        if let Some(builtin) = builtin {
            Self::op(&mut self.annotations, 71, &[variable, 11, builtin]);
        }
        self.interfaces.push(variable);
        variable
    }

    fn input_location(&mut self, location: u8) -> u32 {
        if let Some(&variable) = self.input_locations.get(&location) {
            return variable;
        }
        let variable = self.interface_var(self.ty_in_v4, Some(u32::from(location)), None);
        self.input_locations.insert(location, variable);
        variable
    }

    fn output_location(&mut self, location: u32) -> u32 {
        if let Some(&variable) = self.output_locations.get(&location) {
            return variable;
        }
        let variable = self.interface_var(self.ty_out_v4, Some(location), None);
        self.output_locations.insert(location, variable);
        variable
    }

    fn color_output(&mut self, location: u8) -> u32 {
        if let Some(&variable) = self.color_outputs.get(&location) {
            return variable;
        }
        let variable = self.interface_var(self.ty_out_v4, Some(u32::from(location)), None);
        self.color_outputs.insert(location, variable);
        variable
    }

    fn decorate_binding(&mut self, variable: u32, set: u32, binding: u32) {
        Self::op(&mut self.annotations, 71, &[variable, 34, set]);
        Self::op(&mut self.annotations, 71, &[variable, 33, binding]);
    }

    fn declare_root_constants(&mut self, inputs: Vec<(Value, u32)>) {
        let Some(dwords) = inputs
            .iter()
            .map(|&(_, offset)| offset.saturating_add(1))
            .max()
        else {
            return;
        };
        let array_length = self.const_u32(dwords);
        let array = self.id();
        Self::op(&mut self.decls, 28, &[array, self.ty_u32, array_length]);
        Self::op(&mut self.annotations, 71, &[array, 6, 4]);
        let block = self.id();
        Self::op(&mut self.decls, 30, &[block, array]);
        Self::op(&mut self.annotations, 71, &[block, 2]);
        Self::op(&mut self.annotations, 72, &[block, 0, 35, 0]);
        let pointer = self.id();
        Self::op(&mut self.decls, 32, &[pointer, 9, block]);
        let pointer_u32 = self.id();
        Self::op(&mut self.decls, 32, &[pointer_u32, 9, self.ty_u32]);
        let variable = self.id();
        Self::op(&mut self.decls, 59, &[pointer, variable, 9]);
        self.root_constant_inputs = inputs;
        self.root_constant_ptr_u32 = Some(pointer_u32);
        self.root_constant_var = Some(variable);
    }

    fn load_root_constant(&mut self, offset: u32) -> Option<u32> {
        let variable = self.root_constant_var?;
        let pointer_type = self.root_constant_ptr_u32?;
        let zero = self.const_u32(0);
        let index = self.const_u32(offset);
        let pointer = self.id();
        Self::op(
            &mut self.body,
            65,
            &[pointer_type, pointer, variable, zero, index],
        );
        let value = self.id();
        Self::op(&mut self.body, 61, &[self.ty_u32, value, pointer]);
        Some(value)
    }

    fn input_is_lowered_away(
        &self,
        p: &Program,
        io: &Io,
        value: Value,
        visiting: &mut HashSet<Value>,
    ) -> bool {
        if !visiting.insert(value)
            || p.blocks
                .iter()
                .flat_map(|block| &block.phis)
                .any(|phi| phi.args.contains(&value))
        {
            return false;
        }
        let uses: Vec<_> = p
            .blocks
            .iter()
            .enumerate()
            .flat_map(|(block_index, block)| {
                block
                    .insts
                    .iter()
                    .enumerate()
                    .map(move |(inst_index, inst)| ((block_index, inst_index), inst))
            })
            .filter(|(_, inst)| inst.reads.iter().any(|&(_, read)| read == value))
            .collect();
        let lowered = !uses.is_empty()
            && uses.iter().all(|(site, inst)| {
                self.elided_descriptor_loads.contains(site)
                    || io.interps.iter().any(|(interp_site, _)| interp_site == site)
                    || Self::is_external_vertex_fetch(self.stage, inst)
                    || matches!(inst.name(), "v_interp_p1_f32" | "v_interp_p1ll_f16")
                    // With EXEC initialized to all active lanes, a legacy
                    // multiply does not consume its old destination value.
                    || (inst.name() == "v_mul_legacy_f32"
                        && matches!(
                            &inst.fields,
                            Fields::Valu(valu)
                                if matches!(
                                    valu.dst,
                                    Some(Operand::Vector { reg, .. })
                                        if !valu.src.iter().any(
                                            |operand| matches!(
                                                operand,
                                                Operand::Vector { reg: src, .. } if *src == reg
                                            )
                                        )
                                        && inst.reads.iter().any(
                                            |&(read_reg, read)| read == value
                                                && read_reg == Reg::V(reg)
                                        )
                                )
                        ))
                    || (matches!(
                        inst.name(),
                        "s_mov_b32"
                            | "s_or_b32"
                            | "s_and_b32"
                            | "s_xor_b32"
                            | "s_add_u32"
                            | "s_add_i32"
                            | "s_sub_u32"
                            | "s_lshl_b32"
                            | "s_lshr_b32"
                    )
                        && inst.writes.len() == 1
                        && self.input_is_lowered_away(
                            p,
                            io,
                            inst.writes[0].1,
                            visiting,
                        ))
            });
        visiting.remove(&value);
        lowered
    }

    fn image_type_info(kind: SpirvDescriptorKind) -> Option<(u32, u32, u32)> {
        Some(match kind {
            SpirvDescriptorKind::SampledImage2d => (1, 0, 1),
            SpirvDescriptorKind::SampledImage3d => (2, 0, 1),
            SpirvDescriptorKind::SampledImageCube => (3, 0, 1),
            SpirvDescriptorKind::SampledImage2dArray => (1, 1, 1),
            SpirvDescriptorKind::StorageImage1d => (0, 0, 2),
            SpirvDescriptorKind::StorageImage2d => (1, 0, 2),
            SpirvDescriptorKind::StorageImage3d => (2, 0, 2),
            SpirvDescriptorKind::StorageImage1dArray => (0, 1, 2),
            SpirvDescriptorKind::StorageImage2dArray => (1, 1, 2),
            _ => return None,
        })
    }

    fn is_storage_image(kind: SpirvDescriptorKind) -> bool {
        matches!(
            kind,
            SpirvDescriptorKind::StorageImage1d
                | SpirvDescriptorKind::StorageImage2d
                | SpirvDescriptorKind::StorageImage3d
                | SpirvDescriptorKind::StorageImage1dArray
                | SpirvDescriptorKind::StorageImage2dArray
        )
    }

    fn declare_image_type(&mut self, kind: SpirvDescriptorKind) -> u32 {
        if let Some(&ty) = self.image_types.get(&kind) {
            return ty;
        }
        let (dim, arrayed, sampled) =
            Self::image_type_info(kind).expect("image descriptor kind has image dimensions");
        let ty = self.id();
        Self::op(
            &mut self.decls,
            25,
            &[ty, self.ty_f32, dim, 0, arrayed, 0, sampled, 0],
        );
        self.image_types.insert(kind, ty);
        ty
    }

    fn int32_type(&mut self) -> u32 {
        if let Some(ty) = self.ty_i32 {
            return ty;
        }
        let ty = self.id();
        Self::op(&mut self.decls, 21, &[ty, 32, 1]);
        self.ty_i32 = Some(ty);
        ty
    }

    fn declare_sampled_image_type(&mut self, kind: SpirvDescriptorKind, image: u32) -> u32 {
        if let Some(&ty) = self.sampled_image_types.get(&kind) {
            return ty;
        }
        let ty = self.id();
        Self::op(&mut self.decls, 27, &[ty, image]);
        self.sampled_image_types.insert(kind, ty);
        ty
    }

    fn vector_type(&mut self, component: u32, count: u32) -> u32 {
        if let Some(&ty) = self.vector_types.get(&(component, count)) {
            return ty;
        }
        let ty = self.id();
        Self::op(&mut self.decls, 23, &[ty, component, count]);
        self.vector_types.insert((component, count), ty);
        ty
    }

    fn declare_resources(&mut self, descriptors: &[SpirvDescriptor]) {
        let mut ty_v4u32 = None;
        let mut declared = Vec::<(u32, u32, SpirvDescriptorKind, u32)>::new();
        for descriptor in descriptors {
            if descriptor.role == Role::Resource {
                self.descriptor_sets.insert(descriptor.set);
            }
            if let Some((_, _, _, variable)) = declared.iter().find(|(set, binding, kind, _)| {
                *set == descriptor.set && *binding == descriptor.binding && *kind == descriptor.kind
            }) {
                self.descriptor_vars
                    .insert((descriptor.site, descriptor.role), *variable);
                self.descriptor_kinds
                    .insert((descriptor.site, descriptor.role), descriptor.kind);
                continue;
            }
            match descriptor.kind {
                SpirvDescriptorKind::StorageBuffer => {
                    let block = if let Some(block) = self.ty_storage_block {
                        block
                    } else {
                        let array = self.id();
                        Self::op(&mut self.decls, 29, &[array, self.ty_u32]);
                        Self::op(&mut self.annotations, 71, &[array, 6, 4]);
                        let block = self.id();
                        Self::op(&mut self.decls, 30, &[block, array]);
                        Self::op(&mut self.annotations, 71, &[block, 2]);
                        Self::op(&mut self.annotations, 72, &[block, 0, 35, 0]);
                        let pointer = self.id();
                        Self::op(&mut self.decls, 32, &[pointer, 12, block]);
                        self.ty_storage_ptr_block = Some(pointer);
                        let element_pointer = self.id();
                        Self::op(&mut self.decls, 32, &[element_pointer, 12, self.ty_u32]);
                        self.ty_storage_ptr_u32 = Some(element_pointer);
                        self.ty_storage_block = Some(block);
                        block
                    };
                    let pointer = self
                        .ty_storage_ptr_block
                        .expect("storage-buffer pointer declared with its block");
                    let _ = block;
                    let variable = self.id();
                    Self::op(&mut self.decls, 59, &[pointer, variable, 12]);
                    self.decorate_binding(variable, descriptor.set, descriptor.binding);
                    declared.push((
                        descriptor.set,
                        descriptor.binding,
                        descriptor.kind,
                        variable,
                    ));
                    self.descriptor_vars
                        .insert((descriptor.site, descriptor.role), variable);
                    self.descriptor_kinds
                        .insert((descriptor.site, descriptor.role), descriptor.kind);
                }
                SpirvDescriptorKind::UniformBuffer => {
                    let vector = *ty_v4u32.get_or_insert_with(|| {
                        let vector = self.id();
                        Self::op(&mut self.decls, 23, &[vector, self.ty_u32, 4]);
                        vector
                    });
                    self.ty_uniform_v4u32 = Some(vector);
                    let length = self.const_u32(4096);
                    let array = self.id();
                    Self::op(&mut self.decls, 28, &[array, vector, length]);
                    Self::op(&mut self.annotations, 71, &[array, 6, 16]);
                    let block = self.id();
                    Self::op(&mut self.decls, 30, &[block, array]);
                    Self::op(&mut self.annotations, 71, &[block, 2]);
                    Self::op(&mut self.annotations, 72, &[block, 0, 35, 0]);
                    let pointer = self.id();
                    Self::op(&mut self.decls, 32, &[pointer, 2, block]);
                    let element_pointer = self.id();
                    Self::op(&mut self.decls, 32, &[element_pointer, 2, vector]);
                    self.ty_uniform_ptr_v4 = Some(element_pointer);
                    let variable = self.id();
                    Self::op(&mut self.decls, 59, &[pointer, variable, 2]);
                    self.decorate_binding(variable, descriptor.set, descriptor.binding);
                    declared.push((
                        descriptor.set,
                        descriptor.binding,
                        descriptor.kind,
                        variable,
                    ));
                    self.descriptor_vars
                        .insert((descriptor.site, descriptor.role), variable);
                    self.descriptor_kinds
                        .insert((descriptor.site, descriptor.role), descriptor.kind);
                }
                SpirvDescriptorKind::SampledImage2d
                | SpirvDescriptorKind::SampledImage3d
                | SpirvDescriptorKind::SampledImageCube
                | SpirvDescriptorKind::SampledImage2dArray
                | SpirvDescriptorKind::StorageImage1d
                | SpirvDescriptorKind::StorageImage2d
                | SpirvDescriptorKind::StorageImage3d
                | SpirvDescriptorKind::StorageImage1dArray
                | SpirvDescriptorKind::StorageImage2dArray => {
                    let image = self.declare_image_type(descriptor.kind);
                    let pointer = self.id();
                    Self::op(&mut self.decls, 32, &[pointer, 0, image]);
                    let variable = self.id();
                    Self::op(&mut self.decls, 59, &[pointer, variable, 0]);
                    self.decorate_binding(variable, descriptor.set, descriptor.binding);
                    if !Self::is_storage_image(descriptor.kind) {
                        if self.ty_sampler.is_none() {
                            let sampler = self.id();
                            Self::op(&mut self.decls, 26, &[sampler]);
                            self.ty_sampler = Some(sampler);
                        }
                        self.declare_sampled_image_type(descriptor.kind, image);
                    }
                    declared.push((
                        descriptor.set,
                        descriptor.binding,
                        descriptor.kind,
                        variable,
                    ));
                    self.descriptor_vars
                        .insert((descriptor.site, descriptor.role), variable);
                    self.descriptor_kinds
                        .insert((descriptor.site, descriptor.role), descriptor.kind);
                }
                SpirvDescriptorKind::Sampler => {
                    let sampler = if let Some(sampler) = self.ty_sampler {
                        sampler
                    } else {
                        let sampler = self.id();
                        Self::op(&mut self.decls, 26, &[sampler]);
                        self.ty_sampler = Some(sampler);
                        sampler
                    };
                    let pointer = self.id();
                    Self::op(&mut self.decls, 32, &[pointer, 0, sampler]);
                    let variable = self.id();
                    Self::op(&mut self.decls, 59, &[pointer, variable, 0]);
                    self.decorate_binding(variable, descriptor.set, descriptor.binding);
                    declared.push((
                        descriptor.set,
                        descriptor.binding,
                        descriptor.kind,
                        variable,
                    ));
                    self.descriptor_vars
                        .insert((descriptor.site, descriptor.role), variable);
                    self.descriptor_kinds
                        .insert((descriptor.site, descriptor.role), descriptor.kind);
                }
            }
        }
    }

    fn const_u32(&mut self, bits: u32) -> u32 {
        if let Some(&id) = self.consts.get(&bits) {
            return id;
        }
        let id = self.id();
        Self::op(&mut self.decls, 43, &[self.ty_u32, id, bits]);
        self.consts.insert(bits, id);
        id
    }
    fn as_f32(&mut self, u: u32) -> u32 {
        let f = self.id();
        Self::op(&mut self.body, 124, &[self.ty_f32, f, u]);
        f
    }
    fn as_u32(&mut self, f: u32) -> u32 {
        let u = self.id();
        Self::op(&mut self.body, 124, &[self.ty_u32, u, f]);
        u
    }

    fn input_component(&mut self, row: u8, channel: u8) -> u32 {
        if let Some(&value) = self.input_values.get(&(row, channel)) {
            return value;
        }
        let Some(&variable) = self.input_locations.get(&row) else {
            return self.const_u32(0);
        };
        let vector = self.id();
        Self::op(&mut self.body, 61, &[self.ty_v4, vector, variable]);
        let component = self.id();
        Self::op(
            &mut self.body,
            81,
            &[self.ty_f32, component, vector, u32::from(channel)],
        );
        let value = self.as_u32(component);
        self.input_values.insert((row, channel), value);
        value
    }

    fn input_builtin_u32(&mut self, variable: Option<u32>) -> u32 {
        let Some(variable) = variable else {
            return self.const_u32(0);
        };
        let ty_i32 = self.ty_i32.expect("the signed integer type is declared");
        let signed = self.id();
        Self::op(&mut self.body, 61, &[ty_i32, signed, variable]);
        let value = self.id();
        Self::op(&mut self.body, 124, &[self.ty_u32, value, signed]);
        value
    }

    fn input_builtin_component(&mut self, variable: Option<u32>, component: u8) -> u32 {
        let Some(variable) = variable else {
            return self.const_u32(0);
        };
        let vector = self.id();
        Self::op(&mut self.body, 61, &[self.ty_v3_u32, vector, variable]);
        let value = self.id();
        Self::op(
            &mut self.body,
            81,
            &[self.ty_u32, value, vector, u32::from(component)],
        );
        value
    }

    fn input_value(&mut self, input: Input) -> u32 {
        match input {
            Input::VertexId => self.input_builtin_u32(self.input_vertex_id),
            Input::InstanceId => self.input_builtin_u32(self.input_instance_id),
            Input::PrimitiveId => self.input_builtin_u32(self.input_primitive_id),
            Input::Attribute { row, channel } => self.input_component(row, channel),
            Input::Position(channel) => {
                let Some(variable) = self.input_frag_coord else {
                    return self.const_u32(0);
                };
                let vector = self.id();
                Self::op(&mut self.body, 61, &[self.ty_v4, vector, variable]);
                let component = self.id();
                Self::op(
                    &mut self.body,
                    81,
                    &[self.ty_f32, component, vector, u32::from(channel)],
                );
                self.as_u32(component)
            }
            Input::GroupId(component) => {
                self.input_builtin_component(self.input_workgroup_id, component)
            }
            Input::ThreadIdInGroup(component) => {
                self.input_builtin_component(self.input_local_invocation_id, component)
            }
            Input::GroupInfo => self.const_u32(
                self.group_size
                    .0
                    .saturating_mul(self.group_size.1)
                    .saturating_mul(self.group_size.2),
            ),
            Input::FrontFace
            | Input::Ancillary
            | Input::SampleCoverage
            | Input::FixedPosition
            | Input::LineStipple
            | Input::Barycentric { .. }
            | Input::MeshGroup
            | Input::MergedWaveInfo => self.const_u32(0),
        }
    }

    fn interp_attribute(interp: &Interp) -> &io::Attribute {
        match interp {
            Interp::Interpolated { attribute, .. }
            | Interp::Vertex { attribute, .. }
            | Interp::Weighted { attribute } => attribute,
        }
    }

    fn store_export<'a>(
        &mut self,
        variable: u32,
        exports: impl Iterator<Item = &'a io::Export>,
        default_alpha: bool,
    ) {
        let mut values = [None; 4];
        for export in exports {
            for (component, value) in export.values.iter().enumerate() {
                if value.is_some() {
                    values[component] = *value;
                }
            }
        }
        let components: [u32; 4] = std::array::from_fn(|component| {
            let value = values[component].and_then(|value| self.vals.get(&value).copied());
            if let Some(value) = values[component]
                && self.fallback_instructions.len() < 64
                && !self.vals.contains_key(&value)
            {
                self.fallback_instructions
                    .push(format!("unresolved stage output {value:?}"));
            }
            let value = value.unwrap_or_else(|| {
                self.const_u32(if component == 3 && default_alpha {
                    1.0f32.to_bits()
                } else {
                    0
                })
            });
            self.as_f32(value)
        });
        let vector = self.id();
        Self::op(
            &mut self.body,
            80,
            &[self.ty_v4, vector, components[0], components[1], components[2], components[3]],
        );
        Self::op(&mut self.body, 62, &[variable, vector]);
    }

    fn store_stage_outputs(&mut self, io: &Io) {
        if self.stage == HwStage::Vs {
            let position = io.exports.iter().filter(|export| {
                export.target == Target::Position(0)
            });
            self.store_export(self.var_pos, position, true);
            let locations: Vec<_> = self
                .output_locations
                .iter()
                .map(|(&row, &variable)| (row, variable))
                .collect();
            for (row, variable) in locations {
                let params = io.exports.iter().filter(|export| {
                    matches!(export.target, Target::Param { row: output, .. } if u32::from(output) == row)
                });
                self.store_export(variable, params, true);
            }
        } else if self.stage == HwStage::Ps {
            let locations: Vec<_> = self
                .color_outputs
                .iter()
                .map(|(&location, &variable)| (location, variable))
                .collect();
            for (location, variable) in locations {
                let colors = io.exports.iter().filter(|export| {
                    export.target == Target::Color(location)
                });
                self.store_export(variable, colors, true);
            }
        }
    }

    fn read_operand(&mut self, inst: &Inst, operand: &Operand) -> u32 {
        let value = match *operand {
            Operand::Vector { reg, .. } => inst.read(Reg::V(reg)),
            Operand::Scalar { code, .. } => inst.read(Reg::S(code)),
            _ => None,
        };
        match operand {
            Operand::Literal(bits) => self.const_u32(*bits),
            Operand::Const(code) => self.const_u32(inline_const_bits(*code)),
            _ => value
                .and_then(|value| self.vals.get(&value).copied())
                .unwrap_or_else(|| self.const_u32(0)),
        }
    }

    fn read_operand_dword(&mut self, inst: &Inst, operand: &Operand, dword: u8) -> u32 {
        if dword == 0 {
            return self.read_operand(inst, operand);
        }
        let value = match *operand {
            Operand::Scalar { code, dwords } if dword < dwords => {
                inst.read(Reg::S(code + dword))
            }
            _ => None,
        };
        value
            .and_then(|value| self.vals.get(&value).copied())
            .unwrap_or_else(|| self.const_u32(0))
    }

    fn read_op(&mut self, inst: &Inst, idx: usize) -> u32 {
        let opnd = match &inst.fields {
            crate::gfx10::Fields::Sop { src, .. } => src.get(idx).copied(),
            crate::gfx10::Fields::Valu(v) => v.src.get(idx).copied(),
            _ => None,
        };
        match opnd {
            Some(operand) => self.read_operand(inst, &operand),
            _ => inst
                .reads
                .get(idx)
                .and_then(|(_, v)| self.vals.get(v).copied())
                .unwrap_or_else(|| self.const_u32(0)),
        }
    }

    fn lower_image_sample(&mut self, inst: &Inst, site: Site) -> Result<(), ShaderError> {
        let Some(&image_variable) = self.descriptor_vars.get(&(site, Role::Resource)) else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image sample without a Vulkan image binding",
            });
        };
        let Some(&sampler_variable) = self.descriptor_vars.get(&(site, Role::Sampler)) else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image sample without a Vulkan sampler binding",
            });
        };
        let Fields::Image { addr, .. } = &inst.fields else {
            unreachable!("image sample has image instruction fields");
        };
        let kind = self
            .descriptor_kinds
            .get(&(site, Role::Resource))
            .copied()
            .ok_or(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image sample without a declared image type",
            })?;
        let coordinate_count = match kind {
            SpirvDescriptorKind::SampledImage2d => 2,
            SpirvDescriptorKind::SampledImage3d
            | SpirvDescriptorKind::SampledImageCube
            | SpirvDescriptorKind::SampledImage2dArray => 3,
            _ => {
                return Err(ShaderError::Unsupported {
                    offset: inst.machine.offset,
                    what: "sampling from a non-sampled image descriptor",
                });
            }
        };
        let mut address_registers = Vec::new();
        for operand in addr {
            if let Operand::Vector { reg, dwords } = *operand {
                address_registers.extend((0..dwords).map(|lane| reg + lane));
            }
        }
        let explicit_lod = inst.name() == "image_sample_lz" || inst.name() == "image_sample_l";
        if address_registers.len() < coordinate_count
            || inst.name() == "image_sample_l" && address_registers.len() <= coordinate_count
        {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image sample without all texture coordinates or its explicit LOD",
            });
        }
        let mut coordinates = Vec::with_capacity(coordinate_count as usize);
        for &register in &address_registers[..coordinate_count as usize] {
            let value = inst
                .read(Reg::V(register))
                .and_then(|value| self.vals.get(&value).copied())
                .ok_or(ShaderError::Unsupported {
                    offset: inst.machine.offset,
                    what: "an unavailable texture-coordinate value",
                })?;
            coordinates.push(self.as_f32(value));
        }
        let coordinate_type = self.vector_type(self.ty_f32, coordinate_count as u32);
        let coordinate_value = self.id();
        Self::op(
            &mut self.body,
            80,
            &std::iter::once(coordinate_type)
                .chain(std::iter::once(coordinate_value))
                .chain(coordinates)
                .collect::<Vec<_>>(),
        );
        let image = self.id();
        let image_type = *self
            .image_types
            .get(&kind)
            .expect("sampled image type declared");
        Self::op(&mut self.body, 61, &[image_type, image, image_variable]);
        let sampler = self.id();
        let sampler_type = self.ty_sampler.expect("sampler type declared");
        Self::op(
            &mut self.body,
            61,
            &[sampler_type, sampler, sampler_variable],
        );
        let sampled_image = self.id();
        let sampled_image_type = *self
            .sampled_image_types
            .get(&kind)
            .expect("sampled image type declared");
        Self::op(
            &mut self.body,
            86,
            &[sampled_image_type, sampled_image, image, sampler],
        );
        let result = self.id();
        if explicit_lod {
            let lod = if inst.name() == "image_sample_lz" {
                self.const_f32(0.0)
            } else {
                let register = address_registers[coordinate_count as usize];
                let value = inst
                    .read(Reg::V(register))
                    .and_then(|value| self.vals.get(&value).copied())
                    .ok_or(ShaderError::Unsupported {
                        offset: inst.machine.offset,
                        what: "an unavailable explicit image LOD",
                    })?;
                self.as_f32(value)
            };
            Self::op(
                &mut self.body,
                88,
                &[self.ty_v4, result, sampled_image, coordinate_value, 2, lod],
            );
        } else if inst.name() == "image_sample" {
            Self::op(
                &mut self.body,
                87,
                &[self.ty_v4, result, sampled_image, coordinate_value],
            );
        } else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "image sampling gradients, comparison, or gather instructions",
            });
        }
        for (index, &(_, output)) in inst.writes.iter().enumerate() {
            if index >= 4 {
                break;
            }
            let component = self.id();
            Self::op(
                &mut self.body,
                81,
                &[self.ty_f32, component, result, index as u32],
            );
            let bits = self.as_u32(component);
            self.vals.insert(output, bits);
        }
        Ok(())
    }

    fn lower_image_store(&mut self, inst: &Inst, site: Site) -> Result<(), ShaderError> {
        let Some(&image_variable) = self.descriptor_vars.get(&(site, Role::Resource)) else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image store without a Vulkan storage-image binding",
            });
        };
        let Fields::Image {
            data,
            addr,
            dmask,
            dim,
            ..
        } = &inst.fields
        else {
            unreachable!("image store has image instruction fields");
        };
        if !matches!(inst.name(), "image_store" | "image_store_mip") {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "packed image stores",
            });
        }
        let coordinate_count: usize = match *dim {
            0 => 1,
            1 => 2,
            2 => 3,
            4 => 2,
            5 => 3,
            _ => {
                return Err(ShaderError::Unsupported {
                    offset: inst.machine.offset,
                    what: "an unsupported image-store dimension",
                });
            }
        };
        let kind = self
            .descriptor_kinds
            .get(&(site, Role::Resource))
            .copied()
            .ok_or(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image store without a declared image type",
            })?;
        if !Self::is_storage_image(kind) {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image store bound to a non-storage image descriptor",
            });
        }
        let mut address_registers = Vec::new();
        for operand in addr {
            if let Operand::Vector { reg, dwords } = *operand {
                address_registers.extend((0..dwords).map(|lane| reg + lane));
            }
        }
        let mipmapped = inst.name() == "image_store_mip";
        if address_registers.len() < coordinate_count + if mipmapped { 1 } else { 0 } {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image store without its coordinates or mip level",
            });
        }
        let mut coordinates = Vec::with_capacity(coordinate_count);
        for &register in &address_registers[..coordinate_count] {
            let value = inst
                .read(Reg::V(register))
                .and_then(|value| self.vals.get(&value).copied())
                .ok_or(ShaderError::Unsupported {
                    offset: inst.machine.offset,
                    what: "an unavailable image-store coordinate",
                })?;
            let coordinate = self.id();
            let ty_i32 = self.int32_type();
            Self::op(&mut self.body, 124, &[ty_i32, coordinate, value]);
            coordinates.push(coordinate);
        }
        let ty_i32 = self.int32_type();
        let coordinate_type = self.vector_type(ty_i32, coordinate_count as u32);
        let coordinate_value = self.id();
        let mut coordinate_operands = vec![coordinate_type, coordinate_value];
        coordinate_operands.extend(coordinates);
        Self::op(&mut self.body, 80, &coordinate_operands);

        let image_type = *self
            .image_types
            .get(&kind)
            .expect("storage image type declared");
        let image = self.id();
        Self::op(&mut self.body, 61, &[image_type, image, image_variable]);
        let data_reg = match *data {
            Operand::Vector { reg, .. } => reg,
            _ => {
                return Err(ShaderError::Unsupported {
                    offset: inst.machine.offset,
                    what: "an image store whose data is not in VGPRs",
                });
            }
        };
        let mask = if *dmask == 0 { 1 } else { *dmask };
        let mut values = [None; 4];
        let mut source_index = 0u8;
        for component in 0..4 {
            if mask & (1 << component) == 0 {
                continue;
            }
            let register = data_reg + source_index;
            let value = inst
                .read(Reg::V(register))
                .and_then(|value| self.vals.get(&value).copied())
                .ok_or(ShaderError::Unsupported {
                    offset: inst.machine.offset,
                    what: "an unavailable image-store texel component",
                })?;
            values[component as usize] = Some(self.as_f32(value));
            source_index += 1;
        }
        if mask != 0xf {
            let existing = self.id();
            Self::op(
                &mut self.body,
                98,
                &[self.ty_v4, existing, image, coordinate_value],
            );
            for component in 0..4 {
                if values[component].is_none() {
                    let value = self.id();
                    Self::op(
                        &mut self.body,
                        81,
                        &[self.ty_f32, value, existing, component as u32],
                    );
                    values[component] = Some(value);
                }
            }
        }
        let texel = self.id();
        Self::op(
            &mut self.body,
            80,
            &[
                self.ty_v4,
                texel,
                values[0].expect("all image-store channels are populated"),
                values[1].expect("all image-store channels are populated"),
                values[2].expect("all image-store channels are populated"),
                values[3].expect("all image-store channels are populated"),
            ],
        );
        // Vulkan storage-image mip selection is part of the bound view; the
        // GFX10 instruction's trailing mip selector is not a texel coordinate.
        Self::op(&mut self.body, 99, &[image, coordinate_value, texel]);
        Ok(())
    }

    fn lower_image_fetch(&mut self, inst: &Inst, site: Site) -> Result<(), ShaderError> {
        let Some(&image_variable) = self.descriptor_vars.get(&(site, Role::Resource)) else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image fetch without a Vulkan image binding",
            });
        };
        let Fields::Image { addr, dim, .. } = &inst.fields else {
            unreachable!("image fetch has image instruction fields");
        };
        if *dim != 1 {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "image fetch dimensions other than 2D",
            });
        }
        let Some(coordinates) = addr.first() else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image fetch without coordinates",
            });
        };
        let (base, dwords) = match *coordinates {
            Operand::Vector { reg, dwords } => (Reg::V(reg), dwords),
            Operand::Scalar { code, dwords } => (Reg::S(code), dwords),
            _ => {
                return Err(ShaderError::Unsupported {
                    offset: inst.machine.offset,
                    what: "an image fetch without register coordinates",
                });
            }
        };
        if dwords == 0 {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image fetch without coordinate dwords",
            });
        }
        let mut coordinates = Vec::with_capacity(2);
        for lane in 0..2 {
            let register = if lane < dwords {
                match base {
                    Reg::V(reg) => reg.checked_add(lane).map(Reg::V),
                    Reg::S(reg) => reg.checked_add(lane).map(Reg::S),
                    _ => None,
                }
            } else {
                None
            };
            let value = register
                .and_then(|reg| inst.read(reg))
                .and_then(|value| self.vals.get(&value).copied())
                .unwrap_or_else(|| self.const_u32(0));
            let ty_i32 = self.int32_type();
            let coordinate = self.id();
            Self::op(&mut self.body, 124, &[ty_i32, coordinate, value]);
            coordinates.push(coordinate);
        }
        let ty_i32 = self.int32_type();
        let ty_v2i32 = match self.ty_v2i32 {
            Some(ty) => ty,
            None => {
                let ty = self.id();
                Self::op(&mut self.decls, 23, &[ty, ty_i32, 2]);
                self.ty_v2i32 = Some(ty);
                ty
            }
        };
        let coordinate = self.id();
        Self::op(
            &mut self.body,
            80,
            &[ty_v2i32, coordinate, coordinates[0], coordinates[1]],
        );
        let image = self.id();
        Self::op(
            &mut self.body,
            61,
            &[
                *self
                    .image_types
                    .get(
                        self.descriptor_kinds
                            .get(&(site, Role::Resource))
                            .expect("fetch descriptor dimension declared"),
                    )
                    .expect("sampled 2D image type declared"),
                image,
                image_variable,
            ],
        );
        let lod = self.id();
        Self::op(&mut self.decls, 43, &[ty_i32, lod, 0]);
        let result = self.id();
        Self::op(
            &mut self.body,
            95,
            &[self.ty_v4, result, image, coordinate, 2, lod],
        );
        for (index, &(_, output)) in inst.writes.iter().enumerate() {
            if index >= 4 {
                break;
            }
            let component = self.id();
            Self::op(
                &mut self.body,
                81,
                &[self.ty_f32, component, result, index as u32],
            );
            let bits = self.as_u32(component);
            self.vals.insert(output, bits);
        }
        Ok(())
    }

    fn const_f32(&mut self, value: f32) -> u32 {
        let bits = value.to_bits();
        let id = self.id();
        Self::op(&mut self.decls, 43, &[self.ty_f32, id, bits]);
        id
    }

    fn add_u32(&mut self, left: u32, right: u32) -> u32 {
        let result = self.id();
        Self::op(&mut self.body, 128, &[self.ty_u32, result, left, right]);
        result
    }

    fn buffer_element_pointer(&mut self, variable: u32, index: u32) -> u32 {
        let pointer = self.id();
        let zero = self.const_u32(0);
        Self::op(
            &mut self.body,
            65,
            &[
                self.ty_storage_ptr_u32
                    .expect("storage-buffer element pointer declared"),
                pointer,
                variable,
                zero,
                index,
            ],
        );
        pointer
    }

    fn uniform_buffer_element(&mut self, variable: u32, index: u32, component: u32) -> u32 {
        let pointer = self.id();
        let zero = self.const_u32(0);
        Self::op(
            &mut self.body,
            65,
            &[
                self.ty_uniform_ptr_v4
                    .expect("uniform-buffer element pointer declared"),
                pointer,
                variable,
                zero,
                index,
            ],
        );
        let vector = self.id();
        Self::op(
            &mut self.body,
            61,
            &[
                self.ty_uniform_v4u32
                    .expect("uniform-buffer vector type declared"),
                vector,
                pointer,
            ],
        );
        let value = self.id();
        Self::op(&mut self.body, 77, &[self.ty_u32, value, vector, component]);
        value
    }

    fn lower_scalar_buffer_load(&mut self, inst: &Inst, site: Site) -> Result<(), ShaderError> {
        let Fields::Smem {
            data: Some(Operand::Scalar { .. }),
            offset,
            soffset,
            ..
        } = &inst.fields
        else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "a scalar buffer load without scalar destination registers",
            });
        };
        let Some(&variable) = self.descriptor_vars.get(&(site, Role::Resource)) else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "a scalar buffer load without a Vulkan buffer descriptor",
            });
        };
        let base = self.const_u32(*offset as u32);
        let soffset = self.read_operand(inst, soffset);
        let byte_offset = self.add_u32(base, soffset);
        let shift = self.const_u32(2);
        let word_offset = self.id();
        Self::op(
            &mut self.body,
            194,
            &[self.ty_u32, word_offset, byte_offset, shift],
        );
        let kind = self
            .descriptor_kinds
            .get(&(site, Role::Resource))
            .copied()
            .ok_or(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "a scalar buffer load with an unknown descriptor kind",
            })?;
        if !matches!(
            kind,
            SpirvDescriptorKind::StorageBuffer | SpirvDescriptorKind::UniformBuffer
        ) {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "a scalar buffer load from a non-buffer descriptor",
            });
        }
        for (index, &(_, value)) in inst.writes.iter().enumerate() {
            let element = if index == 0 {
                word_offset
            } else {
                let delta = self.const_u32(index as u32);
                self.add_u32(word_offset, delta)
            };
            let loaded = if kind == SpirvDescriptorKind::StorageBuffer {
                let pointer = self.buffer_element_pointer(variable, element);
                let loaded = self.id();
                Self::op(&mut self.body, 61, &[self.ty_u32, loaded, pointer]);
                loaded
            } else {
                let shift = self.const_u32(2);
                let vector_index = self.id();
                Self::op(
                    &mut self.body,
                    194,
                    &[self.ty_u32, vector_index, element, shift],
                );
                let mask = self.const_u32(3);
                let component = self.id();
                Self::op(
                    &mut self.body,
                    199,
                    &[self.ty_u32, component, element, mask],
                );
                self.uniform_buffer_element(variable, vector_index, component)
            };
            self.vals.insert(value, loaded);
        }
        Ok(())
    }

    fn lower_buffer(&mut self, inst: &Inst, site: Site) -> Result<(), ShaderError> {
        let Fields::Buffer {
            data,
            addr,
            soffset,
            offset,
            offen,
            idxen,
            format,
            lds,
            tfe,
            ..
        } = &inst.fields
        else {
            unreachable!("buffer instruction has buffer fields");
        };
        let load = inst.name().starts_with("buffer_load_dword");
        let store = inst.name().starts_with("buffer_store_dword");
        if !load && !store {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "buffer formats, atomics, and cache-control instructions",
            });
        }
        if format.is_some() || *idxen || *lds || *tfe {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "typed, indexed, LDS, or fault-reporting buffer operations",
            });
        }
        let Some(&variable) = self.descriptor_vars.get(&(site, Role::Resource)) else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "a buffer operation without a Vulkan storage-buffer binding",
            });
        };
        let Some(data) = data else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "a buffer operation without data registers",
            });
        };
        let Operand::Vector {
            reg: data_reg,
            dwords,
        } = *data
        else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "a buffer operation whose data is not in VGPRs",
            });
        };
        let mut byte_offset = self.const_u32(u32::from(*offset));
        if *offen {
            let address = self.read_operand(inst, addr);
            byte_offset = self.add_u32(byte_offset, address);
        }
        let scalar_offset = self.read_operand(inst, soffset);
        byte_offset = self.add_u32(byte_offset, scalar_offset);
        let word_index = self.id();
        let shift = self.const_u32(2);
        Self::op(
            &mut self.body,
            194,
            &[self.ty_u32, word_index, byte_offset, shift],
        );
        let count = if load {
            inst.writes.len()
        } else {
            usize::from(dwords)
        };
        if count == 0 || count > 4 {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "buffer operations wider than four dwords",
            });
        }
        for index in 0..count {
            let element = if index == 0 {
                word_index
            } else {
                let delta = self.const_u32(index as u32);
                self.add_u32(word_index, delta)
            };
            let pointer = self.buffer_element_pointer(variable, element);
            if load {
                let value = self.id();
                Self::op(&mut self.body, 61, &[self.ty_u32, value, pointer]);
                self.vals.insert(inst.writes[index].1, value);
            } else {
                let value = self.read_operand(
                    inst,
                    &Operand::Vector {
                        reg: data_reg + index as u8,
                        dwords: 1,
                    },
                );
                Self::op(&mut self.body, 62, &[pointer, value]);
            }
        }
        Ok(())
    }

    fn lower_inst(&mut self, inst: &Inst, site: Site) -> Result<(), ShaderError> {
        if inst.name().starts_with("s_buffer_load_dword") {
            return self.lower_scalar_buffer_load(inst, site);
        }
        if inst.name() == "v_interp_p1_f32" || inst.name() == "v_interp_p1ll_f16" {
            // The paired second half is raised to a Vulkan fragment input
            // before emission; its partial barycentric sum is not used.
            return Ok(());
        }
        if inst.name().starts_with("image_sample") {
            return self.lower_image_sample(inst, site);
        }
        if inst.name().starts_with("image_store") {
            return self.lower_image_store(inst, site);
        }
        if inst.name().starts_with("image_load") {
            return self.lower_image_fetch(inst, site);
        }
        if matches!(inst.fields, Fields::Buffer { .. })
            && (inst.name().starts_with("buffer_load_") || inst.name().starts_with("buffer_store_"))
        {
            return self.lower_buffer(inst, site);
        }
        if matches!(inst.fields, Fields::Image { .. })
            && (inst.name().starts_with("image_load")
                || inst.name().starts_with("image_store")
                || inst.name().starts_with("image_gather")
                || inst.name().starts_with("image_get_lod"))
        {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "image stores, gather, or LOD instructions",
            });
        }
        let Some((_, out_v)) = inst.writes.first().copied() else {
            return Ok(());
        };
        let res = match inst.name() {
            "s_swappc_b64" if Self::is_external_vertex_fetch(self.stage, inst) => {
                // Native VS input metadata and Vulkan vertex input replace the
                // external fetch routine; the SGPR pair becomes its return PC.
                let return_pc = self.const_u32(
                    u32::try_from(inst.machine.offset)
                        .ok()
                        .and_then(|offset| offset.checked_add(4))
                        .expect("GFX10 code offsets fit in a dword"),
                );
                let high = self.const_u32(0);
                for (index, &(_, value)) in inst.writes.iter().enumerate() {
                    self.vals
                        .insert(value, if index == 0 { return_pc } else { high });
                }
                return Ok(());
            }
            "s_mov_b32" | "v_mov_b32" => self.read_op(inst, 0),
            "s_add_i32" | "s_add_u32" | "v_add_nc_u32" => {
                let (a, b, r) = (self.read_op(inst, 0), self.read_op(inst, 1), self.id());
                Self::op(&mut self.body, 128, &[self.ty_u32, r, a, b]);
                r
            }
            "s_sub_i32" | "s_sub_u32" | "v_sub_nc_u32" => {
                let (a, b, r) = (self.read_op(inst, 0), self.read_op(inst, 1), self.id());
                Self::op(&mut self.body, 130, &[self.ty_u32, r, a, b]);
                r
            }
            "s_mul_i32" | "v_mul_lo_u32" => {
                let (a, b, r) = (self.read_op(inst, 0), self.read_op(inst, 1), self.id());
                Self::op(&mut self.body, 132, &[self.ty_u32, r, a, b]);
                r
            }
            "s_and_b32" | "v_and_b32" => {
                let (a, b, r) = (self.read_op(inst, 0), self.read_op(inst, 1), self.id());
                Self::op(&mut self.body, 199, &[self.ty_u32, r, a, b]);
                r
            }
            "s_or_b32" | "v_or_b32" => {
                let (a, b, r) = (self.read_op(inst, 0), self.read_op(inst, 1), self.id());
                Self::op(&mut self.body, 197, &[self.ty_u32, r, a, b]);
                r
            }
            "s_xor_b32" | "v_xor_b32" => {
                let (a, b, r) = (self.read_op(inst, 0), self.read_op(inst, 1), self.id());
                Self::op(&mut self.body, 198, &[self.ty_u32, r, a, b]);
                r
            }
            "s_brev_b32" => {
                let source = self.read_op(inst, 0);
                let result = self.id();
                Self::op(
                    &mut self.body,
                    204,
                    &[self.ty_u32, result, source],
                );
                result
            }
            "s_and_b64" => {
                let Fields::Sop {
                    dst: Some(Operand::Scalar { .. }),
                    src,
                    ..
                } = &inst.fields
                else {
                    return Err(ShaderError::Unsupported {
                        offset: inst.machine.offset,
                        what: "a scalar 64-bit AND with unexpected operands",
                    });
                };
                let (Some(a), Some(b)) = (src.first(), src.get(1)) else {
                    return Err(ShaderError::Unsupported {
                        offset: inst.machine.offset,
                        what: "a scalar 64-bit AND without two sources",
                    });
                };
                let mut results = [0; 2];
                for (dword, result) in results.iter_mut().enumerate() {
                    let a = self.read_operand_dword(inst, a, dword as u8);
                    let b = self.read_operand_dword(inst, b, dword as u8);
                    let value = self.id();
                    Self::op(&mut self.body, 199, &[self.ty_u32, value, a, b]);
                    *result = value;
                    if let Some((_, written)) = inst.writes.get(dword) {
                        self.vals.insert(*written, value);
                    }
                }
                let zero = self.const_u32(0);
                let combined = self.id();
                Self::op(
                    &mut self.body,
                    197,
                    &[self.ty_u32, combined, results[0], results[1]],
                );
                let condition = self.id();
                Self::op(
                    &mut self.body,
                    171,
                    &[self.ty_bool, condition, combined, zero],
                );
                let yes = self.const_u32(1);
                let no = self.const_u32(0);
                let scc = self.id();
                Self::op(&mut self.body, 169, &[self.ty_u32, scc, condition, yes, no]);
                if let Some((_, written)) = inst.writes.get(2) {
                    self.vals.insert(*written, scc);
                }
                return Ok(());
            }
            "s_lshr_b32" | "s_lshl_b32" | "v_lshrrev_b32" | "v_lshlrev_b32" => {
                let (a, b) = (self.read_op(inst, 0), self.read_op(inst, 1));
                let mask = self.const_u32(31);
                let shift = self.id();
                Self::op(&mut self.body, 199, &[self.ty_u32, shift, b, mask]);
                let (value, amount) = if inst.name().ends_with("rev_b32") {
                    (b, a)
                } else {
                    (a, shift)
                };
                let amount = if inst.name().ends_with("rev_b32") {
                    let masked = self.id();
                    Self::op(&mut self.body, 199, &[self.ty_u32, masked, amount, mask]);
                    masked
                } else {
                    amount
                };
                let result = self.id();
                let opcode = if inst.name().contains("lshl") { 196 } else { 194 };
                Self::op(
                    &mut self.body,
                    opcode,
                    &[self.ty_u32, result, value, amount],
                );
                result
            }
            "v_lshl_add_u32"
            | "v_lshl_or_b32"
            | "v_add_lshl_u32"
            | "v_and_or_b32"
            | "v_or3_b32"
            | "v_xad_u32"
            | "v_add3_u32"
            | "v_xor3_b32" => {
                let (a, b, d) = (
                    self.read_op(inst, 0),
                    self.read_op(inst, 1),
                    self.read_op(inst, 2),
                );
                let result = match inst.name() {
                    "v_lshl_add_u32" | "v_lshl_or_b32" => {
                        let mask = self.const_u32(31);
                        let shift = self.id();
                        Self::op(&mut self.body, 199, &[self.ty_u32, shift, b, mask]);
                        let shifted = self.id();
                        Self::op(&mut self.body, 196, &[self.ty_u32, shifted, a, shift]);
                        let result = self.id();
                        let opcode = if inst.name() == "v_lshl_add_u32" {
                            128
                        } else {
                            197
                        };
                        Self::op(&mut self.body, opcode, &[self.ty_u32, result, shifted, d]);
                        result
                    }
                    "v_add_lshl_u32" => {
                        let sum = self.id();
                        Self::op(&mut self.body, 128, &[self.ty_u32, sum, a, b]);
                        let mask = self.const_u32(31);
                        let shift = self.id();
                        Self::op(&mut self.body, 199, &[self.ty_u32, shift, d, mask]);
                        let result = self.id();
                        Self::op(&mut self.body, 196, &[self.ty_u32, result, sum, shift]);
                        result
                    }
                    "v_and_or_b32" | "v_or3_b32" | "v_xad_u32" | "v_add3_u32"
                    | "v_xor3_b32" => {
                        let (first_op, second_op) = match inst.name() {
                            "v_and_or_b32" => (199, 197),
                            "v_or3_b32" => (197, 197),
                            "v_xad_u32" => (198, 128),
                            "v_add3_u32" => (128, 128),
                            _ => (198, 198),
                        };
                        let first = self.id();
                        Self::op(&mut self.body, first_op, &[self.ty_u32, first, a, b]);
                        let result = self.id();
                        Self::op(&mut self.body, second_op, &[self.ty_u32, result, first, d]);
                        result
                    }
                    _ => unreachable!(),
                };
                result
            }
            "s_cmp_lg_u32" | "s_cmp_eq_u32" | "s_cmp_lg_i32" | "s_cmp_eq_i32" => {
                let (a, b) = (self.read_op(inst, 0), self.read_op(inst, 1));
                let condition = self.id();
                let opcode = if inst.name().contains("_lg_") { 171 } else { 170 };
                Self::op(
                    &mut self.body,
                    opcode,
                    &[self.ty_bool, condition, a, b],
                );
                let yes = self.const_u32(1);
                let no = self.const_u32(0);
                let result = self.id();
                Self::op(
                    &mut self.body,
                    169,
                    &[self.ty_u32, result, condition, yes, no],
                );
                result
            }
            "s_cselect_b32" => {
                let Fields::Sop { src, .. } = &inst.fields else {
                    return Err(ShaderError::Unsupported {
                        offset: inst.machine.offset,
                        what: "a scalar conditional select with unexpected operands",
                    });
                };
                let (Some(yes_value), Some(no_value)) = (src.first(), src.get(1)) else {
                    return Err(ShaderError::Unsupported {
                        offset: inst.machine.offset,
                        what: "a scalar conditional select without two values",
                    });
                };
                let yes_value = self.read_operand(inst, yes_value);
                let no_value = self.read_operand(inst, no_value);
                let scc = inst
                    .read(Reg::Scc)
                    .and_then(|value| self.vals.get(&value).copied())
                    .unwrap_or_else(|| self.const_u32(0));
                let zero = self.const_u32(0);
                let condition = self.id();
                Self::op(
                    &mut self.body,
                    171,
                    &[self.ty_bool, condition, scc, zero],
                );
                let result = self.id();
                Self::op(
                    &mut self.body,
                    169,
                    &[self.ty_u32, result, condition, yes_value, no_value],
                );
                result
            }
            "v_cmp_neq_f32" | "v_cmp_ge_f32" | "v_cmp_le_f32" => {
                let a = self.read_op(inst, 0);
                let b = self.read_op(inst, 1);
                let (a, b) = (self.as_f32(a), self.as_f32(b));
                let comparison = self.id();
                let opcode = match inst.name() {
                    "v_cmp_neq_f32" => 183, // FUnordNotEqual
                    "v_cmp_ge_f32" => 190,  // FOrdGreaterThanEqual
                    "v_cmp_le_f32" => 188,  // FOrdLessThanEqual
                    _ => unreachable!(),
                };
                Self::op(&mut self.body, opcode, &[self.ty_bool, comparison, a, b]);
                let yes = self.const_u32(u32::MAX);
                let no = self.const_u32(0);
                let result = self.id();
                Self::op(
                    &mut self.body,
                    169,
                    &[self.ty_u32, result, comparison, yes, no],
                );
                if let Some((_, high)) = inst.writes.get(1) {
                    self.vals.insert(*high, no);
                }
                result
            }
            "v_cndmask_b32" => {
                let (a, b, mask) = (
                    self.read_op(inst, 0),
                    self.read_op(inst, 1),
                    self.read_op(inst, 2),
                );
                let zero = self.const_u32(0);
                let condition = self.id();
                Self::op(
                    &mut self.body,
                    171,
                    &[self.ty_bool, condition, mask, zero],
                );
                let result = self.id();
                Self::op(&mut self.body, 169, &[self.ty_u32, result, condition, b, a]);
                result
            }
            "v_add_f32" => {
                let (a, b) = (self.read_op(inst, 0), self.read_op(inst, 1));
                let (fa, fb, fr) = (self.as_f32(a), self.as_f32(b), self.id());
                Self::op(&mut self.body, 129, &[self.ty_f32, fr, fa, fb]);
                self.as_u32(fr)
            }
            "v_sub_f32" => {
                let (a, b) = (self.read_op(inst, 0), self.read_op(inst, 1));
                let (fa, fb, fr) = (self.as_f32(a), self.as_f32(b), self.id());
                Self::op(&mut self.body, 131, &[self.ty_f32, fr, fa, fb]);
                self.as_u32(fr)
            }
            "v_subrev_f32" => {
                let (a, b) = (self.read_op(inst, 0), self.read_op(inst, 1));
                let (fa, fb, result) = (self.as_f32(a), self.as_f32(b), self.id());
                Self::op(&mut self.body, 131, &[self.ty_f32, result, fb, fa]);
                self.as_u32(result)
            }
            "v_max_f32" => {
                let (a, b) = (self.read_op(inst, 0), self.read_op(inst, 1));
                let (fa, fb) = (self.as_f32(a), self.as_f32(b));
                let max = self.id();
                Self::op(&mut self.body, 12, &[self.ty_f32, max, self.ext_glsl, 40, fa, fb]);
                let (ia, ib) = (self.as_u32(fa), self.as_u32(fb));
                let either = self.id();
                Self::op(&mut self.body, 197, &[self.ty_u32, either, ia, ib]);
                let magnitude_mask = self.const_u32(0x7fff_ffff);
                let magnitude = self.id();
                Self::op(
                    &mut self.body,
                    199,
                    &[self.ty_u32, magnitude, either, magnitude_mask],
                );
                let zero = self.const_u32(0);
                let both_zero = self.id();
                Self::op(
                    &mut self.body,
                    170,
                    &[self.ty_bool, both_zero, magnitude, zero],
                );
                let zero_sign = self.id();
                Self::op(
                    &mut self.body,
                    199,
                    &[self.ty_u32, zero_sign, ia, ib],
                );
                let max = self.as_u32(max);
                let result = self.id();
                Self::op(
                    &mut self.body,
                    169,
                    &[self.ty_u32, result, both_zero, zero_sign, max],
                );
                result
            }
            "v_mul_f32" | "v_mul_legacy_f32" => {
                let (a, b) = (self.read_op(inst, 0), self.read_op(inst, 1));
                let (fa, fb, fr) = (self.as_f32(a), self.as_f32(b), self.id());
                Self::op(&mut self.body, 133, &[self.ty_f32, fr, fa, fb]);
                if inst.name() == "v_mul_f32" {
                    self.as_u32(fr)
                } else {
                    let zero = self.const_f32(0.0);
                    let a_zero = self.id();
                    let b_zero = self.id();
                    Self::op(&mut self.body, 180, &[self.ty_bool, a_zero, fa, zero]);
                    Self::op(&mut self.body, 180, &[self.ty_bool, b_zero, fb, zero]);
                    let either_zero = self.id();
                    Self::op(
                        &mut self.body,
                        166,
                        &[self.ty_bool, either_zero, a_zero, b_zero],
                    );
                    let product = self.id();
                    Self::op(
                        &mut self.body,
                        169,
                        &[self.ty_f32, product, either_zero, zero, fr],
                    );
                    self.as_u32(product)
                }
            }
            "v_med3_f32" => {
                let (a, b, c) = (
                    self.read_op(inst, 0),
                    self.read_op(inst, 1),
                    self.read_op(inst, 2),
                );
                let (a, b, c) = (self.as_f32(a), self.as_f32(b), self.as_f32(c));
                let min_ab = self.id();
                Self::op(&mut self.body, 12, &[self.ty_f32, min_ab, self.ext_glsl, 37, a, b]);
                let max_ab = self.id();
                Self::op(&mut self.body, 12, &[self.ty_f32, max_ab, self.ext_glsl, 40, a, b]);
                let min_max_c = self.id();
                Self::op(
                    &mut self.body,
                    12,
                    &[self.ty_f32, min_max_c, self.ext_glsl, 37, max_ab, c],
                );
                let result = self.id();
                Self::op(
                    &mut self.body,
                    12,
                    &[self.ty_f32, result, self.ext_glsl, 40, min_ab, min_max_c],
                );
                let min_with_c = self.id();
                Self::op(
                    &mut self.body,
                    12,
                    &[self.ty_f32, min_with_c, self.ext_glsl, 37, min_ab, c],
                );
                let nan_a = self.id();
                let nan_b = self.id();
                let nan_c = self.id();
                Self::op(&mut self.body, 183, &[self.ty_bool, nan_a, a, a]);
                Self::op(&mut self.body, 183, &[self.ty_bool, nan_b, b, b]);
                Self::op(&mut self.body, 183, &[self.ty_bool, nan_c, c, c]);
                let nan_ab = self.id();
                Self::op(
                    &mut self.body,
                    166,
                    &[self.ty_bool, nan_ab, nan_a, nan_b],
                );
                let nan = self.id();
                Self::op(&mut self.body, 166, &[self.ty_bool, nan, nan_ab, nan_c]);
                let selected = self.id();
                Self::op(
                    &mut self.body,
                    169,
                    &[self.ty_f32, selected, nan, min_with_c, result],
                );
                self.as_u32(selected)
            }
            "v_rcp_f32" => {
                let source = self.read_op(inst, 0);
                let source = self.as_f32(source);
                let one = self.const_f32(1.0);
                let result = self.id();
                Self::op(&mut self.body, 136, &[self.ty_f32, result, one, source]);
                self.as_u32(result)
            }
            "v_rsq_f32" => {
                let source = self.read_op(inst, 0);
                let source = self.as_f32(source);
                let result = self.id();
                Self::op(
                    &mut self.body,
                    12,
                    &[self.ty_f32, result, self.ext_glsl, 32, source],
                );
                self.as_u32(result)
            }
            "v_log_f32" => {
                let source = self.read_op(inst, 0);
                let source = self.as_f32(source);
                let result = self.id();
                Self::op(
                    &mut self.body,
                    12,
                    &[self.ty_f32, result, self.ext_glsl, 28, source],
                );
                self.as_u32(result)
            }
            "v_mad_legacy_f32" => {
                let (a, b, c) = (
                    self.read_op(inst, 0),
                    self.read_op(inst, 1),
                    self.read_op(inst, 2),
                );
                let (fa, fb, fc) = (self.as_f32(a), self.as_f32(b), self.as_f32(c));
                let product = self.id();
                Self::op(&mut self.body, 133, &[self.ty_f32, product, fa, fb]);
                let result = self.id();
                Self::op(&mut self.body, 129, &[self.ty_f32, result, product, fc]);
                self.as_u32(result)
            }
            "v_fma_f32" => {
                let (a, b, c) = (
                    self.read_op(inst, 0),
                    self.read_op(inst, 1),
                    self.read_op(inst, 2),
                );
                let (fa, fb, fc, fr) = (self.as_f32(a), self.as_f32(b), self.as_f32(c), self.id());
                Self::op(
                    &mut self.body,
                    12,
                    &[self.ty_f32, fr, self.ext_glsl, 50, fa, fb, fc],
                );
                self.as_u32(fr)
            }
            "v_fmac_f32" => {
                let (a, b) = (self.read_op(inst, 0), self.read_op(inst, 1));
                let Some(Operand::Vector { reg, .. }) = (match &inst.fields {
                    Fields::Valu(valu) => valu.dst,
                    _ => None,
                }) else {
                    return Err(ShaderError::Unsupported {
                        offset: inst.machine.offset,
                        what: "a vector multiply-accumulate without a VGPR destination",
                    });
                };
                let accumulator = inst
                    .read(Reg::V(reg))
                    .and_then(|value| self.vals.get(&value).copied())
                    .ok_or(ShaderError::Unsupported {
                        offset: inst.machine.offset,
                        what: "a vector multiply-accumulate without an accumulator value",
                    })?;
                let (fa, fb, fc, fr) = (
                    self.as_f32(a),
                    self.as_f32(b),
                    self.as_f32(accumulator),
                    self.id(),
                );
                Self::op(
                    &mut self.body,
                    12,
                    &[self.ty_f32, fr, self.ext_glsl, 50, fa, fb, fc],
                );
                self.as_u32(fr)
            }
            "v_fmaak_f32" | "v_fmamk_f32" => {
                let (a, b, c) = (
                    self.read_op(inst, 0),
                    self.read_op(inst, 1),
                    self.read_op(inst, 2),
                );
                let (fa, fb, fc, fr) =
                    (self.as_f32(a), self.as_f32(b), self.as_f32(c), self.id());
                Self::op(
                    &mut self.body,
                    12,
                    &[self.ty_f32, fr, self.ext_glsl, 50, fa, fb, fc],
                );
                self.as_u32(fr)
            }
            "v_exp_f32" => {
                let bits = self.read_op(inst, 0);
                let value = self.as_f32(bits);
                let result = self.id();
                Self::op(
                    &mut self.body,
                    12,
                    &[self.ty_f32, result, self.ext_glsl, 29, value],
                );
                self.as_u32(result)
            }
            "v_cvt_f32_i32"
            | "v_cvt_f32_u32"
            | "v_cvt_f32_ubyte0"
            | "v_cvt_f32_ubyte1"
            | "v_cvt_f32_ubyte2"
            | "v_cvt_f32_ubyte3" => {
                let mut value = self.read_op(inst, 0);
                if let Some(channel) = inst.name().strip_prefix("v_cvt_f32_ubyte") {
                    let shift = self.const_u32(
                        8 * u32::from(channel.as_bytes()[0] - b'0'),
                    );
                    let shifted = self.id();
                    Self::op(&mut self.body, 194, &[self.ty_u32, shifted, value, shift]);
                    let mask = self.const_u32(0xff);
                    let extracted = self.id();
                    Self::op(&mut self.body, 199, &[self.ty_u32, extracted, shifted, mask]);
                    value = extracted;
                }
                let (input_type, opcode) = if inst.name() == "v_cvt_f32_i32" {
                    let input_type = self.int32_type();
                    let signed = self.id();
                    Self::op(&mut self.body, 124, &[input_type, signed, value]);
                    (signed, 111)
                } else {
                    (value, 112)
                };
                let result = self.id();
                Self::op(&mut self.body, opcode, &[self.ty_f32, result, input_type]);
                self.as_u32(result)
            }
            _ => {
                if self.fallback_instructions.len() < 64 {
                    self.fallback_instructions.push(format!(
                        "{:#x}: {} machine={:?} fields={:?} reads={:?} writes={:?}",
                        inst.machine.offset,
                        inst.name(),
                        inst.machine,
                        inst.fields,
                        inst.reads,
                        inst.writes
                    ));
                }
                self.const_u32(0)
            }
        };
        self.vals.insert(out_v, res);
        Ok(())
    }

    fn is_external_vertex_fetch(stage: HwStage, inst: &Inst) -> bool {
        stage == HwStage::Vs
            && inst.name() == "s_swappc_b64"
            && inst.writes.len() == 2
            && matches!(
                &inst.fields,
                Fields::Sop {
                    dst: Some(Operand::Scalar {
                        code: dst,
                        dwords: 2
                    }),
                    src,
                    ..
                } if matches!(
                    src.first(),
                    Some(Operand::Scalar {
                        code: source,
                        dwords: 2
                    }) if source == dst
                )
            )
    }

    fn initialize_program_inputs(&mut self, p: &Program, io: &Io) {
        for &(value, input) in &io.inputs {
            let bits = self.input_value(input);
            self.vals.insert(value, bits);
        }
        let root_constant_inputs = self.root_constant_inputs.clone();
        for (value, offset) in root_constant_inputs {
            if let Some(bits) = self.load_root_constant(offset) {
                self.vals.insert(value, bits);
            }
        }
        let mut lowered_inputs: HashSet<_> = p
            .inputs
            .iter()
            .filter_map(|&(_, value)| {
                self.input_is_lowered_away(p, io, value, &mut HashSet::new())
                    .then_some(value)
            })
            .collect();
        lowered_inputs.extend(self.root_parameter_inputs.iter().filter_map(
            |(&value, &(root, slot, _))| {
                (root == crate::native::RootType::Descriptor
                    && self.descriptor_sets.contains(&u32::from(slot)))
                .then_some(value)
            },
        ));
        for &(reg, value) in &p.inputs {
            if matches!(reg, Reg::S(r) if r == EXEC || r == EXEC + 1) {
                let active_lanes = self.const_u32(u32::MAX);
                self.vals.insert(value, active_lanes);
            }
        }
        for &(site, ref interp) in &io.interps {
            let Some(output) = p.blocks
                .get(site.0)
                .and_then(|block| block.insts.get(site.1))
                .and_then(|inst| inst.writes.first())
                .map(|write| write.1)
            else {
                continue;
            };
            let attribute = Self::interp_attribute(interp);
            let value = self.input_component(attribute.row, attribute.channel);
            self.vals.insert(output, value);
        }
        for &(register, value) in &p.inputs {
            if lowered_inputs.contains(&value) {
                continue;
            }
            if !self.vals.contains_key(&value) {
                let zero = self.const_u32(0);
                // VGPRs absent from stage I/O metadata are undefined on entry.
                if matches!(register, Reg::V(_)) || !program_input_is_read(p, value) {
                    self.vals.insert(value, zero);
                    continue;
                }
                if self.fallback_instructions.len() < 64 {
                    let diagnostic = match self.root_parameter_inputs.get(&value) {
                        Some((root, slot, dword)) => format!(
                            "unmapped program input {value:?} from root {root:?} slot {slot} dword {dword}"
                        ),
                        None => format!("unmapped program input {value:?}"),
                    };
                    self.fallback_instructions.push(diagnostic);
                }
                self.vals.insert(value, zero);
            }
        }
    }

    fn structured_cfg_merges(p: &Program) -> Option<(Vec<usize>, Vec<Option<usize>>)> {
        if p.blocks.len() < 2
            || !p.blocks.iter().any(|block| !block.phis.is_empty())
            || p.blocks
                .iter()
                .filter(|block| matches!(block.exit, crate::ir::Exit::End))
                .count()
                != 1
        {
            return None;
        }
        let successors: Vec<Vec<usize>> = p.blocks.iter().map(|block| block.exit.successors()).collect();
        if successors.iter().flatten().any(|&target| target >= p.blocks.len()) {
            return None;
        }

        let mut indegree = vec![0usize; p.blocks.len()];
        for targets in &successors {
            for &target in targets {
                indegree[target] += 1;
            }
        }
        let mut ready: Vec<usize> = indegree
            .iter()
            .enumerate()
            .filter_map(|(block, &degree)| (degree == 0).then_some(block))
            .collect();
        let mut order = Vec::with_capacity(p.blocks.len());
        while let Some(block) = ready.pop() {
            order.push(block);
            for &target in &successors[block] {
                indegree[target] -= 1;
                if indegree[target] == 0 {
                    ready.push(target);
                }
            }
        }
        if order.len() != p.blocks.len() {
            return None;
        }

        let all: HashSet<usize> = (0..p.blocks.len()).collect();
        let mut postdominators: Vec<HashSet<usize>> = successors
            .iter()
            .enumerate()
            .map(|(block, targets)| {
                if targets.is_empty() {
                    HashSet::from([block])
                } else {
                    all.clone()
                }
            })
            .collect();
        loop {
            let mut changed = false;
            for &block in order.iter().rev() {
                if successors[block].is_empty() {
                    continue;
                }
                let mut common = all.clone();
                for &target in &successors[block] {
                    common.retain(|candidate| postdominators[target].contains(candidate));
                }
                common.insert(block);
                if common != postdominators[block] {
                    postdominators[block] = common;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        let distances = |start: usize| {
            let mut distances = vec![usize::MAX; p.blocks.len()];
            let mut queue = std::collections::VecDeque::from([start]);
            distances[start] = 0;
            while let Some(block) = queue.pop_front() {
                for &target in &successors[block] {
                    if distances[target] == usize::MAX {
                        distances[target] = distances[block] + 1;
                        queue.push_back(target);
                    }
                }
            }
            distances
        };
        let mut merges = vec![None; p.blocks.len()];
        for (block, exit) in p.blocks.iter().enumerate() {
            let crate::ir::Exit::Branch { taken, not_taken } = exit.exit else {
                continue;
            };
            let Some(branch) = exit.insts.last() else {
                return None;
            };
            if !matches!(branch.name(), "s_cbranch_scc0" | "s_cbranch_scc1")
                || branch.read(Reg::Scc).is_none()
            {
                return None;
            }
            let from_taken = distances(taken);
            let from_not_taken = distances(not_taken);
            merges[block] = postdominators[taken]
                .intersection(&postdominators[not_taken])
                .copied()
                .filter(|&candidate| candidate != block)
                .filter(|&candidate| {
                    from_taken[candidate] != usize::MAX
                        && from_not_taken[candidate] != usize::MAX
                })
                .min_by_key(|&candidate| {
                    (
                        from_taken[candidate] + from_not_taken[candidate],
                        from_taken[candidate].max(from_not_taken[candidate]),
                        candidate,
                    )
                });
            merges[block]?;
        }
        Some((order, merges))
    }

    fn lower_program(&mut self, p: &Program, io: &Io) -> Result<(), ShaderError> {
        Self::op(
            &mut self.body,
            54,
            &[self.ty_void, self.fn_main, 0, self.ty_fn],
        );
        if let Some((order, merges)) = Self::structured_cfg_merges(p) {
            self.lower_structured_program(p, io, &order, &merges)?;
        } else {
            let lbl = self.id();
            Self::op(&mut self.body, 248, &[lbl]);
            self.initialize_program_inputs(p, io);
            for (block_index, blk) in p.blocks.iter().enumerate() {
                for (inst_index, inst) in blk.insts.iter().enumerate() {
                    let site = (block_index, inst_index);
                    if self.elided_descriptor_loads.contains(&site)
                        || io.interps.iter().any(|(site, _)| *site == (block_index, inst_index))
                    {
                        continue;
                    }
                    self.lower_inst(inst, site)?;
                }
            }
            self.store_stage_outputs(io);
            Self::op(&mut self.body, 253, &[]);
        }
        Self::op(&mut self.body, 56, &[]);
        Ok(())
    }

    fn lower_structured_program(
        &mut self,
        p: &Program,
        io: &Io,
        order: &[usize],
        merges: &[Option<usize>],
    ) -> Result<(), ShaderError> {
        let labels: Vec<u32> = (0..p.blocks.len()).map(|_| self.id()).collect();
        for (position, &block_index) in order.iter().enumerate() {
            Self::op(&mut self.body, 248, &[labels[block_index]]);
            let block = &p.blocks[block_index];
            for phi in &block.phis {
                if phi.args.len() != block.preds.len() {
                    return Err(ShaderError::Unsupported {
                        offset: block.offset,
                        what: "a control-flow phi with mismatched predecessor inputs",
                    });
                }
                let result = self.id();
                let mut operands = vec![self.ty_u32, result];
                for (&argument, &predecessor) in phi.args.iter().zip(&block.preds) {
                    let value = self.vals.get(&argument).copied().unwrap_or_else(|| {
                        self.fallback_instructions
                            .push(format!("unmapped phi input {argument:?}"));
                        self.const_u32(0)
                    });
                    operands.extend([value, labels[predecessor]]);
                }
                Self::op(&mut self.body, 245, &operands);
                self.vals.insert(phi.value, result);
            }
            if position == 0 {
                self.initialize_program_inputs(p, io);
            }
            for (inst_index, inst) in block.insts.iter().enumerate() {
                let site = (block_index, inst_index);
                if self.elided_descriptor_loads.contains(&site)
                    || io.interps.iter().any(|(site, _)| *site == (block_index, inst_index))
                {
                    continue;
                }
                self.lower_inst(inst, site)?;
            }
            match block.exit {
                crate::ir::Exit::Jump(target) => {
                    Self::op(&mut self.body, 249, &[labels[target]]);
                }
                crate::ir::Exit::Branch { taken, not_taken } => {
                    let branch = block.insts.last().expect("branch block has an instruction");
                    let condition_value = branch
                        .read(Reg::Scc)
                        .and_then(|value| self.vals.get(&value).copied())
                        .ok_or(ShaderError::Unsupported {
                            offset: branch.machine.offset,
                            what: "a scalar conditional branch without a condition value",
                        })?;
                    let zero = self.const_u32(0);
                    let condition = self.id();
                    Self::op(
                        &mut self.body,
                        171,
                        &[self.ty_bool, condition, condition_value, zero],
                    );
                    let condition = if branch.name() == "s_cbranch_scc0" {
                        let inverted = self.id();
                        Self::op(&mut self.body, 168, &[self.ty_bool, inverted, condition]);
                        inverted
                    } else {
                        condition
                    };
                    Self::op(
                        &mut self.body,
                        247,
                        &[labels[merges[block_index].expect("branch merge was analyzed")], 0],
                    );
                    Self::op(
                        &mut self.body,
                        250,
                        &[condition, labels[taken], labels[not_taken]],
                    );
                }
                crate::ir::Exit::End => {
                    self.store_stage_outputs(io);
                    Self::op(&mut self.body, 253, &[]);
                }
                crate::ir::Exit::Indirect => {
                    return Err(ShaderError::Unsupported {
                        offset: block.offset,
                        what: "an indirect control-flow exit",
                    });
                }
            }
        }
        Ok(())
    }
    fn finish(self) -> Vec<u32> {
        let mut out = vec![0x07230203, 0x00010300, 0, self.next_id, 0];
        out.extend(self.header);
        out.extend(self.annotations);
        out.extend(self.decls);
        out.extend(self.body);
        out
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::gfx10::{Encoding, Instruction, Valu};
    use crate::ir::Block;

    #[test]
    fn initializes_exec_mask_inputs_to_all_active_lanes() {
        let program = Program {
            wave64: false,
            vgprs: 1,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: Vec::new(),
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![(Reg::S(EXEC), Value(0)), (Reg::S(EXEC + 1), Value(1))],
        };
        let mut builder = SpirvBuilder::new(HwStage::Vs, (1, 1, 1));
        builder
            .lower_program(&program, &Io::default())
            .expect("lower initial EXEC inputs");

        assert!(builder.fallback_instructions.is_empty());
        let all_active_lanes = builder.const_u32(u32::MAX);
        assert_eq!(builder.vals[&Value(0)], all_active_lanes);
        assert_eq!(builder.vals[&Value(1)], all_active_lanes);
    }

    #[test]
    fn lowers_acyclic_scalar_branch_and_phi() {
        let compare = Inst {
            machine: Instruction::new(0, Encoding::Sopc, 0x006, vec![0]),
            fields: Fields::Sop {
                dst: None,
                src: vec![Operand::Literal(1), Operand::Literal(1)],
                imm: None,
            },
            reads: Vec::new(),
            writes: vec![(Reg::Scc, Value(1))],
        };
        let branch = Inst {
            machine: Instruction::new(4, Encoding::Sopp, 0x005, vec![0]),
            fields: Fields::Sopp { imm: 1 },
            reads: vec![(Reg::Scc, Value(1))],
            writes: Vec::new(),
        };
        let move_value = |offset, value, bits| Inst {
            machine: Instruction::new(offset, Encoding::Sop1, 0x003, vec![0]),
            fields: Fields::Sop {
                dst: Some(Operand::Scalar {
                    code: 2,
                    dwords: 1,
                }),
                src: vec![Operand::Literal(bits)],
                imm: None,
            },
            reads: Vec::new(),
            writes: vec![(Reg::S(2), Value(value))],
        };
        let program = Program {
            wave64: false,
            vgprs: 1,
            blocks: vec![
                Block {
                    offset: 0,
                    preds: Vec::new(),
                    phis: Vec::new(),
                    insts: vec![compare, branch],
                    exit: crate::ir::Exit::Branch {
                        taken: 2,
                        not_taken: 1,
                    },
                },
                Block {
                    offset: 8,
                    preds: vec![0],
                    phis: Vec::new(),
                    insts: vec![move_value(8, 2, 11)],
                    exit: crate::ir::Exit::Jump(3),
                },
                Block {
                    offset: 12,
                    preds: vec![0],
                    phis: Vec::new(),
                    insts: vec![move_value(12, 3, 22)],
                    exit: crate::ir::Exit::Jump(3),
                },
                Block {
                    offset: 16,
                    preds: vec![1, 2],
                    phis: vec![crate::ir::Phi {
                        reg: Reg::S(2),
                        value: Value(4),
                        args: vec![Value(2), Value(3)],
                    }],
                    insts: Vec::new(),
                    exit: crate::ir::Exit::End,
                },
            ],
            inputs: Vec::new(),
        };
        let mut builder = SpirvBuilder::new(HwStage::Vs, (1, 1, 1));
        builder
            .lower_program(&program, &Io::default())
            .expect("lower a scalar branch and its phi");

        assert!(builder.fallback_instructions.is_empty());
        assert!(builder.body.iter().any(|word| *word as u16 == 245));
        assert!(builder.body.iter().any(|word| *word as u16 == 247));
        assert!(builder.body.iter().any(|word| *word as u16 == 250));
        validate_if_available(&builder.finish());
    }

    #[test]
    fn recognizes_root_address_inputs_used_only_by_elided_descriptor_loads() {
        let move_address = Inst {
            machine: Instruction::new(0, Encoding::Sop1, 0x03, vec![0]),
            fields: Fields::Sop {
                dst: Some(Operand::Scalar { code: 10, dwords: 1 }),
                src: vec![Operand::Scalar { code: 9, dwords: 1 }],
                imm: None,
            },
            reads: vec![(Reg::S(9), Value(1))],
            writes: vec![(Reg::S(10), Value(2))],
        };
        let descriptor_load = Inst {
            machine: Instruction::new(4, Encoding::Smem, 0x00a, vec![0, 0]),
            fields: Fields::Smem {
                data: Some(Operand::Scalar { code: 12, dwords: 1 }),
                base: Operand::Scalar { code: 10, dwords: 1 },
                offset: 0,
                soffset: Operand::Scalar {
                    code: crate::gfx10::NULL,
                    dwords: 1,
                },
                cache: Default::default(),
            },
            reads: vec![(Reg::S(10), Value(2))],
            writes: vec![(Reg::S(12), Value(3))],
        };
        let program = Program {
            wave64: false,
            vgprs: 1,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![move_address, descriptor_load],
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![(Reg::S(9), Value(1))],
        };
        let mut builder = SpirvBuilder::new(HwStage::Ps, (1, 1, 1));
        builder.elided_descriptor_loads.insert((0, 1));

        assert!(builder.input_is_lowered_away(
            &program,
            &Io::default(),
            Value(1),
            &mut HashSet::new()
        ));
    }

    #[test]
    fn ignores_old_destination_read_for_full_exec_legacy_multiply() {
        let mut multiply = test_valu(
            Encoding::Vop2,
            0x007,
            vec![
                Operand::Scalar { code: 3, dwords: 1 },
                Operand::Vector { reg: 0, dwords: 1 },
            ],
        );
        multiply.reads.push((Reg::V(3), Value(9)));
        let program = Program {
            wave64: false,
            vgprs: 4,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![multiply],
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![(Reg::V(3), Value(9))],
        };
        let builder = SpirvBuilder::new(HwStage::Ps, (1, 1, 1));

        assert!(builder.input_is_lowered_away(
            &program,
            &Io::default(),
            Value(9),
            &mut HashSet::new()
        ));
    }

    #[test]
    fn lowers_external_vertex_fetch_swap_as_return_address() {
        let call = Inst {
            machine: Instruction::new(0x18, Encoding::Sop1, 0x21, vec![0xbe84_2104]),
            fields: Fields::Sop {
                dst: Some(Operand::Scalar { code: 4, dwords: 2 }),
                src: vec![Operand::Scalar { code: 4, dwords: 2 }],
                imm: None,
            },
            reads: vec![(Reg::S(4), Value(0)), (Reg::S(5), Value(1))],
            writes: vec![(Reg::S(4), Value(15)), (Reg::S(5), Value(16))],
        };
        let program = Program {
            wave64: false,
            vgprs: 1,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![call],
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![(Reg::S(4), Value(0)), (Reg::S(5), Value(1))],
        };
        let mut builder = SpirvBuilder::new(HwStage::Vs, (1, 1, 1));
        builder
            .lower_program(&program, &Io::default())
            .expect("lower external fetch call");

        assert!(builder.fallback_instructions.is_empty());
        let return_pc = builder.const_u32(0x1c);
        let high = builder.const_u32(0);
        assert_eq!(builder.vals[&Value(15)], return_pc);
        assert_eq!(builder.vals[&Value(16)], high);
    }

    #[test]
    fn leaves_nonmatching_swappc_for_fallback() {
        let call = Inst {
            machine: Instruction::new(0, Encoding::Sop1, 0x21, vec![0xbe84_2104]),
            fields: Fields::Sop {
                dst: Some(Operand::Scalar { code: 4, dwords: 2 }),
                src: vec![Operand::Scalar { code: 6, dwords: 2 }],
                imm: None,
            },
            reads: vec![(Reg::S(6), Value(0)), (Reg::S(7), Value(1))],
            writes: vec![(Reg::S(4), Value(2)), (Reg::S(5), Value(3))],
        };
        let mut builder = SpirvBuilder::new(HwStage::Vs, (1, 1, 1));
        builder.lower_inst(&call, (0, 0)).unwrap();

        assert_eq!(builder.fallback_instructions.len(), 1);
        assert!(builder.fallback_instructions[0].contains("s_swappc_b64"));
    }

    #[test]
    fn translates_standalone_fspx_compute_programs() {
        let mut packet = vec![0u8; 0x1c];
        packet[0x0c..0x12].copy_from_slice(&[1, 0, 1, 0, 1, 0]);
        let mut metadata = vec![0u8; 0x18];
        metadata[0..4].copy_from_slice(&0x403u32.to_le_bytes());
        metadata[4..8].copy_from_slice(&4u32.to_le_bytes());
        metadata[8..12].copy_from_slice(&1u32.to_le_bytes());
        let hash = [0u8; 0x14];
        let code = 0xbf81_0000u32.to_le_bytes();
        let sections = [
            (0u32, packet.as_slice()),
            (1, hash.as_slice()),
            (6, code.as_slice()),
            (7, metadata.as_slice()),
        ];
        let header_size = 0x10 + sections.len() * 0x10;
        let total_size = header_size + sections.iter().map(|(_, bytes)| bytes.len()).sum::<usize>();
        let mut fspx = vec![0u8; header_size];
        fspx[..4].copy_from_slice(b"FSPX");
        fspx[4..8].copy_from_slice(&1u32.to_le_bytes());
        fspx[8..12].copy_from_slice(&(sections.len() as u32).to_le_bytes());
        fspx[12..16].copy_from_slice(&(total_size as u32).to_le_bytes());
        let mut offset = header_size;
        for (index, (kind, bytes)) in sections.into_iter().enumerate() {
            let entry = 0x10 + index * 0x10;
            fspx[entry..entry + 4].copy_from_slice(&kind.to_le_bytes());
            fspx[entry + 4..entry + 8].copy_from_slice(&(offset as u32).to_le_bytes());
            fspx[entry + 8..entry + 12].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            fspx.extend_from_slice(bytes);
            offset += bytes.len();
        }

        let shader = translate_spirv(&fspx).unwrap();
        assert_eq!(shader.stage, HwStage::Cs);
        assert!(shader.fallback_instructions.is_empty());
        validate_if_available(&shader.words);
    }

    #[test]
    fn identifies_scalar_loads_used_only_for_root_descriptors() {
        let load = Inst {
            machine: Instruction::new(0, Encoding::Smem, 0x00a, vec![0, 0]),
            fields: Fields::Smem {
                data: Some(Operand::Scalar {
                    code: 0,
                    dwords: 4,
                }),
                base: Operand::Scalar {
                    code: 8,
                    dwords: 2,
                },
                offset: 0,
                soffset: Operand::Scalar {
                    code: crate::gfx10::NULL,
                    dwords: 1,
                },
                cache: Default::default(),
            },
            reads: Vec::new(),
            writes: (0..4)
                .map(|index| (Reg::S(index), Value(u32::from(index))))
                .collect(),
        };
        let use_descriptor = Inst {
            machine: Instruction::new(4, Encoding::Vop2, 0, vec![0]),
            fields: Fields::Sop {
                dst: None,
                src: Vec::new(),
                imm: None,
            },
            reads: (0..4)
                .map(|index| (Reg::S(index), Value(u32::from(index))))
                .collect(),
            writes: Vec::new(),
        };
        let program = Program {
            wave64: false,
            vgprs: 1,
            blocks: vec![crate::ir::Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![load, use_descriptor],
                exit: crate::ir::Exit::End,
            }],
            inputs: Vec::new(),
        };
        let resources = Resources {
            descriptors: vec![Descriptor {
                site: (1, 2),
                role: Role::Resource,
                source: Source::Loaded {
                    load: (0, 3),
                    first: 0,
                },
            }],
            ..Resources::default()
        };
        assert!(descriptor_load_sites(&program, &resources).is_empty());

        let resources = Resources {
            descriptors: vec![Descriptor {
                site: (0, 1),
                role: Role::Resource,
                source: Source::Loaded {
                    load: (0, 0),
                    first: 0,
                },
            }],
            ..Resources::default()
        };
        assert_eq!(
            descriptor_load_sites(&program, &resources),
            HashSet::from([(0, 0)])
        );
    }

    #[test]
    fn loads_root_constant_inputs_from_push_constants() {
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 1,
            layout: vec![
                crate::native::RootParam {
                    root: crate::native::RootType::Table,
                    table_offset_dwords: 0,
                    sgprs: 1,
                    base_register: 0,
                    user_data: 0,
                    slot: 0,
                },
                crate::native::RootParam {
                    root: crate::native::RootType::Constants,
                    table_offset_dwords: 0,
                    sgprs: 4,
                    base_register: 0,
                    user_data: 1,
                    slot: 1,
                },
            ],
            used: Vec::new(),
            io: crate::native::StageIo::default(),
            code: Vec::new(),
        };
        let resources = Resources {
            params: vec![(Value(1), 1, 3)],
            ..Resources::default()
        };
        assert_eq!(
            root_constant_inputs(&native, &resources),
            vec![(Value(1), 3)]
        );

        let program = Program {
            wave64: false,
            vgprs: 1,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: Vec::new(),
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![(Reg::S(0), Value(1))],
        };
        let mut builder = SpirvBuilder::new(HwStage::Cs, (1, 1, 1));
        builder.declare_root_constants(vec![(Value(1), 3)]);
        builder.lower_program(&program, &Io::default()).unwrap();

        assert!(builder.fallback_instructions.is_empty());
        assert!(builder.body.iter().any(|word| *word as u16 == 65));
        assert!(builder.body.iter().any(|word| *word as u16 == 61));
        validate_if_available(&builder.finish());
    }

    fn test_valu(name_encoding: Encoding, opcode: u16, operands: Vec<Operand>) -> Inst {
        let reads = operands
            .iter()
            .filter_map(|operand| match operand {
                Operand::Vector { reg, .. } => Some((Reg::V(*reg), Value(u32::from(*reg)))),
                Operand::Scalar { code, .. } => Some((Reg::S(*code), Value(u32::from(*code)))),
                _ => None,
            })
            .collect();
        Inst {
            machine: Instruction::new(0, name_encoding, opcode, vec![0]),
            fields: Fields::Valu(Valu {
                dst: Some(Operand::Vector { reg: 3, dwords: 1 }),
                src: operands,
                ..Valu::default()
            }),
            reads,
            writes: vec![(Reg::V(3), Value(3))],
        }
    }

    #[test]
    fn lowers_legacy_multiply_and_integer_shifts() {
        let mut builder = SpirvBuilder::new(HwStage::Vs, (1, 1, 1));
        for value in 0..3 {
            let constant = builder.const_u32(value);
            builder.vals.insert(Value(value), constant);
        }
        let multiply = test_valu(
            Encoding::Vop2,
            0x007,
            vec![
                Operand::Vector { reg: 0, dwords: 1 },
                Operand::Vector { reg: 1, dwords: 1 },
            ],
        );
        builder.lower_inst(&multiply, (0, 0)).unwrap();
        let shift = test_valu(
            Encoding::Sop2,
            0x020,
            vec![
                Operand::Scalar { code: 0, dwords: 1 },
                Operand::Scalar { code: 1, dwords: 1 },
            ],
        );
        builder.lower_inst(&shift, (0, 1)).unwrap();
        assert!(builder.fallback_instructions.is_empty());
        assert!(builder.body.iter().any(|word| *word as u16 == 133));
        assert!(builder.body.iter().any(|word| *word as u16 == 180));
        assert!(builder.body.iter().any(|word| *word as u16 == 194));
    }

    #[test]
    fn lowers_shift_add_u32_with_masked_shift_amount() {
        let mut builder = SpirvBuilder::new(HwStage::Cs, (1, 1, 1));
        for value in [Value(0), Value(6)] {
            let constant = builder.const_u32(value.0 + 1);
            builder.vals.insert(value, constant);
        }
        let inst = test_valu(
            Encoding::Vop3,
            838,
            vec![
                Operand::Scalar { code: 6, dwords: 1 },
                Operand::Const(131),
                Operand::Vector { reg: 0, dwords: 1 },
            ],
        );
        builder.lower_inst(&inst, (0, 0)).unwrap();

        assert!(builder.fallback_instructions.is_empty());
        assert!(builder.body.iter().any(|word| *word as u16 == 196));
        assert!(builder.body.iter().any(|word| *word as u16 == 128));
    }

    #[test]
    fn lowers_compute_fallback_float_and_bit_instructions() {
        let compare = |encoding, opcode, operands| {
            let mut inst = test_valu(encoding, opcode, operands);
            if let Fields::Valu(valu) = &mut inst.fields {
                valu.dst = Some(Operand::Scalar {
                    code: 106,
                    dwords: 2,
                });
            }
            inst.writes = vec![(Reg::S(106), Value(10)), (Reg::S(107), Value(11))];
            inst
        };
        let mut insts = vec![
            compare(
            Encoding::Vop3,
            13,
            vec![
                Operand::Vector { reg: 0, dwords: 1 },
                Operand::Vector { reg: 1, dwords: 1 },
            ],
            ),
            compare(
            Encoding::Vopc,
            6,
            vec![
                Operand::Vector { reg: 0, dwords: 1 },
                Operand::Vector { reg: 1, dwords: 1 },
            ],
            ),
            compare(
            Encoding::Vopc,
            3,
            vec![
                Operand::Vector { reg: 0, dwords: 1 },
                Operand::Vector { reg: 1, dwords: 1 },
            ],
            ),
        ];
        insts.push(Inst {
            machine: Instruction::new(0, Encoding::Sop2, 15, vec![0]),
            fields: Fields::Sop {
            dst: Some(Operand::Scalar {
                code: 18,
                dwords: 2,
            }),
            src: vec![
                Operand::Scalar {
                    code: 106,
                    dwords: 2,
                },
                Operand::Scalar {
                    code: 126,
                    dwords: 2,
                },
            ],
            imm: None,
            },
            reads: vec![
            (Reg::S(106), Value(20)),
            (Reg::S(107), Value(21)),
            (Reg::S(126), Value(4)),
            (Reg::S(127), Value(5)),
            ],
            writes: vec![
            (Reg::S(18), Value(30)),
            (Reg::S(19), Value(31)),
            (Reg::Scc, Value(32)),
            ],
        });
        insts.push(Inst {
            machine: Instruction::new(0, Encoding::Sop2, 10, vec![0]),
            fields: Fields::Sop {
            dst: Some(Operand::Scalar { code: 30, dwords: 1 }),
            src: vec![
                Operand::Literal(0x3f80_0000),
                Operand::Scalar { code: 29, dwords: 1 },
            ],
            imm: None,
            },
            reads: vec![(Reg::S(29), Value(29)), (Reg::Scc, Value(32))],
            writes: vec![(Reg::S(30), Value(33))],
        });

        for (encoding, opcode, operands) in [
            (
                Encoding::Vop2,
                5,
                vec![
                    Operand::Vector { reg: 0, dwords: 1 },
                    Operand::Vector { reg: 1, dwords: 1 },
                ],
            ),
            (
                Encoding::Vop3,
                343,
                vec![
                    Operand::Vector { reg: 0, dwords: 1 },
                    Operand::Vector { reg: 1, dwords: 1 },
                    Operand::Vector { reg: 2, dwords: 1 },
                ],
            ),
            (
                Encoding::Vop1,
                42,
                vec![Operand::Vector { reg: 0, dwords: 1 }],
            ),
            (
                Encoding::Vop1,
                46,
                vec![Operand::Vector { reg: 0, dwords: 1 }],
            ),
            (
                Encoding::Vop2,
                16,
                vec![
                    Operand::Vector { reg: 0, dwords: 1 },
                    Operand::Vector { reg: 1, dwords: 1 },
                ],
            ),
            (
                Encoding::Vop1,
                39,
                vec![Operand::Vector { reg: 2, dwords: 1 }],
            ),
        ] {
            insts.push(test_valu(encoding, opcode, operands));
        }

        insts.push(Inst {
            machine: Instruction::new(0, Encoding::Sop1, 11, vec![0]),
            fields: Fields::Sop {
                dst: Some(Operand::Scalar { code: 3, dwords: 1 }),
                src: vec![Operand::Scalar { code: 0, dwords: 1 }],
                imm: None,
            },
            reads: vec![(Reg::S(0), Value(0))],
            writes: vec![(Reg::S(3), Value(3))],
        });

        let program = Program {
            wave64: false,
            vgprs: 4,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts,
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![
                (Reg::V(0), Value(0)),
                (Reg::V(1), Value(1)),
                (Reg::V(2), Value(2)),
                (Reg::S(126), Value(4)),
                (Reg::S(127), Value(5)),
                (Reg::S(29), Value(29)),
            ],
        };
        let mut builder = SpirvBuilder::new(HwStage::Cs, (1, 1, 1));
        for (value, bits) in [
            (0, 0x3f80_0000),
            (1, 0x4000_0000),
            (2, 0x4040_0000),
            (4, 0),
            (5, u32::MAX),
            (29, 0x4080_0000),
        ] {
            let constant = builder.const_u32(bits);
            builder.vals.insert(Value(value), constant);
        }
        builder
            .lower_program(&program, &Io::default())
            .expect("lower compute fallback instructions");

        assert!(
            builder.fallback_instructions.is_empty(),
            "{:?}",
            builder.fallback_instructions
        );
        for opcode in [131, 136, 183, 188, 190, 199, 204] {
            assert!(builder.body.iter().any(|word| *word as u16 == opcode));
        }
        assert!(builder.body.iter().any(|word| *word == 32));
        assert!(builder.body.iter().any(|word| *word == 37));
        assert!(builder.body.iter().any(|word| *word == 40));
        assert!(builder.body.iter().any(|word| *word == 28));
        validate_if_available(&builder.finish());
    }

    #[test]
    fn does_not_warn_for_an_input_register_overwritten_before_use() {
        let inst = Inst {
            machine: Instruction::new(0, Encoding::Vop1, 1, vec![0]),
            fields: Fields::Valu(Valu {
                dst: Some(Operand::Vector { reg: 0, dwords: 1 }),
                src: vec![Operand::Const(129)],
                ..Valu::default()
            }),
            reads: Vec::new(),
            writes: vec![(Reg::V(0), Value(1))],
        };
        let program = Program {
            wave64: false,
            vgprs: 1,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![inst],
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![(Reg::V(0), Value(0))],
        };
        let mut builder = SpirvBuilder::new(HwStage::Vs, (1, 1, 1));
        builder
            .lower_program(&program, &Io::default())
            .expect("lower a shader with a dead initial VGPR");

        assert!(builder.fallback_instructions.is_empty());
        validate_if_available(&builder.finish());
    }

    #[test]
    fn initializes_undefined_vgpr_inputs_to_zero() {
        let inst = test_valu(
            Encoding::Vop1,
            1,
            vec![Operand::Vector { reg: 4, dwords: 1 }],
        );
        let program = Program {
            wave64: false,
            vgprs: 6,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![inst],
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![(Reg::V(4), Value(4))],
        };
        let mut builder = SpirvBuilder::new(HwStage::Vs, (1, 1, 1));
        builder
            .lower_program(&program, &Io::default())
            .expect("initialize an undefined VGPR input");

        assert!(builder.fallback_instructions.is_empty());
        let zero = builder.const_u32(0);
        assert_eq!(builder.vals[&Value(4)], zero);
    }

    #[test]
    fn root_descriptor_inputs_are_lowered_to_vulkan_resource_bindings() {
        let inst = Inst {
            machine: Instruction::new(0, Encoding::Sop1, 3, vec![0]),
            fields: Fields::Sop {
                dst: Some(Operand::Scalar { code: 0, dwords: 1 }),
                src: vec![Operand::Scalar { code: 8, dwords: 1 }],
                imm: None,
            },
            reads: vec![(Reg::S(8), Value(0))],
            writes: vec![(Reg::S(0), Value(1))],
        };
        let program = Program {
            wave64: false,
            vgprs: 1,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![inst],
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![(Reg::S(8), Value(0))],
        };
        let mut builder = SpirvBuilder::new(HwStage::Vs, (1, 1, 1));
        builder.descriptor_sets.insert(0);
        builder.root_parameter_inputs.insert(
            Value(0),
            (crate::native::RootType::Descriptor, 0, 0),
        );
        builder
            .lower_program(&program, &Io::default())
            .expect("lower a root descriptor input");

        assert!(
            builder.fallback_instructions.is_empty(),
            "{:?}",
            builder.fallback_instructions
        );
    }

    #[test]
    fn compute_system_inputs_use_workgroup_and_local_invocation_builtins() {
        let io = Io {
            inputs: vec![
                (Value(0), Input::ThreadIdInGroup(1)),
                (Value(1), Input::GroupId(2)),
                (Value(2), Input::GroupInfo),
            ],
            ..Io::default()
        };
        let program = Program {
            wave64: false,
            vgprs: 2,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: Vec::new(),
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![
                (Reg::V(1), Value(0)),
                (Reg::S(7), Value(1)),
                (Reg::S(9), Value(2)),
            ],
        };
        let mut builder = SpirvBuilder::new_with_io(HwStage::Cs, (8, 8, 1), &io);
        builder
            .lower_program(&program, &io)
            .expect("initialize compute system inputs");

        assert!(builder.fallback_instructions.is_empty());
        let expected_group_info = builder.const_u32(64);
        assert_eq!(builder.vals[&Value(2)], expected_group_info);
        assert!(builder.annotations.windows(4).any(|words| words[2] == 11 && words[3] == 26));
        assert!(builder.annotations.windows(4).any(|words| words[2] == 11 && words[3] == 27));
        validate_if_available(&builder.finish());
    }

    #[test]
    fn lowers_unsigned_float_conversion_exp2_and_fma() {
        let mut builder = SpirvBuilder::new(HwStage::Cs, (1, 1, 1));
        for value in [0, 1, 9] {
            let constant = builder.const_u32(value + 1);
            builder.vals.insert(Value(value), constant);
        }
        let convert = test_valu(
            Encoding::Vop1,
            6,
            vec![Operand::Vector { reg: 0, dwords: 1 }],
        );
        let exp2 = test_valu(
            Encoding::Vop1,
            37,
            vec![Operand::Vector { reg: 1, dwords: 1 }],
        );
        let fma = test_valu(
            Encoding::Vop2,
            45,
            vec![
                Operand::Vector { reg: 0, dwords: 1 },
                Operand::Vector { reg: 1, dwords: 1 },
                Operand::Literal(0x3f80_0000),
            ],
        );
        let mut fmac = test_valu(
            Encoding::Vop2,
            43,
            vec![
                Operand::Vector { reg: 0, dwords: 1 },
                Operand::Vector { reg: 1, dwords: 1 },
            ],
        );
        fmac.reads.push((Reg::V(3), Value(9)));
        let program = Program {
            wave64: false,
            vgprs: 4,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![convert, exp2, fma, fmac],
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![
                (Reg::V(0), Value(0)),
                (Reg::V(1), Value(1)),
                (Reg::V(3), Value(9)),
            ],
        };
        builder
            .lower_program(&program, &Io::default())
            .expect("lower conversion and floating-point instructions");

        assert!(builder.fallback_instructions.is_empty());
        assert!(builder.body.iter().any(|word| *word as u16 == 112));
        assert!(builder.body.iter().any(|word| *word == 29));
        assert!(builder.body.iter().any(|word| *word == 50));
        validate_if_available(&builder.finish());
    }

    #[test]
    fn lowers_scalar_buffer_loads_through_declared_storage_buffers() {
        let site = (0, 0);
        let descriptor = SpirvDescriptor {
            site,
            role: Role::Resource,
            static_sampler: false,
            set: 0,
            binding: 0,
            kind: SpirvDescriptorKind::StorageBuffer,
        };
        let inst = Inst {
            machine: Instruction::new(0, Encoding::Smem, 0x00a, vec![0, 0]),
            fields: Fields::Smem {
                data: Some(Operand::Scalar { code: 2, dwords: 4 }),
                base: Operand::Scalar { code: 8, dwords: 4 },
                offset: 16,
                soffset: Operand::Scalar {
                    code: crate::gfx10::NULL,
                    dwords: 1,
                },
                cache: Default::default(),
            },
            reads: Vec::new(),
            writes: (0..4)
                .map(|index| (Reg::S(2 + index), Value(10 + u32::from(index))))
                .collect(),
        };
        let program = Program {
            wave64: false,
            vgprs: 1,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![inst],
                exit: crate::ir::Exit::End,
            }],
            inputs: Vec::new(),
        };
        let mut builder = SpirvBuilder::new(HwStage::Cs, (1, 1, 1));
        builder.declare_resources(&[descriptor]);
        builder.lower_program(&program, &Io::default()).unwrap();
        assert!(builder.fallback_instructions.is_empty());
        assert!(builder.body.iter().any(|word| *word as u16 == 61));
        validate_if_available(&builder.finish());
    }

    #[test]
    fn lowers_scalar_buffer_loads_through_uniform_buffers() {
        let site = (0, 0);
        let descriptor = SpirvDescriptor {
            site,
            role: Role::Resource,
            static_sampler: false,
            set: 0,
            binding: 0,
            kind: SpirvDescriptorKind::UniformBuffer,
        };
        let inst = Inst {
            machine: Instruction::new(0, Encoding::Smem, 0x00a, vec![0, 0]),
            fields: Fields::Smem {
                data: Some(Operand::Scalar { code: 2, dwords: 4 }),
                base: Operand::Scalar { code: 8, dwords: 4 },
                offset: 16,
                soffset: Operand::Scalar {
                    code: crate::gfx10::NULL,
                    dwords: 1,
                },
                cache: Default::default(),
            },
            reads: Vec::new(),
            writes: (0..4)
                .map(|index| (Reg::S(2 + index), Value(10 + u32::from(index))))
                .collect(),
        };
        let program = Program {
            wave64: false,
            vgprs: 1,
            blocks: vec![Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![inst],
                exit: crate::ir::Exit::End,
            }],
            inputs: Vec::new(),
        };
        let mut builder = SpirvBuilder::new(HwStage::Cs, (1, 1, 1));
        builder.declare_resources(&[descriptor]);
        builder.lower_program(&program, &Io::default()).unwrap();
        assert!(builder.fallback_instructions.is_empty());
        validate_if_available(&builder.finish());
    }

    #[test]
    fn interpolation_first_half_is_not_zero_fallback() {
        let inst = Inst {
            machine: Instruction::new(0, Encoding::Vintrp, 0, vec![0]),
            fields: Fields::Vintrp {
                dst: Operand::Vector { reg: 0, dwords: 1 },
                src: Operand::Vector { reg: 1, dwords: 1 },
                attr: Operand::Attr {
                    index: 0,
                    chan: 0,
                    high: false,
                },
            },
            reads: Vec::new(),
            writes: vec![(Reg::V(0), Value(0))],
        };
        let mut builder = SpirvBuilder::new(HwStage::Ps, (1, 1, 1));
        builder.lower_inst(&inst, (0, 0)).unwrap();
        assert!(builder.fallback_instructions.is_empty());
    }

    fn validate_if_available(words: &[u32]) {
        use std::process::Command;

        if Command::new("spirv-val").arg("--version").output().is_err() {
            eprintln!("Skipping external SPIR-V validation: spirv-val is unavailable");
            return;
        }
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "victory-shader-{}-{}.spv",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let bytes = words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect::<Vec<_>>();
        std::fs::write(&path, bytes).expect("writing generated SPIR-V for validation");
        let output = Command::new("spirv-val")
            .args(["--target-env", "vulkan1.3"])
            .arg(&path)
            .output()
            .expect("running spirv-val");
        let _ = std::fs::remove_file(path);
        assert!(
            output.status.success(),
            "spirv-val rejected generated module: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn emits_valid_spirv_modules_for_vs_ps_cs() {
        let p = Program {
            wave64: false,
            vgprs: 8,
            blocks: Vec::new(),
            inputs: Vec::new(),
        };
        for stage in [HwStage::Vs, HwStage::Ps, HwStage::Cs] {
            let n = NativeProgram {
                stage,
                code: Vec::new(),
                wave64: false,
                vgprs: 8,
                layout: Default::default(),
                used: Vec::new(),
                io: Default::default(),
            };
            let spv = emit_spirv(&n, &p, &Io::default(), &Resources::default()).unwrap();
            assert_eq!(spv.words.first().copied(), Some(0x07230203));
            assert!(spv.words.len() > 20);
        }
    }

    #[test]
    fn maps_vertex_id_and_stage_exports_to_spirv_interfaces() {
        let native = NativeProgram {
            stage: HwStage::Vs,
            code: Vec::new(),
            wave64: false,
            vgprs: 1,
            layout: Vec::new(),
            used: Vec::new(),
            io: Default::default(),
        };
        let program = Program {
            wave64: false,
            vgprs: 1,
            blocks: vec![crate::ir::Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: Vec::new(),
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![(crate::ir::Reg::V(0), crate::ir::Value(0))],
        };
        let io = Io {
            inputs: vec![(crate::ir::Value(0), Input::VertexId)],
            exports: vec![io::Export {
                site: (0, 0),
                target: Target::Position(0),
                values: [Some(crate::ir::Value(0)), None, None, None],
                compressed: false,
                done: true,
            }],
            ..Io::default()
        };
        let shader = emit_spirv(&native, &program, &io, &Resources::default()).unwrap();
        assert!(shader.words.windows(4).any(|op| {
            op[0] as u16 == 71 && op[2] == 11 && op[3] == 42
        }));
        assert!(shader.words.windows(3).any(|op| op[0] as u16 == 62));
        validate_if_available(&shader.words);
    }

    #[test]
    fn maps_fragment_position_input_and_color_export() {
        let native = NativeProgram {
            stage: HwStage::Ps,
            code: Vec::new(),
            wave64: false,
            vgprs: 1,
            layout: Vec::new(),
            used: Vec::new(),
            io: Default::default(),
        };
        let program = Program {
            wave64: false,
            vgprs: 1,
            blocks: vec![crate::ir::Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: Vec::new(),
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![(crate::ir::Reg::V(0), crate::ir::Value(0))],
        };
        let io = Io {
            inputs: vec![(crate::ir::Value(0), Input::Position(0))],
            exports: vec![io::Export {
                site: (0, 0),
                target: Target::Color(0),
                values: [Some(crate::ir::Value(0)), None, None, None],
                compressed: false,
                done: true,
            }],
            ..Io::default()
        };
        let shader = emit_spirv(&native, &program, &io, &Resources::default()).unwrap();
        assert!(shader.words.windows(4).any(|op| {
            op[0] as u16 == 71 && op[2] == 11 && op[3] == 15
        }));
        assert!(shader.words.windows(3).any(|op| op[0] as u16 == 62));
        validate_if_available(&shader.words);
    }

    #[test]
    fn declares_resource_descriptor_types_and_bindings() {
        let mut builder = SpirvBuilder::new(HwStage::Cs, (1, 1, 1));
        builder.declare_resources(&[
            SpirvDescriptor {
                site: (0, 0),
                role: Role::Resource,
                static_sampler: false,
                set: 0,
                binding: 0,
                kind: SpirvDescriptorKind::UniformBuffer,
            },
            SpirvDescriptor {
                site: (0, 1),
                role: Role::Resource,
                static_sampler: false,
                set: 0,
                binding: 1,
                kind: SpirvDescriptorKind::StorageBuffer,
            },
            SpirvDescriptor {
                site: (0, 2),
                role: Role::Resource,
                static_sampler: false,
                set: 2,
                binding: 3,
                kind: SpirvDescriptorKind::SampledImage2d,
            },
            SpirvDescriptor {
                site: (0, 2),
                role: Role::Sampler,
                static_sampler: false,
                set: 2,
                binding: 4,
                kind: SpirvDescriptorKind::Sampler,
            },
            SpirvDescriptor {
                site: (0, 3),
                role: Role::Resource,
                static_sampler: false,
                set: 2,
                binding: 5,
                kind: SpirvDescriptorKind::StorageImage2d,
            },
        ]);
        let program = Program {
            wave64: false,
            vgprs: 0,
            blocks: vec![crate::ir::Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: Vec::new(),
                exit: crate::ir::Exit::End,
            }],
            inputs: Vec::new(),
        };
        builder
            .lower_program(&program, &Io::default())
            .expect("lowering descriptor declarations");
        let words = builder.finish();
        let has_opcode = |opcode| {
            let mut cursor = 5;
            while cursor < words.len() {
                let count = (words[cursor] >> 16) as usize;
                if count == 0 || cursor + count > words.len() {
                    return false;
                }
                if words[cursor] as u16 == opcode {
                    return true;
                }
                cursor += count;
            }
            false
        };
        for opcode in [25, 26, 27, 28, 29, 30, 32, 59, 71, 72] {
            assert!(has_opcode(opcode), "missing SPIR-V opcode {opcode}");
        }
        validate_if_available(&words);
    }

    #[test]
    fn emits_a_valid_explicit_lod_image_sample() {
        let code = Vec::new();
        let machine =
            crate::gfx10::Instruction::new(0, crate::gfx10::Encoding::Mimg, 0x024, vec![0, 0]);
        assert_eq!(machine.name(), Some("image_sample_l"));
        let fields = Fields::Image {
            data: Operand::Vector { reg: 12, dwords: 4 },
            addr: vec![Operand::Vector { reg: 2, dwords: 3 }],
            rsrc: Operand::Scalar { code: 8, dwords: 8 },
            sampler: Some(Operand::Scalar {
                code: 16,
                dwords: 4,
            }),
            dmask: 0xf,
            dim: 1,
            unorm: false,
            r128: false,
            a16: false,
            d16: false,
            tfe: false,
            lwe: false,
            cache: Default::default(),
        };
        let instruction = Inst {
            machine,
            fields,
            reads: vec![
                (Reg::V(2), Value(0)),
                (Reg::V(3), Value(1)),
                (Reg::V(4), Value(2)),
            ],
            writes: (0..4)
                .map(|index| (Reg::V(12 + index), Value(3 + u32::from(index))))
                .collect(),
        };
        let program = Program {
            wave64: false,
            vgprs: 16,
            blocks: vec![crate::ir::Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![instruction],
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![
                (Reg::V(2), Value(0)),
                (Reg::V(3), Value(1)),
                (Reg::V(4), Value(2)),
            ],
        };
        let address = |param| Address {
            param,
            offset: 0,
            dynamic: None,
        };
        let resources = Resources {
            descriptors: vec![
                Descriptor {
                    site: (0, 0),
                    role: Role::Resource,
                    source: Source::Built {
                        address: address(0),
                        bits: 0,
                        words: [0; 2],
                    },
                },
                Descriptor {
                    site: (0, 0),
                    role: Role::Sampler,
                    source: Source::Built {
                        address: address(1),
                        bits: 0,
                        words: [0; 2],
                    },
                },
            ],
            ..Resources::default()
        };
        let root = |slot| crate::native::RootParam {
            root: crate::native::RootType::Descriptor,
            table_offset_dwords: 0,
            sgprs: 2,
            base_register: 0,
            user_data: slot * 2,
            slot,
        };
        let native = NativeProgram {
            stage: HwStage::Ps,
            code,
            wave64: false,
            vgprs: 16,
            layout: vec![root(0), root(1)],
            used: Vec::new(),
            io: Default::default(),
        };
        let shader = emit_spirv(&native, &program, &Io::default(), &resources).unwrap();
        let explicit_lod = shader
            .words
            .windows(7)
            .any(|words| words[0] as u16 == 88 && words[5] == 2);
        assert!(
            explicit_lod,
            "missing OpImageSampleExplicitLod with a Lod operand"
        );
        validate_if_available(&shader.words);
    }

    #[test]
    fn emits_op_image_write_for_uav_stores() {
        let machine =
            crate::gfx10::Instruction::new(0, crate::gfx10::Encoding::Mimg, 0x008, vec![0, 0]);
        assert_eq!(machine.name(), Some("image_store"));
        let instruction = Inst {
            machine,
            fields: Fields::Image {
                data: Operand::Vector { reg: 4, dwords: 2 },
                addr: vec![Operand::Vector { reg: 0, dwords: 2 }],
                rsrc: Operand::Scalar { code: 8, dwords: 8 },
                sampler: None,
                dmask: 0x5,
                dim: 1,
                unorm: false,
                r128: false,
                a16: false,
                d16: false,
                tfe: false,
                lwe: false,
                cache: Default::default(),
            },
            reads: (0..8)
                .map(|reg| (Reg::V(reg), Value(u32::from(reg))))
                .collect(),
            writes: Vec::new(),
        };
        let program = Program {
            wave64: false,
            vgprs: 8,
            blocks: vec![crate::ir::Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![instruction],
                exit: crate::ir::Exit::End,
            }],
            inputs: (0..8)
                .map(|reg| (Reg::V(reg), Value(u32::from(reg))))
                .collect(),
        };
        let mut builder = SpirvBuilder::new(HwStage::Cs, (1, 1, 1));
        let descriptor = SpirvDescriptor {
            site: (0, 0),
            role: Role::Resource,
            static_sampler: false,
            set: 0,
            binding: 0,
            kind: SpirvDescriptorKind::StorageImage2d,
        };
        builder.declare_resources(&[descriptor]);
        builder
            .lower_program(&program, &Io::default())
            .unwrap();
        let words = builder.finish();
        assert!(words.windows(1).any(|word| word[0] as u16 == 99));
        assert!(words.windows(1).any(|word| word[0] as u16 == 98));
        validate_if_available(&words);
    }

    #[test]
    fn emits_3d_and_mipmapped_storage_image_writes() {
        let emit_store = |opcode, dim, address_dwords, kind| {
            let machine =
                crate::gfx10::Instruction::new(0, crate::gfx10::Encoding::Mimg, opcode, vec![0, 0]);
            let instruction = Inst {
                machine,
                fields: Fields::Image {
                    data: Operand::Vector { reg: 4, dwords: 4 },
                    addr: vec![Operand::Vector {
                        reg: 0,
                        dwords: address_dwords,
                    }],
                    rsrc: Operand::Scalar { code: 8, dwords: 8 },
                    sampler: None,
                    dmask: 0xf,
                    dim,
                    unorm: false,
                    r128: false,
                    a16: false,
                    d16: false,
                    tfe: false,
                    lwe: false,
                    cache: Default::default(),
                },
                reads: (0..8)
                    .map(|reg| (Reg::V(reg), Value(u32::from(reg))))
                    .collect(),
                writes: Vec::new(),
            };
            let program = Program {
                wave64: false,
                vgprs: 8,
                blocks: vec![crate::ir::Block {
                    offset: 0,
                    preds: Vec::new(),
                    phis: Vec::new(),
                    insts: vec![instruction],
                    exit: crate::ir::Exit::End,
                }],
                inputs: (0..8)
                    .map(|reg| (Reg::V(reg), Value(u32::from(reg))))
                    .collect(),
            };
            let mut builder = SpirvBuilder::new(HwStage::Cs, (1, 1, 1));
            builder.declare_resources(&[SpirvDescriptor {
                site: (0, 0),
                role: Role::Resource,
                static_sampler: false,
                set: 0,
                binding: 0,
                kind,
            }]);
            builder
                .lower_program(&program, &Io::default())
                .unwrap();
            builder.finish()
        };

        let volume = emit_store(0x008, 2, 3, SpirvDescriptorKind::StorageImage3d);
        assert!(volume.windows(1).any(|word| word[0] as u16 == 99));
        assert!(
            volume.windows(9).any(|word| {
                word[0] as u16 == 25 && word[3] == 2 && word[5] == 0 && word[7] == 2
            })
        );
        validate_if_available(&volume);

        let two_d_mip = emit_store(0x009, 1, 3, SpirvDescriptorKind::StorageImage2d);
        assert!(
            two_d_mip.windows(4).any(|instruction| {
                instruction[0] as u16 == 23 && instruction[3] == 2
            }),
            "2D image coordinates contain only x and y"
        );
        validate_if_available(&two_d_mip);

        let array_mip = emit_store(0x009, 5, 4, SpirvDescriptorKind::StorageImage2dArray);
        let write_without_operands = array_mip
            .windows(4)
            .any(|instruction| instruction[0] as u16 == 99);
        assert!(
            write_without_operands,
            "image_store_mip must emit an image write"
        );
        let array_coordinates = array_mip
            .windows(4)
            .any(|instruction| instruction[0] as u16 == 23 && instruction[3] == 3);
        assert!(
            array_coordinates,
            "2D array image coordinates include x, y, and array layer"
        );
        assert!(
            array_mip.windows(9).any(|word| {
                word[0] as u16 == 25 && word[3] == 1 && word[5] == 1 && word[7] == 2
            })
        );
        validate_if_available(&array_mip);
    }

    #[test]
    fn declares_3d_cube_and_2d_array_sampled_images() {
        let mut builder = SpirvBuilder::new(HwStage::Cs, (1, 1, 1));
        builder.declare_resources(&[
            SpirvDescriptor {
                site: (0, 0),
                role: Role::Resource,
                static_sampler: false,
                set: 0,
                binding: 0,
                kind: SpirvDescriptorKind::SampledImage3d,
            },
            SpirvDescriptor {
                site: (0, 1),
                role: Role::Resource,
                static_sampler: false,
                set: 0,
                binding: 1,
                kind: SpirvDescriptorKind::SampledImageCube,
            },
            SpirvDescriptor {
                site: (0, 2),
                role: Role::Resource,
                static_sampler: false,
                set: 0,
                binding: 2,
                kind: SpirvDescriptorKind::SampledImage2dArray,
            },
        ]);
        let program = Program {
            wave64: false,
            vgprs: 0,
            blocks: vec![crate::ir::Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: Vec::new(),
                exit: crate::ir::Exit::End,
            }],
            inputs: Vec::new(),
        };
        builder
            .lower_program(&program, &Io::default())
            .unwrap();
        let words = builder.finish();
        let mut image_types = Vec::new();
        let mut cursor = 5;
        while cursor < words.len() {
            let count = (words[cursor] >> 16) as usize;
            assert!(count > 0 && cursor + count <= words.len());
            if words[cursor] as u16 == 25 {
                image_types.push((
                    words[cursor + 3],
                    words[cursor + 5],
                    words[cursor + 7],
                    words[cursor + 8],
                ));
            }
            cursor += count;
        }
        assert!(image_types.contains(&(2, 0, 1, 0)), "missing Dim3D image");
        assert!(image_types.contains(&(3, 0, 1, 0)), "missing DimCube image");
        assert!(
            image_types.contains(&(1, 1, 1, 0)),
            "missing 2D array image"
        );
        validate_if_available(&words);
    }

    #[test]
    fn emits_a_valid_2d_image_fetch_with_one_dword_coordinates() {
        let emit_fetch = |coordinate: Operand, register: Reg| {
            let inst = Inst {
                machine: crate::gfx10::Instruction::new(
                    0,
                    crate::gfx10::Encoding::Mimg,
                    0x000,
                    vec![0, 0],
                ),
                fields: Fields::Image {
                    data: Operand::Vector { reg: 4, dwords: 4 },
                    addr: vec![coordinate],
                    rsrc: Operand::Scalar { code: 8, dwords: 4 },
                    sampler: None,
                    dmask: 0xf,
                    dim: 1,
                    unorm: false,
                    r128: false,
                    a16: false,
                    d16: false,
                    tfe: false,
                    lwe: false,
                    cache: Default::default(),
                },
                reads: vec![(register, Value(0))],
                writes: (0..4)
                    .map(|lane| (Reg::V(4 + lane as u8), Value(4 + lane)))
                    .collect(),
            };
            let program = Program {
                wave64: false,
                vgprs: 8,
                blocks: vec![crate::ir::Block {
                    offset: 0,
                    preds: Vec::new(),
                    phis: Vec::new(),
                    insts: vec![inst],
                    exit: crate::ir::Exit::End,
                }],
                inputs: vec![(register, Value(0))],
            };
            let native = NativeProgram {
                stage: HwStage::Cs,
                code: Vec::new(),
                wave64: false,
                vgprs: 8,
                layout: vec![crate::native::RootParam {
                    root: crate::native::RootType::Descriptor,
                    table_offset_dwords: 0,
                    sgprs: 2,
                    base_register: 0,
                    user_data: 0,
                    slot: 0,
                }],
                used: Vec::new(),
                io: Default::default(),
            };
            let resources = Resources {
                descriptors: vec![Descriptor {
                    site: (0, 0),
                    role: Role::Resource,
                    source: Source::Built {
                        address: Address {
                            param: 0,
                            offset: 0,
                            dynamic: None,
                        },
                        bits: 0,
                        words: [0; 2],
                    },
                }],
                ..Resources::default()
            };
            emit_spirv(&native, &program, &Io::default(), &resources).unwrap()
        };

        for (coordinate, register) in [
            (Operand::Vector { reg: 0, dwords: 1 }, Reg::V(0)),
            (Operand::Scalar { code: 0, dwords: 1 }, Reg::S(0)),
        ] {
            let shader = emit_fetch(coordinate, register);
            let opcodes = {
                let mut result = Vec::new();
                let mut cursor = 5;
                while cursor < shader.words.len() {
                    let count = (shader.words[cursor] >> 16) as usize;
                    result.push(shader.words[cursor] as u16);
                    cursor += count;
                }
                result
            };
            assert!(opcodes.contains(&95), "missing OpImageFetch");
            validate_if_available(&shader.words);
        }
    }

    #[test]
    fn maps_immediate_sampler_registers_to_static_sampler_bindings() {
        let inst = Inst {
            machine: crate::gfx10::Instruction::new(
                0,
                crate::gfx10::Encoding::Mimg,
                0x027,
                vec![0, 0],
            ),
            fields: Fields::Image {
                data: Operand::Vector { reg: 0, dwords: 4 },
                addr: vec![Operand::Vector { reg: 4, dwords: 2 }],
                rsrc: Operand::Scalar { code: 8, dwords: 4 },
                sampler: Some(Operand::Scalar {
                    code: 12,
                    dwords: 4,
                }),
                dmask: 0xf,
                dim: 1,
                unorm: false,
                r128: false,
                a16: false,
                d16: false,
                tfe: false,
                lwe: false,
                cache: Default::default(),
            },
            reads: Vec::new(),
            writes: Vec::new(),
        };
        let program = Program {
            wave64: false,
            vgprs: 8,
            blocks: vec![crate::ir::Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![inst],
                exit: crate::ir::Exit::End,
            }],
            inputs: Vec::new(),
        };
        let native = NativeProgram {
            stage: HwStage::Ps,
            code: Vec::new(),
            wave64: false,
            vgprs: 8,
            layout: vec![crate::native::RootParam {
                root: crate::native::RootType::ImmediateSampler,
                table_offset_dwords: 0,
                sgprs: 0,
                base_register: 7,
                user_data: 0,
                slot: 3,
            }],
            used: Vec::new(),
            io: Default::default(),
        };
        let resources = Resources {
            descriptors: vec![Descriptor {
                site: (0, 0),
                role: Role::Sampler,
                source: Source::Built {
                    address: Address {
                        param: 0,
                        offset: 0,
                        dynamic: None,
                    },
                    bits: 0,
                    words: [0; 2],
                },
            }],
            ..Resources::default()
        };
        let descriptors = descriptor_bindings(&native, &program, &resources).unwrap();
        assert_eq!(descriptors.len(), 1);
        assert!(descriptors[0].static_sampler);
        assert_eq!((descriptors[0].set, descriptors[0].binding), (3, 7));
        assert_eq!(descriptors[0].kind, SpirvDescriptorKind::Sampler);

        let inline_native = NativeProgram {
            layout: Vec::new(),
            ..native
        };
        let inline_resources = Resources {
            descriptors: vec![Descriptor {
                site: (0, 0),
                role: Role::Sampler,
                source: Source::Constant(vec![0x1234, 0x5678]),
            }],
            ..Resources::default()
        };
        let inline = descriptor_bindings(&inline_native, &program, &inline_resources).unwrap();
        assert_eq!(inline.len(), 1);
        assert!(inline[0].static_sampler);
        assert_eq!(inline[0].kind, SpirvDescriptorKind::Sampler);
        assert_eq!(inline[0].set, 0);
        assert_eq!(inline[0].binding, 1344);
    }

    #[test]
    fn resolves_only_converged_phi_descriptor_sources() {
        let address = Address {
            param: 2,
            offset: 64,
            dynamic: None,
        };
        let resources = Resources {
            scalar: vec![((3, 4), address)],
            ..Resources::default()
        };
        let descriptor = |source| Descriptor {
            site: (0, 0),
            role: Role::Resource,
            source,
        };
        let converged = descriptor(Source::Phi {
            block: 7,
            args: vec![
                Source::Fetched {
                    load: (3, 4),
                    first: 0,
                },
                Source::Phi {
                    block: 8,
                    args: vec![
                        Source::Built {
                            address,
                            bits: 0,
                            words: [0; 2],
                        },
                        Source::Loaded {
                            load: (3, 4),
                            first: 0,
                        },
                    ],
                },
            ],
        });
        assert_eq!(
            descriptor_address(&converged, &resources),
            Some(DescriptorProvenance::Address(address))
        );

        let constant = descriptor(Source::Constant(vec![0x1234, 0x5678]));
        assert_eq!(
            descriptor_address(&constant, &resources),
            Some(DescriptorProvenance::Constant(vec![0x1234, 0x5678]))
        );

        let divergent = descriptor(Source::Phi {
            block: 9,
            args: vec![
                Source::Built {
                    address,
                    bits: 0,
                    words: [0; 2],
                },
                Source::Built {
                    address: Address {
                        offset: 96,
                        ..address
                    },
                    bits: 0,
                    words: [0; 2],
                },
            ],
        });
        assert_eq!(descriptor_address(&divergent, &resources), None);
    }

    #[test]
    fn emits_storage_buffer_loads_and_stores() {
        let resource = |site| Descriptor {
            site,
            role: Role::Resource,
            source: Source::Built {
                address: Address {
                    param: 0,
                    offset: 0,
                    dynamic: None,
                },
                bits: 0,
                words: [0; 2],
            },
        };
        let address = Operand::Vector { reg: 0, dwords: 1 };
        let rsrc = Operand::Scalar { code: 8, dwords: 4 };
        let soffset = Operand::Const(128);
        let load = Inst {
            machine: crate::gfx10::Instruction::new(
                0,
                crate::gfx10::Encoding::Mubuf,
                0x0c,
                vec![0, 0],
            ),
            fields: Fields::Buffer {
                data: Some(Operand::Vector { reg: 2, dwords: 1 }),
                addr: address,
                rsrc,
                soffset,
                offset: 0,
                offen: true,
                idxen: false,
                format: None,
                lds: false,
                tfe: false,
                cache: Default::default(),
            },
            reads: vec![(Reg::V(0), Value(0))],
            writes: vec![(Reg::V(2), Value(2))],
        };
        let store = Inst {
            machine: crate::gfx10::Instruction::new(
                4,
                crate::gfx10::Encoding::Mubuf,
                0x1c,
                vec![0, 0],
            ),
            fields: Fields::Buffer {
                data: Some(Operand::Vector { reg: 1, dwords: 1 }),
                addr: address,
                rsrc,
                soffset,
                offset: 4,
                offen: true,
                idxen: false,
                format: None,
                lds: false,
                tfe: false,
                cache: Default::default(),
            },
            reads: vec![(Reg::V(0), Value(0)), (Reg::V(1), Value(1))],
            writes: Vec::new(),
        };
        let program = Program {
            wave64: false,
            vgprs: 4,
            blocks: vec![crate::ir::Block {
                offset: 0,
                preds: Vec::new(),
                phis: Vec::new(),
                insts: vec![load, store],
                exit: crate::ir::Exit::End,
            }],
            inputs: vec![(Reg::V(0), Value(0)), (Reg::V(1), Value(1))],
        };
        let native = NativeProgram {
            stage: HwStage::Cs,
            code: Vec::new(),
            wave64: false,
            vgprs: 4,
            layout: vec![crate::native::RootParam {
                root: crate::native::RootType::Descriptor,
                table_offset_dwords: 0,
                sgprs: 2,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: Vec::new(),
            io: Default::default(),
        };
        let resources = Resources {
            descriptors: vec![resource((0, 0)), resource((0, 1))],
            ..Resources::default()
        };
        let shader = emit_spirv(&native, &program, &Io::default(), &resources).unwrap();
        let opcodes = {
            let mut result = Vec::new();
            let mut cursor = 5;
            while cursor < shader.words.len() {
                let count = (shader.words[cursor] >> 16) as usize;
                result.push(shader.words[cursor] as u16);
                cursor += count;
            }
            result
        };
        for opcode in [61, 62, 65] {
            assert!(opcodes.contains(&opcode), "missing SPIR-V opcode {opcode}");
        }
        validate_if_available(&shader.words);
    }
}
