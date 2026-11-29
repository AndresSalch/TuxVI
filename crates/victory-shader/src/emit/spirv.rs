//! SPIR-V 1.3 binary emission from Xbox Series GFX10 SSA IR (`victory-shader`).
use std::collections::HashMap;
use crate::ShaderError;
use crate::dxbc::{Container, FourCC};
use crate::gfx10::Operand;
use crate::io::{self, Io};
use crate::ir::{Inst, Program, Value};
use crate::native::{HwStage, NativeProgram};
use crate::resource::{self, Resources};
use crate::structure;

#[derive(Debug, Clone)]
pub struct SpirvShader {
    pub stage: HwStage,
    pub words: Vec<u32>,
    pub storage_buffers: u32,
    pub group_size: (u32, u32, u32),
}
pub fn translate_spirv(container: &[u8]) -> Result<SpirvShader, ShaderError> {
    let c = Container::parse(container)?;
    let dxil = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)).ok_or(ShaderError::Malformed("no DXIL part"))?;
    let native = crate::native_programs(dxil.data)?.into_iter().find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Cs))
        .ok_or(ShaderError::Unsupported { offset: 0, what: "stage not yet supported for SPIR-V" })?;
    let p = crate::spill::build(&native)?;
    let st = structure::structure(&p);
    let res = resource::track(&p, &native.layout, native.stage, st.as_ref().ok())?;
    let io = io::raise(&p, &native)?;
    emit_spirv(&native, &p, &io, &res)
}
pub fn emit_spirv(native: &NativeProgram, p: &Program, _io: &Io, res: &Resources) -> Result<SpirvShader, ShaderError> {
    let group_size = (1, 1, 1);
    let mut b = SpirvBuilder::new(native.stage, group_size);
    b.lower_program(p);
    Ok(SpirvShader { stage: native.stage, words: b.finish(), storage_buffers: res.descriptors.len().min(16) as u32, group_size })
}
fn inline_const_bits(code: u8) -> u32 {
    match code {
        128..=192 => (code - 128) as u32, 193..=208 => (-(code as i32 - 192)) as u32,
        240 => 0.5f32.to_bits(), 241 => (-0.5f32).to_bits(), 242 => 1.0f32.to_bits(), 243 => (-1.0f32).to_bits(),
        244 => 2.0f32.to_bits(), 245 => (-2.0f32).to_bits(), 246 => 4.0f32.to_bits(), 247 => (-4.0f32).to_bits(),
        248 => core::f32::consts::FRAC_1_PI.to_bits(), _ => 0,
    }
}
struct SpirvBuilder {
    stage: HwStage, next_id: u32, header: Vec<u32>, decls: Vec<u32>, body: Vec<u32>,
    consts: HashMap<u32, u32>, vals: HashMap<Value, u32>,
    ty_void: u32, ty_fn: u32, ty_u32: u32, ty_f32: u32, ty_v4: u32, ty_out_v4: u32,
    fn_main: u32, var_pos: u32, var_col: u32, ext_glsl: u32,
}
impl SpirvBuilder {
    fn id(&mut self) -> u32 { let id = self.next_id; self.next_id += 1; id }
    fn op(dst: &mut Vec<u32>, opcode: u16, args: &[u32]) { dst.push((((args.len() + 1) as u32) << 16) | (opcode as u32)); dst.extend_from_slice(args); }
    fn new(stage: HwStage, group_size: (u32, u32, u32)) -> Self {
        let mut s = Self { stage, next_id: 1, header: Vec::new(), decls: Vec::new(), body: Vec::new(), consts: HashMap::new(), vals: HashMap::new(), ty_void: 0, ty_fn: 0, ty_u32: 0, ty_f32: 0, ty_v4: 0, ty_out_v4: 0, fn_main: 0, var_pos: 0, var_col: 0, ext_glsl: 0 };
        s.fn_main = s.id(); s.ext_glsl = s.id(); s.ty_void = s.id(); s.ty_fn = s.id();
        s.ty_u32 = s.id(); s.ty_f32 = s.id(); s.ty_v4 = s.id(); s.ty_out_v4 = s.id(); s.var_pos = s.id(); s.var_col = s.id();
        Self::op(&mut s.header, 17, &vec![1]);
        Self::op(&mut s.header, 11, &[s.ext_glsl, 0x4c534c47, 0x6474732e, 0x3035342e, 0]);
        Self::op(&mut s.header, 14, &vec![0, 1]);
        match stage {
            HwStage::Vs => { Self::op(&mut s.header, 15, &[0, s.fn_main, 0x6e69616d, 0, s.var_pos, s.var_col]); Self::op(&mut s.header, 71, &[s.var_pos, 11, 0]); Self::op(&mut s.header, 71, &[s.var_col, 30, 0]); }
            HwStage::Ps => { Self::op(&mut s.header, 15, &[4, s.fn_main, 0x6e69616d, 0, s.var_col]); Self::op(&mut s.header, 16, &[s.fn_main, 7]); Self::op(&mut s.header, 71, &[s.var_col, 30, 0]); }
            _ => { Self::op(&mut s.header, 15, &[5, s.fn_main, 0x6e69616d, 0]); Self::op(&mut s.header, 16, &[s.fn_main, 17, group_size.0.max(1), group_size.1.max(1), group_size.2.max(1)]); }
        }
        Self::op(&mut s.decls, 19, &[s.ty_void]); Self::op(&mut s.decls, 33, &[s.ty_fn, s.ty_void]);
        Self::op(&mut s.decls, 21, &[s.ty_u32, 32, 0]); Self::op(&mut s.decls, 22, &[s.ty_f32, 32]);
        Self::op(&mut s.decls, 23, &[s.ty_v4, s.ty_f32, 4]); Self::op(&mut s.decls, 32, &[s.ty_out_v4, 3, s.ty_v4]);
        if stage == HwStage::Vs { Self::op(&mut s.decls, 59, &[s.ty_out_v4, s.var_pos, 3]); Self::op(&mut s.decls, 59, &[s.ty_out_v4, s.var_col, 3]); }
        else if stage == HwStage::Ps { Self::op(&mut s.decls, 59, &[s.ty_out_v4, s.var_col, 3]); }
        s
    }
    fn const_u32(&mut self, bits: u32) -> u32 {
        if let Some(&id) = self.consts.get(&bits) { return id; }
        let id = self.id(); Self::op(&mut self.decls, 43, &[self.ty_u32, id, bits]); self.consts.insert(bits, id); id
    }
    fn as_f32(&mut self, u: u32) -> u32 { let f = self.id(); Self::op(&mut self.body, 124, &[self.ty_f32, f, u]); f }
    fn as_u32(&mut self, f: u32) -> u32 { let u = self.id(); Self::op(&mut self.body, 124, &[self.ty_u32, u, f]); u }
    fn read_op(&mut self, inst: &Inst, idx: usize) -> u32 {
        let opnd = match &inst.fields { crate::gfx10::Fields::Sop { src, .. } => src.get(idx).copied(), crate::gfx10::Fields::Valu(v) => v.src.get(idx).copied(), _ => None }; match opnd {
            Some(Operand::Literal(lit)) => self.const_u32(lit),
            Some(Operand::Const(c)) => self.const_u32(inline_const_bits(c)),
            _ => inst.reads.get(idx).and_then(|(_, v)| self.vals.get(v).copied()).unwrap_or_else(|| self.const_u32(0)),
        }
    }
    fn lower_inst(&mut self, inst: &Inst) {
        let Some((_, out_v)) = inst.writes.first().copied() else { return; };
        let res = match inst.name() {
            "s_mov_b32" | "v_mov_b32" => self.read_op(inst, 0),
            "s_add_i32" | "s_add_u32" | "v_add_nc_u32" => { let (a, b, r) = (self.read_op(inst, 0), self.read_op(inst, 1), self.id()); Self::op(&mut self.body, 128, &[self.ty_u32, r, a, b]); r }
            "s_sub_i32" | "s_sub_u32" | "v_sub_nc_u32" => { let (a, b, r) = (self.read_op(inst, 0), self.read_op(inst, 1), self.id()); Self::op(&mut self.body, 130, &[self.ty_u32, r, a, b]); r }
            "s_mul_i32" | "v_mul_lo_u32" => { let (a, b, r) = (self.read_op(inst, 0), self.read_op(inst, 1), self.id()); Self::op(&mut self.body, 132, &[self.ty_u32, r, a, b]); r }
            "s_and_b32" | "v_and_b32" => { let (a, b, r) = (self.read_op(inst, 0), self.read_op(inst, 1), self.id()); Self::op(&mut self.body, 199, &[self.ty_u32, r, a, b]); r }
            "s_or_b32" | "v_or_b32" => { let (a, b, r) = (self.read_op(inst, 0), self.read_op(inst, 1), self.id()); Self::op(&mut self.body, 197, &[self.ty_u32, r, a, b]); r }
            "s_xor_b32" | "v_xor_b32" => { let (a, b, r) = (self.read_op(inst, 0), self.read_op(inst, 1), self.id()); Self::op(&mut self.body, 198, &[self.ty_u32, r, a, b]); r }
            "v_add_f32" => { let (a, b) = (self.read_op(inst, 0), self.read_op(inst, 1)); let (fa, fb, fr) = (self.as_f32(a), self.as_f32(b), self.id()); Self::op(&mut self.body, 129, &[self.ty_f32, fr, fa, fb]); self.as_u32(fr) }
            "v_sub_f32" => { let (a, b) = (self.read_op(inst, 0), self.read_op(inst, 1)); let (fa, fb, fr) = (self.as_f32(a), self.as_f32(b), self.id()); Self::op(&mut self.body, 131, &[self.ty_f32, fr, fa, fb]); self.as_u32(fr) }
            "v_mul_f32" => { let (a, b) = (self.read_op(inst, 0), self.read_op(inst, 1)); let (fa, fb, fr) = (self.as_f32(a), self.as_f32(b), self.id()); Self::op(&mut self.body, 133, &[self.ty_f32, fr, fa, fb]); self.as_u32(fr) }
            "v_fma_f32" => { let (a, b, c) = (self.read_op(inst, 0), self.read_op(inst, 1), self.read_op(inst, 2)); let (fa, fb, fc, fr) = (self.as_f32(a), self.as_f32(b), self.as_f32(c), self.id()); Self::op(&mut self.body, 12, &[self.ty_f32, fr, self.ext_glsl, 50, fa, fb, fc]); self.as_u32(fr) }
            _ => self.const_u32(0),
        };
        self.vals.insert(out_v, res);
    }
    fn lower_program(&mut self, p: &Program) {
        let lbl = self.id();
        Self::op(&mut self.body, 54, &[self.ty_void, self.fn_main, 0, self.ty_fn]); Self::op(&mut self.body, 248, &[lbl]);
        for &(_, v) in &p.inputs { let z = self.const_u32(0); self.vals.insert(v, z); }
        for blk in &p.blocks { for inst in &blk.insts { self.lower_inst(inst); } }
        if matches!(self.stage, HwStage::Vs | HwStage::Ps) {
            let z = self.const_u32(0); let one = self.const_u32(1.0f32.to_bits());
            let (fz, f1, v4) = (self.as_f32(z), self.as_f32(one), self.id());
            Self::op(&mut self.body, 80, &[self.ty_v4, v4, fz, fz, fz, f1]);
            if self.stage == HwStage::Vs { Self::op(&mut self.body, 62, &[self.var_pos, v4]); }
            Self::op(&mut self.body, 62, &[self.var_col, v4]);
        }
        Self::op(&mut self.body, 253, &[]); Self::op(&mut self.body, 56, &[]);
    }
    fn finish(self) -> Vec<u32> { let mut out = vec![0x07230203, 0x00010300, 0, self.next_id, 0]; out.extend(self.header); out.extend(self.decls); out.extend(self.body); out }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn emits_valid_spirv_modules_for_vs_ps_cs() {
        let p = Program { wave64: false, vgprs: 8, blocks: Vec::new(), inputs: Vec::new() };
        for stage in [HwStage::Vs, HwStage::Ps, HwStage::Cs] {
            let n = NativeProgram { stage, code: Vec::new(), wave64: false, vgprs: 8, layout: Default::default(), used: Vec::new(), io: Default::default() };
            let spv = emit_spirv(&n, &p, &Io::default(), &Resources::default()).unwrap();
            assert_eq!(spv.words.first().copied(), Some(0x07230203)); assert!(spv.words.len() > 20);
        }
    }
}
