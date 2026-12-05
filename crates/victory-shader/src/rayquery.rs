//! Native PC DXR 1.1 inline `RayQuery` planning and diagnostic BVH shader dumping
//! (`VICTORY_NATIVE_DXR=1` + `VICTORY_RAYQUERY_ALLOW`).
//!
//! When enabled for an allowlisted shader container, this module identifies
//! console `image_bvh*_intersect_ray` traversal loops and describes how to
//! lower them to DXIL 1.6 `dx.op.allocateRayQuery` / `dx.op.rayQuery_*`
//! intrinsics. Any shader whose traversal loop does not match falls back
//! cleanly to the existing software BVH path (`emit/intersect.rs`).

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::Path;

use crate::dxbc::{Container, FourCC};
use crate::gfx10::{Fields, Operand};
use crate::ir::{Program, Reg, Value, idoms, reverse_postorder};
use crate::native::{HwStage, native_programs};
use crate::resource::{BvhNodes, Resources, Site};
use crate::structure::Structured;

/// Tier B any-hit extraction and node-field provenance.
#[path = "rayquery_ahs.rs"]
mod ahs;

thread_local! {
    static NATIVE_RQ: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` with native DXR 1.1 `RayQuery` lowering enabled on the current thread.
pub fn with_native<T>(f: impl FnOnce() -> T) -> T {
    let prev = NATIVE_RQ.with(|c| c.replace(true));
    let out = f();
    NATIVE_RQ.with(|c| c.set(prev));
    out
}

/// Whether native DXR 1.1 `RayQuery` lowering is active for the current translation.
pub fn native() -> bool {
    NATIVE_RQ.with(Cell::get)
}

/// Rewrites exec-masked inline any-hits of `native` into the branched form the
/// Tier B matcher lowers (see `ahs::split_inline`). Call only for a native
/// (`with_native`) translation, before building the program. Returns how many.
pub fn split_inline_any_hits(native: &mut crate::native::NativeProgram) -> usize {
    ahs::split_inline(native).len()
}

/// Where the TLAS acceleration structure handle comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlasSource {
    /// RTAS SRV loaded from the shader-visible descriptor heap; the host slot
    /// holds a native PC `RAYTRACING_ACCELERATION_STRUCTURE` SRV.
    Heap { load: Site, first: u8 },
}

/// 32-bit operand (either compile-time constant or SSA IR value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operand32 {
    Const(u32),
    Val(Value),
}

/// Ray input values entering a traversal loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RayIn {
    pub origin: [Value; 3],
    pub dir: [Value; 3],
    pub tmin: Operand32,
    pub tmax: Value,
}

/// How one post-loop live value or node-field load maps to a DXIL `RayQuery` query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveOut {
    CommittedT,
    Bary(u8),
    HitKind,
    Status,
    InstanceNodePtrNonZero,
    LeafNodePtrNonZero,
    InstanceIndex,
    InstanceId,
    Contribution,
    GeometryIndex,
    PrimitiveIndex,
    ObjectToWorld(u8, u8),
    WorldToObject(u8, u8),
    /// Side-state header phi carried across candidate any-hit iterations (`36f0`/`b58e`/`3592`).
    Side(Value),
    Const(u32),
    Unchanged(Value),
}

/// DXIL 1.6 `RayQuery` query replacing a console BVH node-field load (`Site`).
#[derive(Debug, Clone)]
pub enum Query {
    CandI32(u32),
    CommI32(u32),
    CandF32(u32),
    CommF32(u32),
    CandBary(u8),
    CommBary(u8),
    CandFrontFace,
    CommFrontFace,
    /// `row` (0..3); `col` comes from the write dword index `k` of the load.
    CandMatrix(u8),
    /// `row` (0..3); `col` comes from the write dword index `k` of the load.
    CommMatrix(u8),
    /// Shifts an inner `i32` query left by 8 bits (e.g. `Leaf+48 = GeometryIndex << 8`).
    Shl8(Box<Query>),
    Const(u32),
    /// Vertex `role` (0..3, component from the write dword) of a stand-in
    /// triangle whose geometric face normal matches the committed triangle's
    /// exact object-space face normal from `SLOT_RT_META` / `SLOT_RT_FACES`
    /// (`VICTORY_RAYQUERY_FACE_POOL=1`).
    CommFaceVertex(u8),
}

/// `VICTORY_RAYQUERY_FACE_POOL=1`: lower post-trace reads of a committed
/// triangle's vertex positions (`XDXR_GetHitTriangleVertexPositions`, used by
/// `6d7f` T0–T5 for its geometric face normal) using exact face normals from
/// the GPU face-normal pool (`SLOT_RT_META` / `SLOT_RT_FACES`). Part of the RT
/// shader cache key.
pub fn rayquery_face_pool() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_RAYQUERY_FACE_POOL").is_some_and(|v| v == "1")
    })
}

/// How one walker live-in value read inside an inlined any-hit subgraph binds
/// to DXR candidate state inside the `Proceed()` candidate block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bind {
    /// `T * s` (`res.x`), where `s = frontFace ? 1.0 : -1.0`.
    TNum,
    /// `s = frontFace ? 1.0 : -1.0` (`res.y` / `rcp`).
    TDen,
    /// `u * s` (`res.z`).
    INum,
    /// `v * s` (`res.w`).
    JNum,
    /// `s = frontFace ? 1.0 : -1.0` (`v_rcp_f32(res.y)`).
    Rcp,
    /// `CandidateTriangleRayT` (`op 199`).
    T,
    /// `CandidateTriangleBarycentrics` (`op 193`, `0` or `1`).
    Bary(u8),
    /// `0` (packed `RayState` with `ccw = 0`, since DXR already applies instance CCW).
    State,
    /// `CandidateInstanceContributionToHitGroupIndex << 7`.
    StateContrib,
    /// `select(CommittedStatus != 0, CommittedRayT, tmax)`.
    CommT,
    /// `select(CandidateTriangleFrontFace, 0xFE, 0xFF)`.
    HitKind,
    /// Side-state loop phi in the DXIL `Proceed()` header.
    Side(Value),
    /// Constant 32-bit value (e.g. `1` for pending pointer nonzero checks).
    Const(u32),
    /// A loop-invariant walker value: the value it holds on loop entry.
    Same(Value),
}

/// Inlined any-hit subgraph (`XboxRayQuery<..., InlineAHSLambda>`) kept inside
/// the DXIL `Proceed()` candidate loop without block cloning.
#[derive(Debug, Clone)]
pub struct Ahs {
    pub entry: usize,
    pub exit: usize,
    pub split: usize,
    pub inside: Vec<bool>,
    /// `(acc_val, accept_eq)`: commit non-opaque triangle hit iff `acc_val == accept_eq`.
    pub acc: (Value, u32),
    pub first_hit: bool,
    /// Walker live-ins read inside `ahs.inside`, bound in the DXIL `cand` block.
    pub bind: Vec<(Value, Bind)>,
    /// Side-state header phis: `(header_phi_val, preheader_init_val, ahs_exit_val)`.
    pub side: Vec<(Value, Value, Value)>,
    /// SSA values inside `ahs.inside` tainted by per-lane candidate data (`v_readfirstlane` -> own lane).
    pub own_lane: HashSet<Value>,
    /// SMEM descriptor load sites inside `ahs.inside` with tainted offsets (`NonUniformResourceIndex`).
    pub nonuniform_loads: HashSet<Site>,
}

/// One console BVH traversal loop scheduled for replacement by DXIL 1.6 `RayQuery`.
#[derive(Debug, Clone)]
pub struct TracePlan {
    pub header: usize,
    pub preheader: usize,
    pub exit: usize,
    pub inside: Vec<bool>,
    pub tlas: TlasSource,
    pub ray: RayIn,
    pub flags: Operand32,
    pub mask: Operand32,
    pub const_flags: u32,
    /// `(exit_phi_value, LiveOut)` for every phi in `exit` that receives a value
    /// from the replaced traversal loop.
    pub outs: Vec<(Value, LiveOut)>,
    /// Optional inlined any-hit subgraph (`None` = opaque Tier A).
    pub ahs: Option<Ahs>,
    /// Console BVH node-field loads replaced directly by DXIL `RayQuery` queries
    /// (both `Candidate*` inside `ahs.inside` and `Committed*` post-loop).
    pub replace: Vec<(Site, Query)>,
    /// Optional `(root_check_block, preheader)` whose `rootNodePtr > 0` check
    /// should unconditionally branch to `preheader` (avoids reading Xbox TLAS
    /// header `+48` so Stage C works with `xboxbvhbuilder.dll` skipped).
    pub skip_root_branch: Option<(usize, usize)>,
    /// Instructions before/inside/after the loop that read Xbox BVH metadata
    /// (e.g. `TLAS+48` root load, `Inst+60` BLAS pointer load) and are skipped.
    pub skip_insts: Vec<Site>,
    /// Index of the `RayQuery` object this trace uses. Traces whose committed
    /// results meet in one join (the same post-loop loads read either) share one,
    /// so `Committed*` after the join names whichever of them ran last.
    pub rq_slot: usize,
}

/// Maps every SSA [`Value`] to its defining site `(block, inst)` or phi `(block, phi_idx)`.
enum Def {
    Inst(usize, usize),
    Phi(usize, usize),
}

fn build_defs(p: &Program) -> HashMap<Value, Def> {
    let mut defs = HashMap::new();
    for (b, blk) in p.blocks.iter().enumerate() {
        for (pi, phi) in blk.phis.iter().enumerate() {
            defs.insert(phi.value, Def::Phi(b, pi));
        }
        for (ii, inst) in blk.insts.iter().enumerate() {
            for &(_, v) in &inst.writes {
                defs.insert(v, Def::Inst(b, ii));
            }
        }
    }
    defs
}

fn dominates(idom: &[usize], mut b: usize, dom: usize) -> bool {
    loop {
        if b == dom {
            return true;
        }
        let next = idom[b];
        if next == b {
            return false;
        }
        b = next;
    }
}

/// Collects all blocks in the natural loop headed by `header` (union of all
/// back-edges `latch -> header` where `header` dominates `latch`).
fn natural_loop(p: &Program, idom: &[usize], header: usize) -> Vec<bool> {
    let mut inside = vec![false; p.blocks.len()];
    inside[header] = true;
    let mut work = VecDeque::new();
    for &pred in &p.blocks[header].preds {
        if dominates(idom, pred, header) && !inside[pred] {
            inside[pred] = true;
            work.push_back(pred);
        }
    }
    while let Some(b) = work.pop_front() {
        for &pred in &p.blocks[b].preds {
            if !inside[pred] {
                inside[pred] = true;
                work.push_back(pred);
            }
        }
    }
    inside
}

fn non_exec_reads(inst: &crate::ir::Inst) -> impl Iterator<Item = Value> + '_ {
    inst.reads
        .iter()
        .filter(|&&(r, _)| !matches!(r, Reg::S(126 | 127) | Reg::Scc))
        .map(|&(_, v)| v)
}

/// Resolves an operand `v` entering `header` from `preheader` (peeling copies,
/// `v_cndmask_b32` BACK_TO_TLAS resets, and `header`/interior phis).
fn value_from_preheader(
    p: &Program,
    defs: &HashMap<Value, Def>,
    inside: &[bool],
    header: usize,
    preheader: usize,
    start: Value,
) -> Option<Value> {
    let pre_idx = p.blocks[header]
        .preds
        .iter()
        .position(|&pred| pred == preheader)?;
    let mut visited = HashSet::new();
    let mut work: VecDeque<(Value, usize)> = VecDeque::new();
    work.push_back((start, 0));
    while let Some((v, depth)) = work.pop_front() {
        if depth > 14 || !visited.insert(v) {
            continue;
        }
        match defs.get(&v) {
            Some(&Def::Phi(b, pi)) if b == header => {
                let arg = p.blocks[b].phis[pi].args[pre_idx];
                work.push_back((arg, depth + 1));
            }
            Some(&Def::Phi(b, pi)) if inside[b] => {
                for &a in &p.blocks[b].phis[pi].args {
                    work.push_back((a, depth + 1));
                }
            }
            Some(&Def::Inst(b, ii)) if inside[b] => {
                let inst = &p.blocks[b].insts[ii];
                let name = inst.machine.name().unwrap_or("");
                if matches!(name, "v_mov_b32" | "s_mov_b32" | "v_readfirstlane_b32") {
                    for r in non_exec_reads(inst) {
                        work.push_back((r, depth + 1));
                    }
                } else if name == "v_cndmask_b32" {
                    // `v_cndmask_b32 dst, cur, world, vcc(BACK_TO_TLAS)`: prefer data operands (first 2).
                    let ops: Vec<Value> = non_exec_reads(inst).take(2).collect();
                    // Check world operand (src1) first if it's already outside `inside`!
                    for &r in ops.iter().rev() {
                        match defs.get(&r) {
                            Some(&Def::Inst(db, _)) | Some(&Def::Phi(db, _)) if !inside[db] => {
                                return Some(r);
                            }
                            None => return Some(r),
                            _ => work.push_back((r, depth + 1)),
                        }
                    }
                }
            }
            Some(&Def::Inst(b, _)) | Some(&Def::Phi(b, _)) if !inside[b] => return Some(v),
            None => return Some(v),
            _ => {}
        }
    }
    None
}

/// Traces a value inside `header`/`preheader` back to an `s_load_dwordx4` RTAS
/// SRV descriptor load (works for both 32-bit HT `s0 = vaBVH>>8` and 64-bit
/// ShortStack `addr[0..1] = ((vaBVH>>8)<<5) + node`).
fn trace_tlas_load(
    p: &Program,
    defs: &HashMap<Value, Def>,
    inside: &[bool],
    header: usize,
    preheader: usize,
    seeds: &[Value],
) -> Option<(Site, u8)> {
    let mut visited = HashSet::new();
    let mut work: VecDeque<(Value, usize)> = VecDeque::new();
    for &seed in seeds {
        if let Some(v) = value_from_preheader(p, defs, inside, header, preheader, seed) {
            work.push_back((v, 0));
        }
        work.push_back((seed, 0));
    }
    while let Some((v, depth)) = work.pop_front() {
        if depth > 18 || !visited.insert(v) {
            continue;
        }
        match defs.get(&v) {
            Some(&Def::Phi(b, pi)) => {
                if b == header {
                    if let Some(pre_idx) = p.blocks[header].preds.iter().position(|&pr| pr == preheader) {
                        work.push_back((p.blocks[b].phis[pi].args[pre_idx], depth + 1));
                    }
                } else if !inside[b] {
                    for &a in &p.blocks[b].phis[pi].args {
                        work.push_back((a, depth + 1));
                    }
                }
            }
            Some(&Def::Inst(b, ii)) => {
                let inst = &p.blocks[b].insts[ii];
                let name = inst.machine.name().unwrap_or("");
                if matches!(name, "s_load_dwordx4" | "s_load_dwordx8") && !inside[b] {
                    let first = inst
                        .writes
                        .iter()
                        .position(|&(_, w)| w == v)
                        .unwrap_or(0) as u8;
                    // RTAS SRV base address is in descriptor dwords 0..1 (`first` = 0 or 1).
                    if first <= 1 {
                        return Some(((b, ii), 0));
                    }
                }
                // Follow simple address/shift/move/bitfield ops only (never traverse global_load!).
                if matches!(
                    name,
                    "s_mov_b32"
                        | "s_mov_b64"
                        | "v_mov_b32"
                        | "v_readfirstlane_b32"
                        | "v_readlane_b32"
                        | "s_lshr_b64"
                        | "s_lshr_b32"
                        | "s_lshl_b64"
                        | "s_lshl_b32"
                        | "v_lshlrev_b64"
                        | "v_lshlrev_b32"
                        | "v_lshrrev_b64"
                        | "v_lshrrev_b32"
                        | "s_and_b32"
                        | "s_or_b32"
                        | "v_and_b32"
                        | "v_or_b32"
                        | "v_bfi_b32"
                        | "v_alignbit_b32"
                        | "v_add_co_u32"
                        | "v_add_co_ci_u32"
                        | "v_add_nc_u32"
                        | "v_lshl_add_u32"
                        | "v_lshl_or_b32"
                        | "v_cndmask_b32"
                        | "s_cselect_b32"
                ) {
                    for &(_, r) in &inst.reads {
                        work.push_back((r, depth + 1));
                    }
                }
            }
            None => {}
        }
    }
    None
}

/// Extracts `(is64, tlas_seeds, extent, origin, dir)` from a 32-bit or 64-bit
/// `image_bvh*_intersect_ray`.
fn bvh_site_operands(
    p: &Program,
    site: Site,
) -> Option<(bool, Vec<Value>, Value, [Value; 3], [Value; 3])> {
    let inst = &p.blocks[site.0].insts[site.1];
    let name = inst.machine.name()?;
    let is64 = match name {
        "image_bvh_intersect_ray" => false,
        "image_bvh64_intersect_ray" => true,
        _ => return None,
    };
    let Fields::Image { addr, rsrc, .. } = &inst.fields else {
        return None;
    };
    let mut vgprs = Vec::with_capacity(12);
    for op in addr {
        match *op {
            Operand::Vector { reg, dwords } => {
                for k in 0..dwords {
                    vgprs.push(inst.read(Reg::V(reg.wrapping_add(k)))?);
                }
            }
            _ => return None,
        }
    }
    let off = usize::from(is64);
    if vgprs.len() < 8 + off {
        return None;
    }
    let extent = vgprs[1 + off];
    let origin = [vgprs[2 + off], vgprs[3 + off], vgprs[4 + off]];
    let dir = [vgprs[5 + off], vgprs[6 + off], vgprs[7 + off]];
    let mut seeds = Vec::new();
    if is64 {
        seeds.push(vgprs[0]);
        seeds.push(vgprs[1]);
    } else if let Operand::Scalar { code, .. } = *rsrc {
        if let Some(s0) = inst.read(Reg::S(code)) {
            seeds.push(s0);
        }
    }
    Some((is64, seeds, extent, origin, dir))
}

fn inst_src_ops(fields: &Fields) -> &[Operand] {
    match fields {
        Fields::Sop { src, .. } => src,
        Fields::Valu(v) => &v.src,
        _ => &[],
    }
}

fn op_i32_const(op: &Operand) -> Option<i32> {
    match *op {
        Operand::Const(c) if (128..=192).contains(&c) => Some(i32::from(c - 128)),
        Operand::Const(c) if (193..=208).contains(&c) => Some(-(i32::from(c - 192))),
        Operand::Literal(u) => Some(u as i32),
        _ => None,
    }
}

fn op_f32_bits(op: &Operand) -> Option<u32> {
    match *op {
        Operand::Const(128) => Some(0.0f32.to_bits()),
        Operand::Const(240) => Some(0.5f32.to_bits()),
        Operand::Const(241) => Some((-0.5f32).to_bits()),
        Operand::Const(242) => Some(1.0f32.to_bits()),
        Operand::Const(243) => Some((-1.0f32).to_bits()),
        Operand::Const(244) => Some(2.0f32.to_bits()),
        Operand::Const(245) => Some((-2.0f32).to_bits()),
        Operand::Const(246) => Some(4.0f32.to_bits()),
        Operand::Const(247) => Some((-4.0f32).to_bits()),
        Operand::Literal(u) => Some(u),
        _ => None,
    }
}

fn has_src_i32(fields: &Fields, val: i32) -> bool {
    inst_src_ops(fields)
        .iter()
        .any(|op| op_i32_const(op) == Some(val))
}

fn first_src_literal(fields: &Fields) -> Option<u32> {
    inst_src_ops(fields).iter().find_map(|op| match *op {
        Operand::Literal(u) => Some(u),
        _ => None,
    })
}

/// Checks if `val` is an iteration counter (initialized to 0 before the loop
/// and only incremented by +1 inside the loop).
fn is_iter_counter(
    p: &Program,
    defs: &HashMap<Value, Def>,
    inside: &[bool],
    v: Value,
) -> bool {
    let mut seen = HashSet::new();
    let mut stack = vec![v];
    let mut saw_add1 = false;
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur) {
            continue;
        }
        match defs.get(&cur) {
            Some(&Def::Phi(b, pi)) if inside[b] => {
                for &a in &p.blocks[b].phis[pi].args {
                    stack.push(a);
                }
            }
            Some(&Def::Inst(b, ii)) if inside[b] => {
                let inst = &p.blocks[b].insts[ii];
                let name = inst.machine.name().unwrap_or("");
                if name == "v_add_nc_u32" || name == "s_add_u32" || name == "s_add_i32" {
                    let data_reads: Vec<Value> = non_exec_reads(inst).collect();
                    if data_reads.len() == 1 && has_src_i32(&inst.fields, 1) {
                        saw_add1 = true;
                        stack.push(data_reads[0]);
                    } else {
                        return false;
                    }
                } else if name == "v_mov_b32" || name == "s_mov_b32" {
                    for r in non_exec_reads(inst) {
                        stack.push(r);
                    }
                } else {
                    return false;
                }
            }
            Some(&Def::Inst(b, ii)) if !inside[b] => {
                let inst = &p.blocks[b].insts[ii];
                let name = inst.machine.name().unwrap_or("");
                if name == "v_mov_b32" || name == "s_mov_b32" {
                    let data_reads: Vec<Value> = non_exec_reads(inst).collect();
                    if data_reads.is_empty() {
                        if !has_src_i32(&inst.fields, 0) {
                            return false;
                        }
                    } else {
                        for r in data_reads {
                            stack.push(r);
                        }
                    }
                } else {
                    return false;
                }
            }
            _ => return false,
        }
    }
    saw_add1
}

/// Returns true if `reg` is an actual source operand of `inst` (as opposed to
/// the implicit old-destination read added by `ir.rs` for inactive-lane masking).
fn is_real_src_read(inst: &crate::ir::Inst, reg: Reg) -> bool {
    let is_dst = inst.writes.iter().any(|&(wreg, _)| wreg == reg);
    if !is_dst {
        return true;
    }
    let op_contains = |op: &Operand| match (reg, *op) {
        (Reg::V(r), Operand::Vector { reg: base, dwords }) => {
            r >= base && r < base.wrapping_add(dwords)
        }
        (Reg::S(c), Operand::Scalar { code, dwords }) => {
            c >= code && c < code.wrapping_add(dwords)
        }
        _ => false,
    };
    match &inst.fields {
        Fields::Sop { src, .. } => src.iter().any(op_contains),
        Fields::Valu(v) => v.src.iter().any(op_contains),
        Fields::Smem { base, soffset, .. } => op_contains(base) || op_contains(soffset),
        Fields::Buffer { addr, rsrc, soffset, data, .. } => {
            op_contains(addr)
                || op_contains(rsrc)
                || op_contains(soffset)
                || (inst.machine.name().is_some_and(|n| n.contains("store") || n.contains("atomic"))
                    && data.as_ref().is_some_and(op_contains))
        }
        Fields::Flat { addr, saddr, data, .. } => {
            addr.as_ref().is_some_and(op_contains)
                || saddr.as_ref().is_some_and(op_contains)
                || data.as_ref().is_some_and(op_contains)
        }
        Fields::Ds { addr, data, .. } => {
            addr.as_ref().is_some_and(op_contains) || data.iter().any(op_contains)
        }
        Fields::Image { addr, rsrc, sampler, data, .. } => {
            addr.iter().any(op_contains)
                || op_contains(rsrc)
                || sampler.as_ref().is_some_and(op_contains)
                || (inst.machine.name().is_some_and(|n| n.contains("store") || n.contains("atomic"))
                    && op_contains(data))
        }
        Fields::Exp { src, .. } => src.iter().flatten().any(op_contains),
        _ => true,
    }
}

/// Checks if `target` is only ever used as an implicit old-destination fallback
/// (never as a real source operand) outside `inside`.
fn only_dst_fallback(p: &Program, inside: &[bool], target: Value) -> bool {
    let mut saw_fallback = false;
    for (b, blk) in p.blocks.iter().enumerate() {
        if inside[b] {
            continue;
        }
        for inst in &blk.insts {
            for &(reg, rv) in &inst.reads {
                if rv != target {
                    continue;
                }
                if is_real_src_read(inst, reg) {
                    return false;
                }
                saw_fallback = true;
            }
        }
    }
    saw_fallback
}

/// Checks if `val` is an iteration-limit-hit flag (`v_cndmask_b32 X, 0, -1, vcc`
/// driven by `s_cmp_eq_u32 cnt, -1` on a loop-carried `+1` SGPR counter, as in
/// `f22a` T3/T4, `b58e` T6, `3592` T6, `6d7f` T6).
fn is_iter_limit_flag(
    p: &Program,
    defs: &HashMap<Value, Def>,
    inside: &[bool],
    v: Value,
) -> bool {
    let Some(&Def::Inst(b, ii)) = defs.get(&v) else {
        return false;
    };
    if !inside[b] {
        return false;
    }
    let inst = &p.blocks[b].insts[ii];
    if inst.machine.name() != Some("v_cndmask_b32") {
        return false;
    }
    if !(has_src_i32(&inst.fields, 0) && has_src_i32(&inst.fields, -1)) {
        return false;
    }
    // Check that the condition traces back to `s_cmp_eq_u32 cnt, -1` inside `inside`.
    let mut visited = HashSet::new();
    let mut queue: VecDeque<(Value, usize)> = VecDeque::new();
    for r in non_exec_reads(inst) {
        queue.push_back((r, 0));
    }
    while let Some((cur, depth)) = queue.pop_front() {
        if depth > 8 || !visited.insert(cur) {
            continue;
        }
        if let Some(&Def::Inst(db, dii)) = defs.get(&cur)
            && inside[db]
        {
            let di = &p.blocks[db].insts[dii];
            let dn = di.machine.name().unwrap_or("");
            if dn == "s_cmp_eq_u32" && has_src_i32(&di.fields, -1) {
                return true;
            }
            if matches!(
                dn,
                "v_cmp_eq_u32"
                    | "v_cmp_ne_u32"
                    | "v_and_b32"
                    | "s_cselect_b32"
                    | "s_and_b32"
                    | "v_mov_b32"
                    | "s_mov_b32"
            ) {
                for &(_, rv) in &di.reads {
                    queue.push_back((rv, depth + 1));
                }
            }
        }
    }
    false
}

/// Checks if `val` is only ever compared against XDXR's iteration limit (`0xfffe` / `0xffff`,
/// or `== -1` for the scalar iteration-limit-hit flag).
fn only_tested_iter_limit(p: &Program, inside: &[bool], target: Value) -> bool {
    let mut used = false;
    for (b, blk) in p.blocks.iter().enumerate() {
        if inside[b] {
            continue;
        }
        for inst in &blk.insts {
            if !inst
                .reads
                .iter()
                .any(|&(r, v)| v == target && is_real_src_read(inst, r))
            {
                continue;
            }
            used = true;
            let name = inst.machine.name().unwrap_or("");
            let ok = (matches!(
                name,
                "v_cmp_lt_u32" | "v_cmp_gt_u32" | "v_cmp_ge_u32" | "v_cmp_le_u32"
            ) && inst_src_ops(&inst.fields)
                .iter()
                .any(|op| matches!(op_i32_const(op), Some(0x0000_fffe | 0x0000_ffff))))
                || (matches!(name, "v_cmp_eq_u32" | "v_cmp_ne_u32")
                    && has_src_i32(&inst.fields, -1));
            if !ok {
                return false;
            }
        }
    }
    used
}

/// Checks if `val` is only ever tested as a committed leaf status (`!= 0`, `== 0`,
/// or XDXR's `CommittedStatus`: `(leaf & 4) < 4` / `(leaf & 7) < 4` after `!= 0`).
fn only_tested_status(p: &Program, inside: &[bool], target: Value) -> bool {
    let mut used = false;
    let mut queue = VecDeque::new();
    let mut seen = HashSet::new();
    queue.push_back(target);
    seen.insert(target);
    while let Some(cur) = queue.pop_front() {
        for (b, blk) in p.blocks.iter().enumerate() {
            if inside[b] {
                continue;
            }
            for phi in &blk.phis {
                if phi.args.contains(&cur) && seen.insert(phi.value) {
                    // Only follow phi if every other arg is 0 or also status.
                    queue.push_back(phi.value);
                }
            }
            for inst in &blk.insts {
                let mut real_read = false;
                for &(reg, rv) in &inst.reads {
                    if rv == cur && is_real_src_read(inst, reg) {
                        real_read = true;
                        break;
                    }
                }
                if !real_read {
                    continue;
                }
                used = true;
                let name = inst.machine.name().unwrap_or("");
                let n_data = non_exec_reads(inst)
                    .filter(|&rv| {
                        inst.reads
                            .iter()
                            .any(|&(r, v)| v == rv && is_real_src_read(inst, r))
                    })
                    .count();
                let ok = (matches!(
                    name,
                    "v_cmp_ne_u32"
                        | "v_cmp_eq_u32"
                        | "v_cmpx_ne_u32"
                        | "v_cmpx_eq_u32"
                        | "s_cmp_lg_u32"
                        | "s_cmp_eq_u32"
                ) && n_data == 1
                    && has_src_i32(&inst.fields, 0))
                    || (matches!(name, "v_and_b32" | "s_and_b32")
                        && n_data == 1
                        && (has_src_i32(&inst.fields, 4) || has_src_i32(&inst.fields, 7)))
                    || (matches!(name, "v_bfe_u32" | "s_bfe_u32") && n_data == 1)
                    || (matches!(name, "v_mov_b32" | "s_mov_b32") && n_data == 1)
                    || (name == "v_cndmask_b32" && {
                        // Follow `v_cndmask` results into the status check queue!
                        for &(_, w) in &inst.writes {
                            if seen.insert(w) {
                                queue.push_back(w);
                            }
                        }
                        true
                    });
                if !ok {
                    return false;
                }
            }
        }
    }
    used
}

/// Absorbs trivial loop-exit trampolines (blocks whose predecessors are all in
/// `inside`, containing no side effects, and jumping unconditionally to `t`) so
/// multi-trampoline exits (`B24/B55/B57 -> B59`) collapse to their single merge
/// block `B59`.
fn absorb_exit_trampolines(p: &Program, inside: &mut [bool]) {
    let mut changed = true;
    while changed {
        changed = false;
        for b in 0..p.blocks.len() {
            if inside[b] {
                continue;
            }
            if p.blocks[b].preds.is_empty() || !p.blocks[b].preds.iter().all(|&pr| inside[pr]) {
                continue;
            }
            let crate::ir::Exit::Jump(target) = p.blocks[b].exit else {
                continue;
            };
            if inside[target] {
                continue;
            }
            let is_trampoline = p.blocks[b].insts.iter().all(|i| {
                let n = i.machine.name().unwrap_or("");
                n == "s_branch" || n == "s_nop" || n == "v_nop" || n == "s_mov_b32" || n == "v_mov_b32"
            });
            if is_trampoline {
                inside[b] = true;
                changed = true;
            }
        }
    }
}

/// Analyzes `p` for console BVH traversal loops replaceable by native DXR 1.1 `RayQuery`.
/// Returns an empty vector to fall back cleanly to the software BVH path.
pub fn plan_all(p: &Program, st: &Structured, res: &Resources) -> Vec<TracePlan> {
    plan_all_why(p, st, res).unwrap_or_default()
}

pub(crate) fn plan_all_why(
    p: &Program,
    _st: &Structured,
    res: &Resources,
) -> Result<Vec<TracePlan>, &'static str> {
    if res.bvh.is_empty() {
        return Err("no bvh sites");
    }
    // Every BVH site must use memory-backed nodes with barycentric return mode (bit 27).
    const RETURN_BARYCENTRICS: u32 = 1 << 27;
    for &(_, nodes) in &res.bvh {
        match nodes {
            BvhNodes::Memory { word3, .. } if word3 & RETURN_BARYCENTRICS != 0 => {}
            _ => return Err("non-memory or non-barycentric bvh"),
        }
    }

    let order = reverse_postorder(&p.blocks);
    let mut rpo_idx = vec![usize::MAX; p.blocks.len()];
    for (idx, &b) in order.iter().enumerate() {
        rpo_idx[b] = idx;
    }
    let idom = idoms(&p.blocks, &order, &rpo_idx);
    let defs = build_defs(p);

    // Find all natural loops (outermost first) that are pure (no stores/exports/barriers).
    let mut headers: Vec<usize> = order
        .iter()
        .copied()
        .filter(|&b| p.blocks[b].preds.iter().any(|&pred| dominates(&idom, pred, b)))
        .collect();
    headers.sort_by_key(|&b| rpo_idx[b]);

    let is_pure_loop = |loop_set: &[bool]| -> bool {
        // The inlined any-hit may load and sample; the walker around it may not.
        let ahs_blocks = match ahs::region(p, &defs, &idom, loop_set) {
            Ok(Some(rg)) => rg.inside,
            Ok(None) => vec![false; p.blocks.len()],
            Err(_) => return false,
        };
        for (b, &in_l) in loop_set.iter().enumerate() {
            if !in_l || ahs_blocks[b] {
                continue;
            }
            for inst in &p.blocks[b].insts {
                let name = inst.machine.name().unwrap_or("");
                if name.starts_with("buffer_store")
                    || name.starts_with("buffer_load")
                    || name.starts_with("s_buffer_load")
                    || name.starts_with("tbuffer_")
                    || name.starts_with("global_store")
                    || name.starts_with("flat_store")
                    || name.starts_with("image_store")
                    || name.starts_with("image_sample")
                    || name.starts_with("image_load")
                    || name.starts_with("exp")
                    || name.starts_with("s_barrier")
                    || name.starts_with("s_sendmsg")
                {
                    return false;
                }
            }
        }
        true
    };

    // Group BVH sites by their outermost pure natural loop (skipping sites inside
    // any-hit / impure loops so opaque traces in mixed shaders still lower!).
    let mut chosen_loops: Vec<(usize, Vec<bool>, Vec<Site>)> = Vec::new();
    for &(site, _) in &res.bvh {
        if let Some((_, _, sites)) = chosen_loops.iter_mut().find(|(_, ls, _)| ls[site.0]) {
            sites.push(site);
            continue;
        }
        let mut found = None;
        for &h in &headers {
            let ls = natural_loop(p, &idom, h);
            if ls[site.0] && is_pure_loop(&ls) {
                found = Some((h, ls));
                break;
            }
        }
        if let Some((h, ls)) = found {
            chosen_loops.push((h, ls, vec![site]));
        }
    }
    if chosen_loops.is_empty() {
        return Err("bvh site not in a pure natural loop (possible AHS/texture or outer store)");
    }

    // Per-trace fixpoint planning (§4.1): start with all candidate loops in
    // `all_excluded` so false liveness into a *subsequent* lowered trace's
    // header phi (e.g. `f607` T0 V(21) -> T1, `0873` T0 V(19) -> T1) does not
    // block planning. If any loop fails to plan, remove its blocks from
    // `all_excluded` and re-plan until convergence!
    let mut active: Vec<bool> = vec![true; chosen_loops.len()];
    let mut expanded_loops: Vec<(usize, Vec<bool>, Vec<Site>)> = chosen_loops
        .into_iter()
        .map(|(h, mut ls, sites)| {
            absorb_exit_trampolines(p, &mut ls);
            (h, ls, sites)
        })
        .collect();
    // Every candidate trace's TLAS descriptor load (post-loop joins mix them).
    let mut tlas_roots: Vec<Site> = Vec::new();
    for (h, ls, sites) in &expanded_loops {
        let outside: Vec<usize> = p.blocks[*h].preds.iter().copied().filter(|&q| !ls[q]).collect();
        let [pre] = outside[..] else { continue };
        if let Some((_, seeds, ..)) = bvh_site_operands(p, sites[0])
            && let Some((load, _)) = trace_tlas_load(p, &defs, ls, *h, pre, &seeds)
            && !tlas_roots.contains(&load)
        {
            tlas_roots.push(load);
        }
    }
    let mut plans: Vec<TracePlan> = Vec::new();
    let mut last_err = "no bvh sites in pure natural loop";
    loop {
        let mut all_excluded = vec![false; p.blocks.len()];
        for (idx, (_, ls, _)) in expanded_loops.iter().enumerate() {
            if active[idx] {
                for (b, &in_l) in ls.iter().enumerate() {
                    all_excluded[b] |= in_l;
                }
            }
        }
        plans.clear();
        let mut dropped_any = false;
        for (idx, (header, inside, bvh_sites)) in expanded_loops.iter_mut().enumerate() {
            if !active[idx] {
                continue;
            }
            match plan_single_loop(
                p,
                &defs,
                &idom,
                *header,
                inside.clone(),
                bvh_sites,
                &all_excluded,
                &tlas_roots,
            ) {
                Ok(plan) => plans.push(plan),
                Err(e) => {
                    if std::env::var_os("VICTORY_RQ_DEBUG").is_some() {
                        eprintln!(
                            "RQDEBUG trace loop hdr b{header} @{:#x} declined: {e}",
                            p.blocks[*header].offset
                        );
                    }
                    last_err = e;
                    active[idx] = false;
                    dropped_any = true;
                }
            }
        }
        if !dropped_any {
            break;
        }
    }
    if plans.is_empty() {
        return Err(last_err);
    }
    share_ray_queries(&mut plans);
    Ok(plans)
}

#[allow(clippy::too_many_arguments)]
fn plan_single_loop(
    p: &Program,
    defs: &HashMap<Value, Def>,
    idom: &[usize],
    header: usize,
    mut inside: Vec<bool>,
    bvh_sites: &[Site],
    all_excluded: &[bool],
    tlas_roots: &[Site],
) -> Result<TracePlan, &'static str> {
    let first_bvh = bvh_sites[0];

    let outside_preds: Vec<usize> = p.blocks[header]
        .preds
        .iter()
        .copied()
        .filter(|&pred| !inside[pred])
        .collect();
    if outside_preds.len() != 1 {
        return Err("multiple outside preds to loop header");
    }
    let preheader = outside_preds[0];

    let mut exit_targets: HashSet<usize> = HashSet::new();
    for (b, &in_l) in inside.iter().enumerate() {
        if !in_l {
            continue;
        }
        match p.blocks[b].exit {
            crate::ir::Exit::Jump(t) => {
                if !inside[t] {
                    exit_targets.insert(t);
                }
            }
            crate::ir::Exit::Branch { taken, not_taken } => {
                if !inside[taken] {
                    exit_targets.insert(taken);
                }
                if !inside[not_taken] {
                    exit_targets.insert(not_taken);
                }
            }
            crate::ir::Exit::End | crate::ir::Exit::Indirect => {
                return Err("end/indirect inside loop");
            }
        }
    }
    if exit_targets.len() != 1 {
        return Err("multiple loop exits (possible AHS/non-opaque)");
    }
    let exit = *exit_targets.iter().next().unwrap();

    let mut has_ds_wrxchg = false;
    let mut inst_mask: Option<u32> = None;
    let mut has_skip_proc = false;
    let mut has_cull_back = false;
    let mut has_cull_front = false;
    let mut has_accept_first_hit = false;
    let mut tmin_bits: Option<u32> = None;
    let region = ahs::region(p, defs, idom, &inside)?;
    let ahs_blocks = region
        .as_ref()
        .map_or_else(|| vec![false; p.blocks.len()], |rg| rg.inside.clone());

    for (b, &in_l) in inside.iter().enumerate() {
        if !in_l || ahs_blocks[b] {
            continue;
        }
        for inst in &p.blocks[b].insts {
            let name = inst.machine.name().unwrap_or("");
            if name.starts_with("ds_wrxchg") {
                has_ds_wrxchg = true;
            }
            if name == "s_and_b32" || name == "v_and_b32" {
                if let Some(lit) = first_src_literal(&inst.fields)
                    && (lit & 0x00FF_FFFF) == 0
                    && lit != 0
                {
                    if lit != 0xFF00_0000 || inst_mask.is_none() {
                        inst_mask = Some(lit >> 24);
                    }
                }
            }
            if name == "v_cmpx_ne_u32" && has_src_i32(&inst.fields, 7) {
                has_skip_proc = true;
            }
            if name == "v_mul_i32_i24" {
                if has_src_i32(&inst.fields, 1) {
                    has_cull_back = true;
                } else if has_src_i32(&inst.fields, -1) {
                    has_cull_front = true;
                }
            }
            if name == "v_cmp_le_f32" {
                for op in inst_src_ops(&inst.fields) {
                    if let Some(bits) = op_f32_bits(op) {
                        tmin_bits = Some(bits);
                    }
                }
            }
            if name == "v_lshrrev_b32" || name == "s_lshr_b32" {
                // Shift form of instance mask (e.g. `md.x >> 30` -> mask 0xC0).
                if let Some(shift) = inst_src_ops(&inst.fields)
                    .iter()
                    .find_map(op_i32_const)
                    && (24..=31).contains(&shift)
                    && inst_mask.is_none()
                {
                    let mask = (0xFFu32 << (shift - 24)) & 0xFF;
                    if mask != 0 {
                        inst_mask = Some(mask);
                    }
                }
            }
            // Detect first-hit (ACCEPT_FIRST_HIT_AND_END_SEARCH = 0x04):
            // In XDXR ShortStack/HT triangle-hit block (contains `v_rcp_f32`), a
            // first-hit ray writes `0` (BREAK) to `loopCond` (`v_cndmask_b32 _, 0, 3`
            // or `v_cndmask_b32 _, 3, 0` inside the same block as `v_rcp_f32`).
            if name == "v_cndmask_b32"
                && has_src_i32(&inst.fields, 0)
                && has_src_i32(&inst.fields, 3)
            {
                let blk_has_rcp = p.blocks[b]
                    .insts
                    .iter()
                    .any(|bi| bi.machine.name() == Some("v_rcp_f32"));
                if blk_has_rcp {
                    has_accept_first_hit = true;
                }
            }
        }
    }
    if !has_ds_wrxchg {
        return Err("missing ds_wrxchg stack pop");
    }

    let Some((_is64, tlas_seeds, extent_v, raw_o, raw_d)) = bvh_site_operands(p, first_bvh) else {
        return Err("cannot decode bvh site operands");
    };
    let Some((tlas_load, tlas_first)) =
        trace_tlas_load(p, defs, &inside, header, preheader, &tlas_seeds)
    else {
        return Err("cannot trace TLAS descriptor load");
    };
    let Some(tmax) = value_from_preheader(p, defs, &inside, header, preheader, extent_v) else {
        return Err("cannot resolve tmax from preheader");
    };
    let origin = [
        value_from_preheader(p, defs, &inside, header, preheader, raw_o[0]),
        value_from_preheader(p, defs, &inside, header, preheader, raw_o[1]),
        value_from_preheader(p, defs, &inside, header, preheader, raw_o[2]),
    ];
    let dir = [
        value_from_preheader(p, defs, &inside, header, preheader, raw_d[0]),
        value_from_preheader(p, defs, &inside, header, preheader, raw_d[1]),
        value_from_preheader(p, defs, &inside, header, preheader, raw_d[2]),
    ];
    let (Some(ox), Some(oy), Some(oz)) = (origin[0], origin[1], origin[2]) else {
        return Err("cannot resolve ray origin from preheader");
    };
    let (Some(dx), Some(dy), Some(dz)) = (dir[0], dir[1], dir[2]) else {
        return Err("cannot resolve ray dir from preheader");
    };

    let mut roots = tlas_roots.to_vec();
    if !roots.contains(&tlas_load) {
        roots.push(tlas_load);
    }
    let ahs_match = match &region {
        Some(rg) => {
            let cx = ahs::Cx {
                p,
                defs,
                header,
                inside: &inside,
                bvh_sites,
                tlas_roots: &roots,
            };
            Some(ahs::match_ahs(&cx, rg, idom)?)
        }
        None => None,
    };

    let extent_reg = match defs.get(&extent_v) {
        Some(&Def::Phi(b, pi)) if b == header => Some(p.blocks[b].phis[pi].reg),
        _ => None,
    };
    let ray_vec_regs: [(Option<Reg>, Value); 6] = [
        (defs.get(&raw_o[0]).and_then(|d| match *d { Def::Phi(b, pi) if b == header => Some(p.blocks[b].phis[pi].reg), _ => None }), ox),
        (defs.get(&raw_o[1]).and_then(|d| match *d { Def::Phi(b, pi) if b == header => Some(p.blocks[b].phis[pi].reg), _ => None }), oy),
        (defs.get(&raw_o[2]).and_then(|d| match *d { Def::Phi(b, pi) if b == header => Some(p.blocks[b].phis[pi].reg), _ => None }), oz),
        (defs.get(&raw_d[0]).and_then(|d| match *d { Def::Phi(b, pi) if b == header => Some(p.blocks[b].phis[pi].reg), _ => None }), dx),
        (defs.get(&raw_d[1]).and_then(|d| match *d { Def::Phi(b, pi) if b == header => Some(p.blocks[b].phis[pi].reg), _ => None }), dy),
        (defs.get(&raw_d[2]).and_then(|d| match *d { Def::Phi(b, pi) if b == header => Some(p.blocks[b].phis[pi].reg), _ => None }), dz),
    ];

    // Check if an interior value `v` is strictly loop-invariant (never modified by
    // any instruction inside `inside`; every path through interior phis returns
    // to the same single preheader value `orig`).
    let loop_invariant_origin = |v: Value| -> Option<Value> {
        let mut seen = HashSet::new();
        let mut stack = vec![v];
        let mut origin: Option<Value> = None;
        while let Some(cur) = stack.pop() {
            if !seen.insert(cur) {
                continue;
            }
            match defs.get(&cur) {
                Some(&Def::Phi(b, pi)) if inside[b] => {
                    for &a in &p.blocks[b].phis[pi].args {
                        stack.push(a);
                    }
                }
                Some(&Def::Inst(b, _)) if inside[b] => return None,
                _ => {
                    if let Some(prev) = origin {
                        if prev != cur {
                            return None;
                        }
                    } else {
                        origin = Some(cur);
                    }
                }
            }
        }
        origin
    };

    // Compute exact liveness of values outside ALL planned loops via backward
    // worklist from real source operands (ignoring implicit old-dst reads, dead
    // phis, and false liveness into subsequent lowered traces' header phis).
    let mut live_outside: HashSet<Value> = HashSet::new();
    let mut live_work: VecDeque<Value> = VecDeque::new();
    for (b, blk) in p.blocks.iter().enumerate() {
        if inside[b] || all_excluded[b] {
            continue;
        }
        for inst in &blk.insts {
            for &(reg, rv) in &inst.reads {
                if !matches!(reg, Reg::S(126 | 127) | Reg::Scc)
                    && is_real_src_read(inst, reg)
                    && live_outside.insert(rv)
                {
                    live_work.push_back(rv);
                }
            }
        }
    }
    while let Some(v) = live_work.pop_front() {
        if let Some(&Def::Phi(b, pi)) = defs.get(&v)
            && !inside[b]
            && !all_excluded[b]
        {
            for &a in &p.blocks[b].phis[pi].args {
                if live_outside.insert(a) {
                    live_work.push_back(a);
                }
            }
        }
    }

    // Whether `v` is defined only by walker code of an any-hit plan (never by the
    // any-hit itself).
    let walker_only = |v: Value| -> bool {
        let Some(am) = &ahs_match else { return false };
        let mut seen = HashSet::new();
        let mut work = vec![v];
        while let Some(x) = work.pop() {
            if !seen.insert(x) {
                continue;
            }
            match defs.get(&x) {
                Some(&Def::Phi(b, pi)) if inside[b] => {
                    if am.ahs.inside[b] {
                        return false;
                    }
                    work.extend(p.blocks[b].phis[pi].args.iter().copied());
                }
                Some(&Def::Inst(b, _)) if inside[b] => {
                    if am.ahs.inside[b] {
                        return false;
                    }
                }
                _ => {}
            }
        }
        true
    };

    // Classify every live value crossing out of `inside` (both exit phis AND
    // direct post-loop reads of interior values when `exit` has a single pred!).
    let mut outs: Vec<(Value, LiveOut)> = Vec::new();
    let mut classified: HashSet<Value> = HashSet::new();
    let mut classify_out = |target_v: Value, inside_v: Value, reg: Option<Reg>| -> Result<(), &'static str> {
        if !classified.insert(target_v) {
            return Ok(());
        }
        // 1. Strictly loop-invariant values ALWAYS pass through unchanged!
        if let Some(orig) = loop_invariant_origin(inside_v) {
            outs.push((target_v, LiveOut::Unchanged(orig)));
            return Ok(());
        }
        // 2. Dead outside `inside` (only dead phis or implicit old-dst reads).
        if !live_outside.contains(&target_v) || only_dst_fallback(p, &inside, target_v) {
            outs.push((target_v, LiveOut::Const(0)));
            return Ok(());
        }
        // 3. Committed ray extent (`CommittedT`).
        if reg.is_some() && reg == extent_reg {
            outs.push((target_v, LiveOut::CommittedT));
            return Ok(());
        }
        // 3b. Any-hit side state and the committed registers of its commit group.
        if let (Some(am), Some(r)) = (&ahs_match, reg) {
            if let Some(&h) = am.side_regs.get(&r) {
                outs.push((target_v, LiveOut::Side(h)));
                return Ok(());
            }
            if let Some(&k) = am.committed.get(&r) {
                outs.push((target_v, k));
                return Ok(());
            }
            if am.scratch_regs.contains(&r) {
                outs.push((target_v, LiveOut::Const(0)));
                return Ok(());
            }
            // Walker scratch (metadata, pending pointers, packed state): XDXR reads
            // the result of a trace only through its committed state, which the
            // commit group names; anything else live after the loop is an
            // exec-masked join's old value.
            if !am.committed.contains_key(&r) && walker_only(inside_v) {
                if std::env::var_os("VICTORY_RQ_DEBUG").is_some() {
                    eprintln!("RQDEBUG walker scratch live-out {r:?} -> 0");
                }
                outs.push((target_v, LiveOut::Const(0)));
                return Ok(());
            }
        }
        // 4. Iteration-limit counter or scalar limit-hit flag -> constant 0.
        if is_iter_counter(p, defs, &inside, inside_v)
            || is_iter_limit_flag(p, defs, &inside, inside_v)
            || only_tested_iter_limit(p, &inside, target_v)
        {
            outs.push((target_v, LiveOut::Const(0)));
            return Ok(());
        }
        // 5. Committed leaf pointer tested only for hit/status (`!= 0` / `leaf & 4`).
        if only_tested_status(p, &inside, target_v) {
            outs.push((target_v, LiveOut::LeafNodePtrNonZero));
            return Ok(());
        }
        // 6. World-space ray origin/dir VGPRs restored on BACK_TO_TLAS (miss path).
        if let Some(r) = reg
            && let Some(&(_, orig_v)) = ray_vec_regs.iter().find(|&&(rr, _)| rr == Some(r))
        {
            outs.push((target_v, LiveOut::Unchanged(orig_v)));
            return Ok(());
        }
        if std::env::var_os("VICTORY_RQ_DEBUG").is_some() {
            let d = match defs.get(&inside_v) {
                Some(&Def::Inst(b, i)) => format!("inst b{b} @{:#x} {}", p.blocks[b].insts[i].machine.offset, p.blocks[b].insts[i].machine.name().unwrap_or("")),
                Some(&Def::Phi(b, i)) => format!("phi b{b} {:?}", p.blocks[b].phis[i].reg),
                None => "none".into(),
            };
            eprintln!("RQDEBUG unclassified hdr={header} target={target_v:?} inside={inside_v:?} reg={reg:?} def={d}");
        }
        Err("unclassified exit live-out")
    };

    for phi in &p.blocks[exit].phis {
        if matches!(phi.reg, Reg::S(c) if c == 126 || c == 127) {
            continue;
        }
        let is_read = p.blocks.iter().enumerate().any(|(b, blk)| {
            !inside[b]
                && (blk
                    .insts
                    .iter()
                    .any(|i| i.reads.iter().any(|&(_, v)| v == phi.value))
                    || blk.phis.iter().any(|ph| ph.args.contains(&phi.value)))
        });
        if !is_read {
            continue;
        }
        let inside_arg = p.blocks[exit]
            .preds
            .iter()
            .enumerate()
            .find_map(|(idx, &pred)| inside[pred].then_some(phi.args[idx]));
        let Some(arg) = inside_arg else {
            return Err("exit phi missing loop arg");
        };
        classify_out(phi.value, arg, Some(phi.reg))?;
    }

    // Direct post-loop uses of interior values (single-pred exit without a phi).
    for (b, blk) in p.blocks.iter().enumerate() {
        if inside[b] {
            continue;
        }
        for inst in &blk.insts {
            for &(reg, r) in &inst.reads {
                if matches!(reg, Reg::S(126 | 127) | Reg::Scc) {
                    continue;
                }
                match defs.get(&r) {
                    Some(&Def::Inst(db, _)) | Some(&Def::Phi(db, _)) if inside[db] => {
                        classify_out(r, r, Some(reg))?;
                    }
                    _ => {}
                }
            }
        }
        for phi in &blk.phis {
            if b == exit || matches!(phi.reg, Reg::S(126 | 127) | Reg::Scc) {
                continue;
            }
            for &r in &phi.args {
                match defs.get(&r) {
                    Some(&Def::Inst(db, _)) | Some(&Def::Phi(db, _)) if inside[db] => {
                        classify_out(r, r, Some(phi.reg))?;
                    }
                    _ => {}
                }
            }
        }
    }

    let mut skip_root_branch = None;
    let mut skip_insts = Vec::new();
    if p.blocks[preheader].preds.len() == 1 {
        let pblock = p.blocks[preheader].preds[0];
        if let crate::ir::Exit::Branch { taken, not_taken } = p.blocks[pblock].exit {
            let skip_blk = if not_taken == preheader {
                Some(taken)
            } else if taken == preheader {
                Some(not_taken)
            } else {
                None
            };
            if let Some(sb) = skip_blk
                && p.blocks[sb].preds == [pblock]
                && p.blocks[sb].exit == crate::ir::Exit::Jump(exit)
            {
                let mut found_root_load = None;
                for (ii, inst) in p.blocks[pblock].insts.iter().enumerate() {
                    if inst.machine.name() == Some("s_load_dword") && ii > 0 {
                        let prev = &p.blocks[pblock].insts[ii - 1];
                        if prev.machine.name() == Some("s_or_b32")
                            && has_src_i32(&prev.fields, 48)
                        {
                            found_root_load = Some((pblock, ii));
                            break;
                        }
                    }
                }
                if let Some(load_site) = found_root_load {
                    skip_root_branch = Some((pblock, preheader));
                    skip_insts.push(load_site);
                    inside[sb] = true;
                }
            }
        }
    }

    // Committed node-field loads after the loop (outside every planned loop).
    let outside: Vec<bool> = (0..p.blocks.len())
        .map(|b| !inside[b] && !all_excluded[b])
        .collect();
    let ptr_vals: HashSet<Value> = outs
        .iter()
        .filter(|o| matches!(o.1, LiveOut::LeafNodePtrNonZero | LiveOut::InstanceNodePtrNonZero))
        .map(|o| o.0)
        .collect();
    let (mut replace, post_skip) =
        ahs::committed_loads(p, defs, &roots, &outside, &inside, &ptr_vals)?;
    skip_insts.extend(post_skip);

    let mut ray_flags = 0x01u32;
    let mut tmin = Operand32::Const(tmin_bits.unwrap_or(0.0f32.to_bits()));
    let mut plan_ahs = None;
    if let Some(am) = ahs_match {
        // Non-opaque candidates run the title's any-hit.
        ray_flags = 0;
        if am.first_hit {
            ray_flags |= 0x04;
        }
        if let Some(v) = am.tmin {
            tmin = Operand32::Val(v);
        }
        replace.extend(am.replace);
        skip_insts.extend(am.skip);
        for (b, &a) in am.ahs.inside.iter().enumerate() {
            if a {
                inside[b] = false;
            }
        }
        plan_ahs = Some(am.ahs);
    }
    if has_accept_first_hit {
        ray_flags |= 0x04;
    }
    if has_cull_back && !has_cull_front {
        ray_flags |= 0x10;
    } else if has_cull_front && !has_cull_back {
        ray_flags |= 0x20;
    }
    if has_skip_proc {
        ray_flags |= 0x200;
    }

    Ok(TracePlan {
        header,
        preheader,
        exit,
        inside,
        tlas: TlasSource::Heap {
            load: tlas_load,
            first: tlas_first,
        },
        ray: RayIn {
            origin: [ox, oy, oz],
            dir: [dx, dy, dz],
            tmin,
            tmax,
        },
        flags: Operand32::Const(ray_flags),
        mask: Operand32::Const(inst_mask.unwrap_or(0xFF)),
        const_flags: ray_flags,
        outs,
        ahs: plan_ahs,
        replace,
        skip_root_branch,
        skip_insts,
        rq_slot: 0,
    })
}

/// Gives traces whose post-loop loads overlap one `RayQuery` object (`rq_slot`).
fn share_ray_queries(plans: &mut [TracePlan]) {
    let n = plans.len();
    let mut slot: Vec<usize> = (0..n).collect();
    fn root(slot: &mut [usize], mut i: usize) -> usize {
        while slot[i] != i {
            slot[i] = slot[slot[i]];
            i = slot[i];
        }
        i
    }
    let mut owner: HashMap<Site, usize> = HashMap::new();
    for i in 0..n {
        let sites: Vec<Site> = plans[i]
            .replace
            .iter()
            .filter(|r| matches!(r.1, Query::CommI32(_) | Query::CommF32(_) | Query::CommMatrix(_) | Query::Shl8(_)))
            .map(|r| r.0)
            .collect();
        for site in sites {
            if let Some(&j) = owner.get(&site) {
                let (a, b) = (root(&mut slot, i), root(&mut slot, j));
                slot[a.max(b)] = a.min(b);
            } else {
                owner.insert(site, i);
            }
        }
    }
    for i in 0..n {
        let r = root(&mut slot, i);
        plans[i].rq_slot = r;
    }
    for i in 0..n {
        let r = plans[i].rq_slot;
        if (0..n).any(|j| j != i && plans[j].rq_slot == r) {
            // One object for several traces: their own flags go to each trace.
            plans[i].const_flags = 0;
        }
    }
}

/// Legacy single-plan wrapper.
pub fn plan(p: &Program, st: &Structured, res: &Resources) -> Option<TracePlan> {
    plan_all(p, st, res).into_iter().next()
}

/// Summary of one dumped BVH ray-traversal shader (`VICTORY_DUMP_BVH_SHADERS`).
#[derive(Debug, Clone)]
pub struct BvhDumpSummary {
    pub stage: HwStage,
    pub wave64: bool,
    pub vgprs: u16,
    pub inst_count: usize,
    pub bvh_op_count: usize,
    pub has_ds_wrxchg: bool,
}

/// Inspects an Xbox DXBC shader `container`. If it contains any
/// `image_bvh*_intersect_ray` instruction, writes `<hash>.bin` (raw container)
/// and `<hash>.gfx10.txt` (stage metadata + full GFX10 sp3 listing) into `dir`
/// and returns a summary.
pub fn dump_if_bvh(container: &[u8], hash: &str, dir: &Path) -> Option<BvhDumpSummary> {
    let parsed = Container::parse(container).ok()?;
    let dxil = parsed.part(FourCC(*b"DXIL"))?;
    let native = native_programs(dxil.data).ok()?.into_iter().find(|p| {
        matches!(
            p.stage,
            HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms | HwStage::Gs
        )
    })?;
    let insts = crate::gfx10::decode(&native.code).ok()?;
    let mut bvh_op_count = 0usize;
    let mut has_ds_wrxchg = false;
    for inst in &insts {
        if let Some(name) = inst.name() {
            if name.starts_with("image_bvh") {
                bvh_op_count += 1;
            } else if name.starts_with("ds_wrxchg") {
                has_ds_wrxchg = true;
            }
        }
    }
    if bvh_op_count == 0 {
        return None;
    }

    let _ = std::fs::create_dir_all(dir);
    let bin_path = dir.join(format!("{hash}.bin"));
    if !bin_path.exists() {
        let _ = std::fs::write(&bin_path, container);
    }
    let txt_path = dir.join(format!("{hash}.gfx10.txt"));
    if !txt_path.exists() {
        let mut out = String::with_capacity(insts.len() * 48);
        let _ = writeln!(
            out,
            "; hash={hash} stage={:?} wave64={} vgprs={} insts={} bvh_ops={} ds_wrxchg={}",
            native.stage,
            native.wave64,
            native.vgprs,
            insts.len(),
            bvh_op_count,
            has_ds_wrxchg
        );
        let _ = writeln!(out, "; layout={:?}", native.layout);
        let _ = writeln!(out, "; used={:?}", native.used);
        let _ = writeln!(out, "; io={:?}", native.io);
        for inst in &insts {
            let _ = writeln!(out, "{:06x}: {}", inst.offset, inst.text(native.wave64));
        }
        let _ = std::fs::write(&txt_path, out);
    }

    Some(BvhDumpSummary {
        stage: native.stage,
        wave64: native.wave64,
        vgprs: native.vgprs,
        inst_count: insts.len(),
        bvh_op_count,
        has_ds_wrxchg,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_native_scopes_thread_local_flag() {
        assert!(!native());
        let inside = with_native(|| {
            assert!(native());
            with_native(|| native())
        });
        assert!(inside);
        assert!(!native());
    }

    #[test]
    #[ignore]
    fn plan_and_validate_dumped_bvh_shaders() {
        let Some(dir) = std::env::var_os("VICTORY_BVH_SHADER_DUMP_DIR") else {
            eprintln!("skipping: set VICTORY_BVH_SHADER_DUMP_DIR to a dumped BVH shader folder");
            return;
        };
        let dir = Path::new(&dir);
        let mut matched = 0usize;
        let mut total = 0usize;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("bin") {
                continue;
            }
            total += 1;
            let bytes = std::fs::read(&path).unwrap();
            let c = Container::parse(&bytes).unwrap();
            let dxil = c.part(FourCC(*b"DXIL")).unwrap();
            let mut native = native_programs(dxil.data).unwrap().into_iter().next().unwrap();
            // As the native translation does (`emit::translate_plain`).
            let split = split_inline_any_hits(&mut native);
            let p = crate::spill::build(&native).unwrap();
            let st = crate::structure::structure(&p).unwrap();
            let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
            let name = path.file_stem().unwrap().to_string_lossy();
            if split > 0 {
                println!("SPLIT {name}: {split} inline any-hit(s) given an execz branch");
            }
            match plan_all_why(&p, &st, &res) {
                Ok(plans) if !plans.is_empty() => {
                    let plan = &plans[0];
                    matched += 1;
                    println!(
                        "MATCH {name}: plans={} pre={} hdr={} exit={} flags={:?} mask={:?} tlas={:?} outs={:?} skip_root={:?}",
                        plans.len(), plan.preheader, plan.header, plan.exit, plan.flags, plan.mask, plan.tlas, plan.outs, plan.skip_root_branch
                    );
                    let sw = crate::emit::translate(&bytes).expect("software translate");
                    let mut rq = match with_native(|| crate::emit::translate(&bytes)) {
                        Ok(rq) => rq,
                        Err(e) => panic!("native rayquery translate of {name} failed: {e}"),
                    };
                    println!(
                        "  DXIL size: sw={} bytes -> rq={} bytes ({:.1}x smaller!)",
                        sw.dxil.len(),
                        rq.dxil.len(),
                        sw.dxil.len() as f64 / rq.dxil.len().max(1) as f64
                    );
                    if let Some(vpath) = crate::emit::validator::Validator::default_path() {
                        let mut v = crate::emit::validator::Validator::load(Some(&vpath)).unwrap();
                        v.validate(&mut rq.dxil)
                            .unwrap_or_else(|e| panic!("dxil.dll rejected {name}: {e}"));
                        println!("  dxil.dll VALIDATED OK!");
                    }
                }
                Ok(_) => println!("SKIP  {name}: empty"),
                Err(why) => println!("SKIP  {name}: blocks={} bvh={} why={why}", p.blocks.len(), res.bvh.len()),
            }
        }
        println!("Matched {matched}/{total} dumped BVH shaders");
    }
}
