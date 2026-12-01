//! SPIR-V 1.3 binary emission from Xbox Series GFX10 SSA IR (`victory-shader`).
use crate::ShaderError;
use crate::dxbc::{Container, FourCC};
use crate::gfx10::{Fields, Operand};
use crate::io::{self, Io};
use crate::ir::{Inst, Program, Reg, Value};
use crate::native::{HwStage, NativeProgram};
use crate::resource::{self, Address, Descriptor, Resources, Role, Site, Source};
use crate::structure;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpirvShader {
    pub stage: HwStage,
    pub words: Vec<u32>,
    pub descriptors: Vec<SpirvDescriptor>,
    pub storage_buffers: u32,
    pub group_size: (u32, u32, u32),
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
    StorageImage2d,
    Sampler,
}
pub fn translate_spirv(container: &[u8]) -> Result<SpirvShader, ShaderError> {
    let c = Container::parse(container)?;
    let dxil = c
        .part(FourCC::DXIL)
        .or(c.part(FourCC::ACCC))
        .ok_or(ShaderError::Malformed("no DXIL part"))?;
    let native = crate::native_programs(dxil.data)?
        .into_iter()
        .find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Cs))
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
    _io: &Io,
    res: &Resources,
) -> Result<SpirvShader, ShaderError> {
    let group_size = (1, 1, 1);
    let descriptors = descriptor_bindings(native, p, res)?;
    let mut b = SpirvBuilder::new(native.stage, group_size);
    b.declare_resources(&descriptors);
    b.lower_program(p)?;
    Ok(SpirvShader {
        stage: native.stage,
        words: b.finish(),
        storage_buffers: descriptors
            .iter()
            .filter(|descriptor| descriptor.kind == SpirvDescriptorKind::StorageBuffer)
            .count() as u32,
        descriptors,
        group_size,
    })
}

fn descriptor_address(descriptor: &Descriptor, resources: &Resources) -> Option<Address> {
    match &descriptor.source {
        Source::Loaded { load, .. } => resources
            .scalar
            .iter()
            .find_map(|&(site, address)| (site == *load).then_some(address)),
        Source::Built { address, .. } => Some(*address),
        _ => None,
    }
}

fn descriptor_bindings(
    native: &NativeProgram,
    program: &Program,
    resources: &Resources,
) -> Result<Vec<SpirvDescriptor>, ShaderError> {
    let mut bindings = Vec::new();
    for descriptor in &resources.descriptors {
        let inst = &program.blocks[descriptor.site.0].insts[descriptor.site.1];
        let Some(address) = descriptor_address(descriptor, resources) else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "a resource descriptor with dynamic or unresolved provenance",
            });
        };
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
            crate::native::RootType::ImmediateSampler => (u32::from(root.slot), root.base_register),
            _ => {
                return Err(ShaderError::Unsupported {
                    offset: inst.machine.offset,
                    what: "a descriptor from an unsupported root parameter",
                });
            }
        };
        let kind = match (&inst.fields, descriptor.role) {
            (Fields::Image { dim: 1, .. }, Role::Resource)
                if inst.name().starts_with("image_store") =>
            {
                SpirvDescriptorKind::StorageImage2d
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
                let used_as_cbv = native.used.iter().any(|used| {
                    used.slot == root.slot
                        && used.kind == crate::native::ResourceType::Cbv
                        && (root.root == crate::native::RootType::Descriptor
                            || used.table_offset_dwords == address.offset / 4)
                });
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
            static_sampler: root.root == crate::native::RootType::ImmediateSampler,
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
    decls: Vec<u32>,
    body: Vec<u32>,
    consts: HashMap<u32, u32>,
    vals: HashMap<Value, u32>,
    descriptor_vars: HashMap<(Site, Role), u32>,
    image_types: HashMap<SpirvDescriptorKind, u32>,
    sampled_image_types: HashMap<SpirvDescriptorKind, u32>,
    descriptor_kinds: HashMap<(Site, Role), SpirvDescriptorKind>,
    ty_sampler: Option<u32>,
    vector_types: HashMap<(u32, u32), u32>,
    ty_i32: Option<u32>,
    ty_v2i32: Option<u32>,
    ty_storage_block: Option<u32>,
    ty_storage_ptr_u32: Option<u32>,
    ty_storage_ptr_block: Option<u32>,
    ty_void: u32,
    ty_fn: u32,
    ty_u32: u32,
    ty_f32: u32,
    ty_v4: u32,
    ty_out_v4: u32,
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
    fn new(stage: HwStage, group_size: (u32, u32, u32)) -> Self {
        let mut s = Self {
            stage,
            next_id: 1,
            header: Vec::new(),
            decls: Vec::new(),
            body: Vec::new(),
            consts: HashMap::new(),
            vals: HashMap::new(),
            descriptor_vars: HashMap::new(),
            image_types: HashMap::new(),
            sampled_image_types: HashMap::new(),
            descriptor_kinds: HashMap::new(),
            ty_sampler: None,
            vector_types: HashMap::new(),
            ty_i32: None,
            ty_v2i32: None,
            ty_storage_block: None,
            ty_storage_ptr_u32: None,
            ty_storage_ptr_block: None,
            ty_void: 0,
            ty_fn: 0,
            ty_u32: 0,
            ty_f32: 0,
            ty_v4: 0,
            ty_out_v4: 0,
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
        s.ty_f32 = s.id();
        s.ty_v4 = s.id();
        s.ty_out_v4 = s.id();
        s.var_pos = s.id();
        s.var_col = s.id();
        Self::op(&mut s.header, 17, &vec![1]);
        Self::op(&mut s.header, 17, &[55]);
        Self::op(&mut s.header, 17, &[56]);
        Self::op(
            &mut s.header,
            11,
            &[s.ext_glsl, 0x4c534c47, 0x6474732e, 0x3035342e, 0],
        );
        Self::op(&mut s.header, 14, &vec![0, 1]);
        match stage {
            HwStage::Vs => {
                Self::op(
                    &mut s.header,
                    15,
                    &[0, s.fn_main, 0x6e69616d, 0, s.var_pos, s.var_col],
                );
                Self::op(&mut s.header, 71, &[s.var_pos, 11, 0]);
                Self::op(&mut s.header, 71, &[s.var_col, 30, 0]);
            }
            HwStage::Ps => {
                Self::op(&mut s.header, 15, &[4, s.fn_main, 0x6e69616d, 0, s.var_col]);
                Self::op(&mut s.header, 16, &[s.fn_main, 7]);
                Self::op(&mut s.header, 71, &[s.var_col, 30, 0]);
            }
            _ => {
                Self::op(&mut s.header, 15, &[5, s.fn_main, 0x6e69616d, 0]);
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
        }
        Self::op(&mut s.decls, 19, &[s.ty_void]);
        Self::op(&mut s.decls, 33, &[s.ty_fn, s.ty_void]);
        Self::op(&mut s.decls, 21, &[s.ty_u32, 32, 0]);
        Self::op(&mut s.decls, 22, &[s.ty_f32, 32]);
        Self::op(&mut s.decls, 23, &[s.ty_v4, s.ty_f32, 4]);
        Self::op(&mut s.decls, 32, &[s.ty_out_v4, 3, s.ty_v4]);
        if stage == HwStage::Vs {
            Self::op(&mut s.decls, 59, &[s.ty_out_v4, s.var_pos, 3]);
            Self::op(&mut s.decls, 59, &[s.ty_out_v4, s.var_col, 3]);
        } else if stage == HwStage::Ps {
            Self::op(&mut s.decls, 59, &[s.ty_out_v4, s.var_col, 3]);
        }
        s
    }

    fn decorate_binding(&mut self, variable: u32, set: u32, binding: u32) {
        Self::op(&mut self.header, 71, &[variable, 34, set]);
        Self::op(&mut self.header, 71, &[variable, 33, binding]);
    }

    fn image_type_info(kind: SpirvDescriptorKind) -> Option<(u32, u32, u32)> {
        Some(match kind {
            SpirvDescriptorKind::SampledImage2d => (1, 0, 1),
            SpirvDescriptorKind::SampledImage3d => (2, 0, 1),
            SpirvDescriptorKind::SampledImageCube => (3, 0, 1),
            SpirvDescriptorKind::SampledImage2dArray => (1, 1, 1),
            SpirvDescriptorKind::StorageImage2d => (1, 0, 2),
            _ => return None,
        })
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
                        Self::op(&mut self.header, 71, &[array, 6, 4]);
                        let block = self.id();
                        Self::op(&mut self.decls, 30, &[block, array]);
                        Self::op(&mut self.header, 71, &[block, 2]);
                        Self::op(&mut self.header, 72, &[block, 0, 35, 0]);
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
                }
                SpirvDescriptorKind::UniformBuffer => {
                    let vector = *ty_v4u32.get_or_insert_with(|| {
                        let vector = self.id();
                        Self::op(&mut self.decls, 23, &[vector, self.ty_u32, 4]);
                        vector
                    });
                    let length = self.const_u32(4096);
                    let array = self.id();
                    Self::op(&mut self.decls, 28, &[array, vector, length]);
                    Self::op(&mut self.header, 71, &[array, 6, 16]);
                    let block = self.id();
                    Self::op(&mut self.decls, 30, &[block, array]);
                    Self::op(&mut self.header, 71, &[block, 2]);
                    Self::op(&mut self.header, 72, &[block, 0, 35, 0]);
                    let pointer = self.id();
                    Self::op(&mut self.decls, 32, &[pointer, 2, block]);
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
                }
                SpirvDescriptorKind::SampledImage2d
                | SpirvDescriptorKind::SampledImage3d
                | SpirvDescriptorKind::SampledImageCube
                | SpirvDescriptorKind::SampledImage2dArray
                | SpirvDescriptorKind::StorageImage2d => {
                    let image = self.declare_image_type(descriptor.kind);
                    let pointer = self.id();
                    Self::op(&mut self.decls, 32, &[pointer, 0, image]);
                    let variable = self.id();
                    Self::op(&mut self.decls, 59, &[pointer, variable, 0]);
                    self.decorate_binding(variable, descriptor.set, descriptor.binding);
                    if descriptor.kind != SpirvDescriptorKind::StorageImage2d {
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
        if *dim != 1 || inst.name() != "image_store" {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "image stores other than non-mipmapped 2D image_store",
            });
        }
        let kind = self
            .descriptor_kinds
            .get(&(site, Role::Resource))
            .copied()
            .ok_or(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image store without a declared image type",
            })?;
        if kind != SpirvDescriptorKind::StorageImage2d {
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
        if address_registers.len() < 2 {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "a 2D image store without two coordinates",
            });
        }
        let mut coordinates = Vec::with_capacity(2);
        for &register in &address_registers[..2] {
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
        let coordinate_type = self.vector_type(ty_i32, 2);
        let coordinate_value = self.id();
        Self::op(
            &mut self.body,
            80,
            &[
                coordinate_type,
                coordinate_value,
                coordinates[0],
                coordinates[1],
            ],
        );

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
        let Some(Operand::Vector { reg, dwords }) = addr.first() else {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "an image fetch without vector coordinates",
            });
        };
        if *dwords < 2 {
            return Err(ShaderError::Unsupported {
                offset: inst.machine.offset,
                what: "2D image fetch requires two coordinate dwords",
            });
        }
        let mut coordinates = Vec::with_capacity(2);
        for lane in 0..2 {
            let value = inst
                .read(Reg::V(*reg + lane))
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
            "v_mul_f32" => {
                let (a, b) = (self.read_op(inst, 0), self.read_op(inst, 1));
                let (fa, fb, fr) = (self.as_f32(a), self.as_f32(b), self.id());
                Self::op(&mut self.body, 133, &[self.ty_f32, fr, fa, fb]);
                self.as_u32(fr)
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
            _ => self.const_u32(0),
        };
        self.vals.insert(out_v, res);
        Ok(())
    }
    fn lower_program(&mut self, p: &Program) -> Result<(), ShaderError> {
        let lbl = self.id();
        Self::op(
            &mut self.body,
            54,
            &[self.ty_void, self.fn_main, 0, self.ty_fn],
        );
        Self::op(&mut self.body, 248, &[lbl]);
        for &(_, v) in &p.inputs {
            let z = self.const_u32(0);
            self.vals.insert(v, z);
        }
        for (block_index, blk) in p.blocks.iter().enumerate() {
            for (inst_index, inst) in blk.insts.iter().enumerate() {
                self.lower_inst(inst, (block_index, inst_index))?;
            }
        }
        if matches!(self.stage, HwStage::Vs | HwStage::Ps) {
            let z = self.const_u32(0);
            let one = self.const_u32(1.0f32.to_bits());
            let (fz, f1, v4) = (self.as_f32(z), self.as_f32(one), self.id());
            Self::op(&mut self.body, 80, &[self.ty_v4, v4, fz, fz, fz, f1]);
            if self.stage == HwStage::Vs {
                Self::op(&mut self.body, 62, &[self.var_pos, v4]);
            }
            Self::op(&mut self.body, 62, &[self.var_col, v4]);
        }
        Self::op(&mut self.body, 253, &[]);
        Self::op(&mut self.body, 56, &[]);
        Ok(())
    }
    fn finish(self) -> Vec<u32> {
        let mut out = vec![0x07230203, 0x00010300, 0, self.next_id, 0];
        out.extend(self.header);
        out.extend(self.decls);
        out.extend(self.body);
        out
    }
}
#[cfg(test)]
mod tests {
    use super::*;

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
            .lower_program(&program)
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
        builder.lower_program(&program).unwrap();
        let words = builder.finish();
        assert!(words.windows(1).any(|word| word[0] as u16 == 99));
        assert!(words.windows(1).any(|word| word[0] as u16 == 98));
        validate_if_available(&words);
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
        builder.lower_program(&program).unwrap();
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
    fn emits_a_valid_2d_image_fetch() {
        let inst = Inst {
            machine: crate::gfx10::Instruction::new(
                0,
                crate::gfx10::Encoding::Mimg,
                0x000,
                vec![0, 0],
            ),
            fields: Fields::Image {
                data: Operand::Vector { reg: 4, dwords: 4 },
                addr: vec![Operand::Vector { reg: 0, dwords: 2 }],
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
            reads: vec![(Reg::V(0), Value(0)), (Reg::V(1), Value(1))],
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
            inputs: vec![(Reg::V(0), Value(0)), (Reg::V(1), Value(1))],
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
        assert!(opcodes.contains(&95), "missing OpImageFetch");
        validate_if_available(&shader.words);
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
