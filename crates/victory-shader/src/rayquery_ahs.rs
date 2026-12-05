//! Tier B: inlined any-hit (`XboxRayQuery<…, InlineAHSLambda>`) extraction,
//! node-field provenance and DXR candidate bindings for [`super::TracePlan`].
//!
//! XDXR compiles `if (disableAHS | isOpaque) CommitHit(); else lambda.InlineAHS(rqp);`
//! to `v_cmpx_ne_u32 exec, 1, v_and_or_b32(md.x, 1, UBFE(state, 4, 2))` followed by
//! `s_cbranch_execz <merge>`: the fall-through is the any-hit's entry, the execz
//! target its exit. The any-hit ends in a commit group, `v_cmp_eq_u32 c, -1, ACC`
//! plus `v_cndmask_b32 new, OLD, PEND, c` per committed register.
//!
//! The any-hit blocks are kept (lowered by `Lower` inside the DXIL candidate
//! loop); the walker around them is dropped. Every walker value the any-hit
//! reads is bound to DXR candidate state ([`Bind`]), every node-field load
//! (instance/leaf metadata) is replaced by a `Candidate*` (inside) or
//! `Committed*` (after the loop) query ([`Query`]).

use std::collections::{HashMap, HashSet};

use super::{
    Ahs, Bind, Def, LiveOut, Query, dominates, has_src_i32, inst_src_ops, is_real_src_read, op_i32_const,
};
use crate::gfx10::{Fields, Operand};
use crate::ir::{Inst, Program, Reg, Value};
use crate::resource::Site;

const CAND_INSTANCE_INDEX: u32 = 201;
const CAND_INSTANCE_ID: u32 = 202;
const CAND_GEOMETRY_INDEX: u32 = 203;
const CAND_PRIMITIVE_INDEX: u32 = 204;
const COMM_INSTANCE_INDEX: u32 = 207;
const COMM_INSTANCE_ID: u32 = 208;
const COMM_GEOMETRY_INDEX: u32 = 209;
const COMM_PRIMITIVE_INDEX: u32 = 210;
const CAND_CONTRIBUTION: u32 = 214;
const COMM_CONTRIBUTION: u32 = 215;

/// The any-hit region of one walker loop.
#[derive(Debug, Clone)]
pub(super) struct Region {
    pub split: usize,
    pub entry: usize,
    pub exit: usize,
    pub inside: Vec<bool>,
}

/// Everything Tier B adds to a [`super::TracePlan`].
#[derive(Debug, Clone)]
pub(super) struct AhsMatch {
    pub ahs: Ahs,
    pub replace: Vec<(Site, Query)>,
    pub skip: Vec<Site>,
    pub tmin: Option<Value>,
    pub first_hit: bool,
    /// Register of a committed value (`OLD` of a commit pair) -> exit classification.
    pub committed: HashMap<Reg, LiveOut>,
    /// Register of a side-state header phi -> that phi.
    pub side_regs: HashMap<Reg, Value>,
    /// Registers of walker scratch the any-hit reads (packed `RayState`): no lane
    /// reads them after the trace, whatever exec-masked joins suggest.
    pub scratch_regs: HashSet<Reg>,
}

fn op_value(inst: &Inst, op: &Operand) -> Option<Value> {
    match *op {
        Operand::Vector { reg, .. } => inst.read(Reg::V(reg)),
        Operand::Scalar { code, .. } if !(126..crate::ir::PARKED).contains(&code) => {
            inst.read(Reg::S(code))
        }
        _ => None,
    }
}

fn dbg(f: impl FnOnce() -> String) {
    if std::env::var_os("VICTORY_RQ_DEBUG").is_some() {
        eprintln!("RQDEBUG {}", f());
    }
}

fn name(inst: &Inst) -> &'static str {
    inst.machine.name().unwrap_or("")
}

fn def_inst<'a>(p: &'a Program, defs: &HashMap<Value, Def>, v: Value) -> Option<(usize, usize, &'a Inst)> {
    match defs.get(&v) {
        Some(&Def::Inst(b, i)) => Some((b, i, &p.blocks[b].insts[i])),
        _ => None,
    }
}

/// Write index of `v` among its defining instruction's writes.
fn write_index(inst: &Inst, v: Value) -> Option<usize> {
    inst.writes.iter().position(|w| w.1 == v)
}

fn forbidden_in_ahs(n: &str) -> bool {
    n.starts_with("buffer_store")
        || n.starts_with("global_store")
        || n.starts_with("flat_store")
        || n.starts_with("image_store")
        || n.starts_with("tbuffer_store")
        || n.contains("atomic")
        || n.starts_with("exp")
        || n.starts_with("ds_")
        || n.starts_with("s_barrier")
        || n.starts_with("s_sendmsg")
        || n.starts_with("image_bvh")
}

/// Finds the any-hit split of the walker loop `ls`. `Ok(None)`: an opaque walker.
/// `Err`: an any-hit form Tier B does not lower (exec-masked inline, several).
pub(super) fn region(
    p: &Program,
    defs: &HashMap<Value, Def>,
    idom: &[usize],
    ls: &[bool],
) -> Result<Option<Region>, &'static str> {
    let mut found: Option<(usize, usize)> = None;
    for (b, &in_l) in ls.iter().enumerate() {
        if !in_l {
            continue;
        }
        for (ii, inst) in p.blocks[b].insts.iter().enumerate() {
            if name(inst) != "v_cmpx_ne_u32" || !has_src_i32(&inst.fields, 1) {
                continue;
            }
            let Fields::Valu(v) = &inst.fields else { continue };
            let is_split = v.src.iter().filter_map(|op| op_value(inst, op)).any(|x| {
                def_inst(p, defs, x).is_some_and(|(_, _, d)| {
                    name(d) == "v_and_or_b32" && has_src_i32(&d.fields, 1)
                })
            });
            if !is_split {
                continue;
            }
            if found.is_some() {
                return Err("several any-hit splits in one walker loop");
            }
            found = Some((b, ii));
        }
    }
    let Some((split, ii)) = found else {
        return Ok(None);
    };
    let blk = &p.blocks[split];
    let rest_ok = blk.insts[ii + 1..].iter().all(|i| {
        let n = name(i);
        n == "s_cbranch_execz" || n == "s_nop" || n == "v_nop" || n == "s_waitcnt"
    });
    let crate::ir::Exit::Branch { taken, not_taken } = blk.exit else {
        return Err("inline (exec-masked) any-hit");
    };
    if !rest_ok || !blk.insts.last().is_some_and(|i| name(i) == "s_cbranch_execz") {
        return Err("inline (exec-masked) any-hit");
    }
    let (entry, exit) = (not_taken, taken);
    if !ls[entry] || !ls[exit] {
        return Err("any-hit leaves the walker loop");
    }
    let mut inside = vec![false; p.blocks.len()];
    for b in 0..p.blocks.len() {
        if ls[b] && b != exit && dominates(idom, b, entry) {
            inside[b] = true;
        }
    }
    for (b, &a) in inside.iter().enumerate() {
        if !a {
            continue;
        }
        for s in p.blocks[b].exit.successors() {
            if !inside[s] && s != exit {
                return Err("any-hit region has a second exit");
            }
        }
        for i in &p.blocks[b].insts {
            if forbidden_in_ahs(name(i)) {
                return Err("any-hit with a store, atomic, LDS or export");
            }
        }
    }
    Ok(Some(Region { split, entry, exit, inside }))
}

/// A node address: `TLAS + (ptr>>3)*64 + k` (instance) or `BLAS + (ptr>>3)*64 + k` (leaf).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Lin {
    tlas: u8,
    blas: u8,
    /// 1: `ptr >> 3`; 2: `(ptr >> 3) << 6`.
    node: u8,
    /// The `52 + 4·(kind < 2 ? kind : 0)` primitive-index offset.
    prim: bool,
    ptr: Option<Value>,
    k: u32,
}

fn sum(a: Lin, b: Lin) -> Option<Lin> {
    if a.node != 0 && b.node != 0 {
        return None;
    }
    Some(Lin {
        tlas: a.tlas + b.tlas,
        blas: a.blas + b.blas,
        node: a.node.max(b.node),
        prim: a.prim || b.prim,
        ptr: a.ptr.or(b.ptr),
        k: a.k.wrapping_add(b.k),
    })
}

struct Prov<'a> {
    p: &'a Program,
    defs: &'a HashMap<Value, Def>,
    /// Every trace's TLAS descriptor load (joins after several traces mix them).
    tlas_roots: &'a [Site],
    memo: HashMap<Value, Option<Lin>>,
    /// Values whose address is being evaluated (a phi's cycle back to itself).
    visiting: HashSet<Value>,
    /// After the loop: the replaced loop's blocks, whose values reach a join only
    /// as the old value of an exec-masked write.
    dropped: Option<&'a [bool]>,
}

impl Prov<'_> {
    fn konst(k: u32) -> Lin {
        Lin { k, ..Lin::default() }
    }

    fn operand(&mut self, inst: &Inst, op: &Operand, depth: u32) -> Option<Lin> {
        if let Some(c) = op_i32_const(op) {
            return Some(Self::konst(c as u32));
        }
        let v = op_value(inst, op)?;
        self.addr(v, depth + 1)
    }

    /// Whether `v` is `kind = ptr & 7`; returns the pointer.
    fn kind_of(&self, v: Value) -> Option<Value> {
        let (_, _, d) = def_inst(self.p, self.defs, v)?;
        if name(d) != "v_and_b32" || !has_src_i32(&d.fields, 7) {
            return None;
        }
        let Fields::Valu(va) = &d.fields else { return None };
        va.src.iter().find_map(|op| op_value(d, op))
    }

    fn addr(&mut self, v: Value, depth: u32) -> Option<Lin> {
        if depth > 24 {
            return None;
        }
        if let Some(r) = self.memo.get(&v) {
            return *r;
        }
        if !self.visiting.insert(v) {
            return None;
        }
        let r = self.addr_uncached(v, depth);
        self.visiting.remove(&v);
        self.memo.insert(v, r);
        r
    }

    fn addr_uncached(&mut self, v: Value, depth: u32) -> Option<Lin> {
        if let Some(&Def::Phi(pb, pi)) = self.defs.get(&v) {
            // A join of one base (the TLAS kept across an outer loop).
            let args = self.p.blocks[pb].phis[pi].args.clone();
            let mut out: Option<Lin> = None;
            for a in args {
                if a == v || self.visiting.contains(&a) {
                    continue;
                }
                if let Some(dropped) = self.dropped
                    && let Some(&Def::Inst(db, _)) | Some(&Def::Phi(db, _)) = self.defs.get(&a)
                    && dropped[db]
                {
                    continue;
                }
                let l = self.addr(a, depth + 1)?;
                if out.is_some_and(|o| o != l) {
                    return None;
                }
                out = Some(l);
            }
            return out.filter(|l| l.node == 0 && !l.prim && l.ptr.is_none());
        }
        let (b, i, inst) = def_inst(self.p, self.defs, v)?;
        let n = name(inst);
        if self.tlas_roots.contains(&(b, i)) || self.same_descriptor_load(inst) {
            return Some(Lin { tlas: 1, ..Lin::default() });
        }
        let srcs: Vec<Operand> = inst_src_ops(&inst.fields).to_vec();
        let lo_write = write_index(inst, v) == Some(0);
        match n {
            "v_mov_b32" | "s_mov_b32" | "v_readfirstlane_b32" => self.operand(inst, srcs.first()?, depth),
            "s_and_b32" | "v_and_b32" => {
                // Masking the TLAS descriptor's base (`& 0xffffff00`, `& 0xff`, `& 0xffff`).
                let mut out = None;
                for op in &srcs {
                    if op_i32_const(op).is_some() {
                        continue;
                    }
                    let l = self.operand(inst, op, depth)?;
                    if l.tlas == 1 && l.node == 0 && l.blas == 0 {
                        out = Some(l);
                    }
                }
                out
            }
            "s_lshr_b64" | "s_lshl_b64" | "v_lshlrev_b64" | "v_lshrrev_b64" | "s_lshr_b32"
            | "v_lshrrev_b32" | "s_lshl_b32" | "v_lshlrev_b32" => {
                let rev = n.starts_with("v_");
                let (amt_op, val_op) = if rev { (srcs.first()?, srcs.get(1)?) } else { (srcs.get(1)?, srcs.first()?) };
                let amt = op_i32_const(amt_op)?;
                let right = n.contains("shr");
                let val = op_value(inst, val_op)?;
                if !lo_write {
                    return None;
                }
                // `ptr >> 3`
                if right && amt == 3 {
                    if let Some(l) = self.addr(val, depth + 1)
                        && l.tlas == 1
                        && l.node == 0
                    {
                        return Some(l);
                    }
                    return Some(Lin { node: 1, ptr: Some(val), ..Lin::default() });
                }
                let inner = self.addr(val, depth + 1);
                if let Some(l) = inner {
                    if !right && amt == 6 && l.node == 1 && l.tlas == 0 && l.blas == 0 && l.k == 0 {
                        return Some(Lin { node: 2, ..l });
                    }
                    if l.tlas == 1 && l.node == 0 && l.blas == 0 {
                        // TLAS base re-scaled (`>> 8`, `<< 8`, `<< 5`).
                        return Some(l);
                    }
                }
                // BLAS base: `load(Inst+60) << 8`.
                if !right && amt == 8 && self.is_blas_load(val) {
                    return Some(Lin { blas: 1, ..Lin::default() });
                }
                None
            }
            "v_or_b32" | "s_or_b32" | "v_add_co_u32" | "s_add_u32" | "v_add_nc_u32" | "s_add_i32"
            | "v_add_u32" | "v_add_co_ci_u32" | "s_addc_u32" => {
                if !lo_write || n.contains("_ci_") || n == "s_addc_u32" {
                    return None;
                }
                let a = self.operand(inst, srcs.first()?, depth)?;
                let c = self.operand(inst, srcs.get(1)?, depth)?;
                sum(a, c)
            }
            "v_lshl_add_u32" => {
                // `kind << 2 + 52`
                let k = op_value(inst, srcs.first()?)?;
                if op_i32_const(srcs.get(1)?) != Some(2) || op_i32_const(srcs.get(2)?) != Some(52) {
                    return None;
                }
                let ptr = self.kind_of(k)?;
                Some(Lin { prim: true, ptr: Some(ptr), ..Lin::default() })
            }
            "v_cndmask_b32" => {
                // `kind < 2 ? 52 + 4·kind : 52`
                let a = srcs.first()?;
                let c = srcs.get(1)?;
                if op_i32_const(a) == Some(52) {
                    let l = self.operand(inst, c, depth)?;
                    return l.prim.then_some(Lin { k: 0, ..l });
                }
                None
            }
            _ => None,
        }
    }

    /// Another scalar load of a TLAS descriptor (same table address and offset).
    fn same_descriptor_load(&self, inst: &Inst) -> bool {
        self.tlas_roots.iter().any(|&root| self.same_load_as(root, inst))
    }

    fn same_load_as(&self, root: Site, inst: &Inst) -> bool {
        let t = &self.p.blocks[root.0].insts[root.1];
        let (
            Fields::Smem { base: Operand::Scalar { code: b0, .. }, offset: o0, soffset: s0, .. },
            Fields::Smem { base: Operand::Scalar { code: b1, .. }, offset: o1, soffset: s1, .. },
        ) = (&t.fields, &inst.fields)
        else {
            return false;
        };
        name(inst) == name(t)
            && o0 == o1
            && s0 == s1
            && t.read(Reg::S(*b0)).is_some()
            && t.read(Reg::S(*b0)) == inst.read(Reg::S(*b1))
    }

    fn is_blas_load(&mut self, v: Value) -> bool {
        let Some((b, i, inst)) = def_inst(self.p, self.defs, v) else {
            return false;
        };
        matches!(self.load_field(b, i, inst), Some((Node::Inst, 60, _)))
            || name(inst) == "v_mov_b32"
                && inst_src_ops(&inst.fields)
                    .first()
                    .and_then(|op| op_value(inst, op))
                    .is_some_and(|x| self.is_blas_load(x))
    }

    /// `(node, k, ptr)` of a node-field load.
    fn load_field(&mut self, _b: usize, _i: usize, inst: &Inst) -> Option<(Node, u32, Option<Value>)> {
        let n = name(inst);
        let lin = match &inst.fields {
            Fields::Flat { addr: Some(Operand::Vector { reg, .. }), saddr, offset, .. }
                if n.starts_with("global_load") =>
            {
                let mut l = self.addr(inst.read(Reg::V(*reg))?, 0)?;
                if let Some(Operand::Scalar { code, .. }) = saddr
                    && *code != crate::gfx10::NULL
                {
                    let s = self.addr(inst.read(Reg::S(*code))?, 0)?;
                    l = sum(l, s)?;
                }
                Lin { k: l.k.wrapping_add(*offset as u32), ..l }
            }
            Fields::Smem { base: Operand::Scalar { code, .. }, offset, soffset, .. }
                if n.starts_with("s_load_dword") =>
            {
                let mut l = self.addr(inst.read(Reg::S(*code))?, 0)?;
                if let Operand::Scalar { code: so, .. } = soffset
                    && *so != crate::gfx10::NULL
                {
                    return None;
                }
                l.k = l.k.wrapping_add(*offset as u32);
                l
            }
            _ => return None,
        };
        if lin.node == 0 && !lin.prim && lin.blas == 1 && lin.tlas == 0 && lin.ptr.is_none() {
            return Some((Node::BlasHdr, lin.k, None));
        }
        if lin.node != 2 && !lin.prim {
            return None;
        }
        if lin.prim {
            return (lin.blas == 1 && lin.node == 2).then_some((Node::Leaf, u32::MAX, lin.ptr));
        }
        match (lin.tlas, lin.blas) {
            (1, 0) => Some((Node::Inst, lin.k, lin.ptr)),
            (0, 1) => Some((Node::Leaf, lin.k, lin.ptr)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Node {
    Inst,
    Leaf,
    /// The bottom level's header (`BLAS + k`, no node pointer): `+60` holds the
    /// leaf quantization (per-axis exponents, packed-rotation index).
    BlasHdr,
}

fn load_dwords(inst: &Inst) -> usize {
    inst.writes.len()
}

/// Every instruction in `blocks` reading `v`, with the read register.
fn readers<'a>(p: &'a Program, blocks: &[bool], v: Value) -> Vec<(usize, usize, &'a Inst, Reg)> {
    let mut out = Vec::new();
    for (b, blk) in p.blocks.iter().enumerate() {
        if !blocks[b] {
            continue;
        }
        for (i, inst) in blk.insts.iter().enumerate() {
            for &(r, x) in &inst.reads {
                if x == v && !matches!(r, Reg::S(126 | 127)) && is_real_src_read(inst, r) {
                    out.push((b, i, inst, r));
                    break;
                }
            }
        }
    }
    out
}

/// Whether the uses of a replaced field load only see the bits DXR provides
/// (plain copies are followed).
fn uses_ok(p: &Program, blocks: &[bool], v: Value, low_bits: u32, max_bit: u32) -> bool {
    let mut work = vec![v];
    let mut seen = HashSet::new();
    while let Some(x) = work.pop() {
        if !seen.insert(x) {
            continue;
        }
        for (_, _, inst, _) in readers(p, blocks, x) {
            if matches!(name(inst), "v_mov_b32" | "s_mov_b32" | "v_readfirstlane_b32") {
                work.extend(inst.writes.iter().map(|w| w.1));
                continue;
            }
            if !use_ok(inst, low_bits, max_bit) {
                dbg(|| format!("field use @{:#x} {} rejected", inst.machine.offset, name(inst)));
                return false;
            }
        }
    }
    true
}

fn use_ok(inst: &Inst, low_bits: u32, max_bit: u32) -> bool {
    let consts: Vec<i32> = inst_src_ops(&inst.fields).iter().filter_map(op_i32_const).collect();
    match name(inst) {
        "v_lshrrev_b32" | "s_lshr_b32" => {
            consts.first().is_some_and(|&s| (s as u32) >= low_bits && (s as u32) < max_bit)
        }
        "v_and_b32" | "s_and_b32" => consts
            .first()
            .is_some_and(|&m| low_bits == 0 && u64::from(m as u32) >> max_bit == 0),
        "v_bfe_u32" | "s_bfe_u32" => {
            consts.len() >= 2 && {
                let (o, w) = (consts[0] as u32, consts[1] as u32);
                o >= low_bits && o + w <= max_bit
            }
        }
        // Arithmetic on the field (XDXR masks the flag bits first).
        "v_add_nc_u32" | "v_add_u32" | "s_add_u32" | "s_add_i32" => low_bits == 0 || low_bits == 8,
        _ => low_bits == 0 && max_bit == 32,
    }
}

/// Classifies node-field loads in `blocks` whose pointer satisfies `ptr_ok`.
#[allow(clippy::type_complexity)]
fn classify_loads(
    prov: &mut Prov<'_>,
    blocks: &[bool],
    cand: bool,
    ptr_ok: &dyn Fn(Option<Value>) -> bool,
) -> Result<(Vec<(Site, Query)>, Vec<Site>), &'static str> {
    let p = prov.p;
    let mut replace = Vec::new();
    let mut skip = Vec::new();
    let face_pool = crate::rayquery::rayquery_face_pool();
    // Exact face-normal pool (`VICTORY_RAYQUERY_FACE_POOL=1`): positions by
    // role (0, 1, 2), `baryRemap`, and quantization reads; all or none.
    let mut roles = [0usize; 3];
    let mut remap = 0usize;
    let mut hdr_sites: Vec<Site> = Vec::new();
    for (b, blk) in p.blocks.iter().enumerate() {
        if !blocks[b] {
            continue;
        }
        for (i, inst) in blk.insts.iter().enumerate() {
            let n = name(inst);
            if !(n.starts_with("global_load") || n.starts_with("s_load_dword")) {
                continue;
            }
            if !cand
                && face_pool
                && n == "global_load_dwordx3"
                && let Some((role, ptr)) = face_vertex_role(prov, inst)
                && ptr_ok(ptr)
            {
                roles[role as usize] += 1;
                replace.push(((b, i), Query::CommFaceVertex(role)));
                continue;
            }
            let Some((node, k, ptr)) = prov.load_field(b, i, inst) else {
                continue;
            };
            if node == Node::BlasHdr {
                // Quantization word: 0 = no per-axis scale and no packed rotation.
                // Kept below only in a block whose vertex reads belong to this trace.
                if !cand && face_pool && k == 60 && load_dwords(inst) == 1 {
                    hdr_sites.push((b, i));
                }
                continue;
            }
            if !ptr_ok(ptr) {
                continue;
            }
            let dw = load_dwords(inst);
            let first = inst.writes.first().map(|w| w.1);
            let pick = |c: u32, m: u32| if cand { c } else { m };
            let q = match (node, k) {
                (Node::Inst, 48) if dw == 1 => {
                    if !first.is_some_and(|v| uses_ok(p, blocks, v, 0, 24)) {
                        return Err("instance mask bits read");
                    }
                    Query::CandI32(0).with(pick(CAND_INSTANCE_ID, COMM_INSTANCE_ID), cand)
                }
                (Node::Inst, 52) if dw == 1 => {
                    if !first.is_some_and(|v| uses_ok(p, blocks, v, 0, 24)) {
                        return Err("instance flags bits read");
                    }
                    Query::CandI32(0).with(pick(CAND_CONTRIBUTION, COMM_CONTRIBUTION), cand)
                }
                (Node::Inst, 112) if dw == 1 => {
                    Query::CandI32(0).with(pick(CAND_INSTANCE_INDEX, COMM_INSTANCE_INDEX), cand)
                }
                (Node::Inst, 60) if dw == 1 => {
                    skip.push((b, i));
                    continue;
                }
                (Node::Inst, k) if k < 48 && k % 16 == 0 && dw == 4 => {
                    let row = (k / 16) as u8;
                    if cand { Query::CandMatrix(row) } else { Query::CommMatrix(row) }
                }
                (Node::Leaf, 48) if dw == 1 => {
                    if !first.is_some_and(|v| uses_ok(p, blocks, v, 8, 32)) {
                        return Err("geometry flags bits read");
                    }
                    Query::Shl8(Box::new(
                        Query::CandI32(0).with(pick(CAND_GEOMETRY_INDEX, COMM_GEOMETRY_INDEX), cand),
                    ))
                }
                // `baryRemap` (the vertex slots of the positions read): replaced
                // with the positions themselves.
                (Node::Leaf, 60) if dw == 1 && !cand && face_pool => {
                    remap += 1;
                    Query::Const(0)
                }
                (Node::Leaf, u32::MAX | 52 | 56) if dw == 1 => {
                    Query::CandI32(0).with(pick(CAND_PRIMITIVE_INDEX, COMM_PRIMITIVE_INDEX), cand)
                }
                _ => {
                    dbg(|| {
                        format!(
                            "unsupported node-field load {node:?}+{k} dw={dw} cand={cand} @{:#x} {n}",
                            inst.machine.offset
                        )
                    });
                    return Err("unsupported node-field load (vertex positions, packed transform)");
                }
            };
            replace.push(((b, i), q));
        }
    }
    let vertex_blocks: HashSet<usize> = replace
        .iter()
        .filter(|(_, q)| matches!(q, Query::CommFaceVertex(_)))
        .map(|(site, _)| site.0)
        .collect();
    let mut bhdr = 0usize;
    for site in hdr_sites {
        if vertex_blocks.contains(&site.0) {
            bhdr += 1;
            replace.push((site, Query::Const(0)));
        }
    }
    if roles != [0; 3] || remap > 0 {
        let sets = roles[0];
        if sets == 0 || roles[1] != sets || roles[2] != sets || remap != sets || bhdr != sets {
            dbg(|| format!("face pool normal: roles {roles:?} remap {remap} header {bhdr}"));
            return Err("triangle vertex positions not all matched");
        }
    }
    Ok((replace, skip))
}

/// The role of a post-trace `global_load_dwordx3` of a committed triangle's
/// vertex (`XDXR_GetHitTriangleVertexPositions`, as `6d7f` reads them):
/// `leaf + 12 * bfe(table, off, 3)` with `off` from `R = leaf[60] >> 8t`:
/// `(R << 2) & 12` is vertex 0, `R & 12` vertex 1, the third slot (through the
/// `0x10218` table) vertex 2. Returns the role and the node pointer.
fn face_vertex_role(prov: &mut Prov<'_>, inst: &Inst) -> Option<(u8, Option<Value>)> {
    let Fields::Flat { addr: Some(Operand::Vector { reg, .. }), saddr, offset, .. } = &inst.fields
    else {
        return None;
    };
    if *offset != 0
        || saddr
            .as_ref()
            .is_some_and(|s| !matches!(s, Operand::Scalar { code, .. } if *code == crate::gfx10::NULL))
    {
        return None;
    }
    let lo = inst.read(Reg::V(*reg))?;
    let (_, _, add) = def_inst(prov.p, prov.defs, lo)?;
    if name(add) != "v_add_co_u32" {
        return None;
    }
    let vals: Vec<Value> = srcs_values(add).into_iter().flatten().collect();
    if vals.len() != 2 {
        return None;
    }
    for (m, base) in [(vals[0], vals[1]), (vals[1], vals[0])] {
        let Some((_, _, mul)) = def_inst(prov.p, prov.defs, m) else { continue };
        if name(mul) != "v_mul_u32_u24" || !has_src_i32(&mul.fields, 12) {
            continue;
        }
        let Some(lb) = prov.addr(base, 0) else { continue };
        if !(lb.blas == 1 && lb.tlas == 0 && lb.node == 2 && lb.k == 0 && !lb.prim) {
            continue;
        }
        let slot = srcs_values(mul).into_iter().flatten().next()?;
        let (_, _, bfe) = def_inst(prov.p, prov.defs, slot)?;
        if name(bfe) != "v_bfe_u32" || !has_src_i32(&bfe.fields, 3) {
            return None;
        }
        let Fields::Valu(vb) = &bfe.fields else { return None };
        let off = op_value(bfe, vb.src.get(1)?)?;
        let role = vertex_role_of_offset(prov, off)?;
        return Some((role, lb.ptr));
    }
    None
}

fn vertex_role_of_offset(prov: &mut Prov<'_>, off: Value) -> Option<u8> {
    let (p, defs) = (prov.p, prov.defs);
    let (_, _, and) = def_inst(p, defs, off)?;
    if name(and) != "v_and_b32" || !has_src_i32(&and.fields, 12) {
        return None;
    }
    let y = srcs_values(and).into_iter().flatten().next()?;
    if mentions_const(p, defs, y, 0x10218, 0) {
        return Some(2);
    }
    let (_, _, yd) = def_inst(p, defs, y)?;
    match name(yd) {
        "v_lshlrev_b32" if has_src_i32(&yd.fields, 2) => {
            let Fields::Valu(vs) = &yd.fields else { return None };
            let r = vs.src.get(1).and_then(|op| op_value(yd, op))?;
            is_remap(prov, r).then_some(0)
        }
        "v_lshrrev_b32" => is_remap(prov, y).then_some(1),
        _ => None,
    }
}

/// `R = leaf[60] >> s`: the `baryRemap` word of the committed leaf, shifted.
fn is_remap(prov: &mut Prov<'_>, v: Value) -> bool {
    let Some((_, _, sh)) = def_inst(prov.p, prov.defs, v) else { return false };
    if name(sh) != "v_lshrrev_b32" {
        return false;
    }
    let Fields::Valu(vs) = &sh.fields else { return false };
    let Some(x) = vs.src.get(1).and_then(|op| op_value(sh, op)) else { return false };
    let Some((xb, xi, ld)) = def_inst(prov.p, prov.defs, x) else { return false };
    matches!(prov.load_field(xb, xi, ld), Some((Node::Leaf, 60, _)))
}

fn mentions_const(p: &Program, defs: &HashMap<Value, Def>, v: Value, k: i32, depth: u32) -> bool {
    if depth > 4 {
        return false;
    }
    let Some((_, _, inst)) = def_inst(p, defs, v) else { return false };
    has_src_i32(&inst.fields, k)
        || srcs_values(inst).into_iter().flatten().any(|x| mentions_const(p, defs, x, k, depth + 1))
}

impl Query {
    fn with(self, code: u32, cand: bool) -> Query {
        if cand { Query::CandI32(code) } else { Query::CommI32(code) }
    }
}

/// Context the parent planner hands to [`match_ahs`].
pub(super) struct Cx<'a> {
    pub p: &'a Program,
    pub defs: &'a HashMap<Value, Def>,
    pub header: usize,
    pub inside: &'a [bool],
    pub bvh_sites: &'a [Site],
    pub tlas_roots: &'a [Site],
}

/// Result dword `k` of the trace's node test, through copies and the walker's
/// joins (a box lane's rewrite of the result registers meets the triangle
/// lanes' result in a phi; on the triangle path the value is the test's).
fn is_bvh_write(cx: &Cx<'_>, v: Value) -> Option<usize> {
    bvh_write_depth(cx, v, 0)
}

fn bvh_write_depth(cx: &Cx<'_>, v: Value, depth: u32) -> Option<usize> {
    if depth > 6 {
        return None;
    }
    match cx.defs.get(&v) {
        Some(&Def::Inst(b, i)) => {
            let inst = &cx.p.blocks[b].insts[i];
            if cx.bvh_sites.contains(&(b, i)) {
                return write_index(inst, v);
            }
            if name(inst) == "v_mov_b32" {
                let x = srcs_values(inst).into_iter().flatten().next()?;
                return bvh_write_depth(cx, x, depth + 1);
            }
            None
        }
        Some(&Def::Phi(b, pi)) if cx.inside[b] && b != cx.header => {
            let mut found = None;
            for &a in &cx.p.blocks[b].phis[pi].args {
                if let Some(k) = bvh_write_depth(cx, a, depth + 1) {
                    if found.is_some_and(|f| f != k) {
                        return None;
                    }
                    found = Some(k);
                }
            }
            found
        }
        _ => None,
    }
}

fn srcs_values(inst: &Inst) -> Vec<Option<Value>> {
    inst_src_ops(&inst.fields).iter().map(|op| op_value(inst, op)).collect()
}

/// `Rcp` / `T` / `Bary` / bvh-result binding of a walker value, if it is one.
fn hit_binding(cx: &Cx<'_>, v: Value) -> Option<Bind> {
    if let Some(k) = is_bvh_write(cx, v) {
        return Some([Bind::TNum, Bind::TDen, Bind::INum, Bind::JNum][k.min(3)]);
    }
    let (_, _, inst) = def_inst(cx.p, cx.defs, v)?;
    let n = name(inst);
    let s = srcs_values(inst);
    if n == "v_rcp_f32" {
        return (s.first().copied().flatten().and_then(|x| is_bvh_write(cx, x)) == Some(1)).then_some(Bind::Rcp);
    }
    if n == "v_mul_legacy_f32" || n == "v_mul_f32" {
        let (a, b) = (s.first().copied().flatten()?, s.get(1).copied().flatten()?);
        let is_rcp = |x: Value| hit_binding(cx, x) == Some(Bind::Rcp);
        let other = if is_rcp(a) { b } else if is_rcp(b) { a } else { return None };
        return match is_bvh_write(cx, other)? {
            0 => Some(Bind::T),
            2 => Some(Bind::Bary(0)),
            3 => Some(Bind::Bary(1)),
            _ => None,
        };
    }
    None
}

/// Resolves `v` through walker phis (inside the loop, outside the any-hit):
/// `Some(Ok(h))` when every leaf is the header phi value `h` itself,
/// `Some(Err(orig))` when every leaf is one value from outside the loop.
fn through_phis(cx: &Cx<'_>, ahs: &[bool], v: Value) -> Option<Result<Value, Value>> {
    let mut seen = HashSet::new();
    let mut work = vec![v];
    let mut leaf: Option<Result<Value, Value>> = None;
    while let Some(x) = work.pop() {
        if !seen.insert(x) {
            continue;
        }
        let this = match cx.defs.get(&x) {
            Some(&Def::Phi(b, _)) if b == cx.header => Ok(x),
            Some(&Def::Phi(b, pi)) if cx.inside[b] && !ahs[b] => {
                work.extend(cx.p.blocks[b].phis[pi].args.iter().copied());
                continue;
            }
            Some(&Def::Inst(b, _)) | Some(&Def::Phi(b, _)) if cx.inside[b] => return None,
            _ => Err(x),
        };
        match leaf {
            None => leaf = Some(this),
            Some(l) if l == this => {}
            _ => return None,
        }
    }
    leaf
}

/// Header phi `h`: its loop-invariant origin, if every latch path returns it unchanged.
fn invariant_origin(cx: &Cx<'_>, h: Value) -> Option<Value> {
    let Some(&Def::Phi(b, pi)) = cx.defs.get(&h) else { return None };
    let phi = &cx.p.blocks[b].phis[pi];
    let mut orig = None;
    let mut seen = HashSet::new();
    let mut work: Vec<Value> = Vec::new();
    for (n, &pred) in cx.p.blocks[b].preds.iter().enumerate() {
        if cx.inside[pred] {
            work.push(phi.args[n]);
        } else {
            orig = Some(phi.args[n]);
        }
    }
    while let Some(x) = work.pop() {
        if x == h || !seen.insert(x) {
            continue;
        }
        match cx.defs.get(&x) {
            Some(&Def::Phi(pb, ppi)) if cx.inside[pb] => {
                work.extend(cx.p.blocks[pb].phis[ppi].args.iter().copied());
            }
            Some(&Def::Inst(ib, _)) if cx.inside[ib] => return None,
            _ => {
                if Some(x) != orig {
                    return None;
                }
            }
        }
    }
    orig
}

/// Header phis only the any-hit changes.
fn side_state(cx: &Cx<'_>, reg_of_exit_phi: &HashMap<Reg, Value>, ahs: &[bool]) -> Vec<(Value, Value, Value, Reg)> {
    let mut out = Vec::new();
    let hdr = &cx.p.blocks[cx.header];
    for phi in &hdr.phis {
        if !matches!(phi.reg, Reg::V(_)) {
            continue;
        }
        let mut pre = None;
        let mut work = Vec::new();
        for (n, &pred) in hdr.preds.iter().enumerate() {
            if cx.inside[pred] {
                work.push(phi.args[n]);
            } else {
                pre = Some(phi.args[n]);
            }
        }
        let Some(pre) = pre else { continue };
        let mut seen = HashSet::new();
        let mut in_ahs = 0usize;
        let mut ok = true;
        while let Some(x) = work.pop() {
            if x == phi.value || !seen.insert(x) {
                continue;
            }
            match cx.defs.get(&x) {
                Some(&Def::Phi(b, pi)) if cx.inside[b] => {
                    if ahs[b] {
                        in_ahs += 1;
                    }
                    work.extend(cx.p.blocks[b].phis[pi].args.iter().copied());
                }
                Some(&Def::Inst(b, _)) if cx.inside[b] => {
                    if ahs[b] {
                        in_ahs += 1;
                    } else {
                        ok = false;
                        break;
                    }
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if ok
            && in_ahs > 0
            && let Some(&exit_v) = reg_of_exit_phi.get(&phi.reg)
        {
            out.push((phi.value, pre, exit_v, phi.reg));
        }
    }
    out
}

fn reg_of(p: &Program, defs: &HashMap<Value, Def>, v: Value) -> Option<Reg> {
    match defs.get(&v) {
        Some(&Def::Phi(b, pi)) => Some(p.blocks[b].phis[pi].reg),
        Some(&Def::Inst(b, i)) => p.blocks[b].insts[i].writes.iter().find(|w| w.1 == v).map(|w| w.0),
        None => None,
    }
}

/// Matches the any-hit of one walker loop (`region` already found).
pub(super) fn match_ahs(cx: &Cx<'_>, rg: &Region, idom: &[usize]) -> Result<AhsMatch, &'static str> {
    let p = cx.p;
    let ahs = &rg.inside;

    // 1. Commit group: `v_cmp_eq_u32 c, -1, ACC` read by >= 3 `v_cndmask_b32`
    // (`c`: commit). Or the ignore form of the exec-masked inline lambdas
    // (`IgnoreHit()` on one face): `v_cmp_eq_u32 c, 0xFE, HK` with `HK` the hit
    // kind (`v_xor_b32`, 0xFE/0xFF), `c`: ignore, so commit iff `HK == 0xFF`.
    let mut best: Option<(usize, usize, Value, Value, usize, bool)> = None;
    for (b, blk) in p.blocks.iter().enumerate() {
        if !ahs[b] {
            continue;
        }
        for (i, inst) in blk.insts.iter().enumerate() {
            if name(inst) != "v_cmp_eq_u32" {
                continue;
            }
            let ignore = if has_src_i32(&inst.fields, -1) {
                false
            } else if has_src_i32(&inst.fields, 0xfe) {
                true
            } else {
                continue;
            };
            let Some(&(_, c)) = inst.writes.first() else { continue };
            let Some(acc) = srcs_values(inst).into_iter().flatten().next() else { continue };
            if ignore
                && !(matches!(def_inst(p, cx.defs, acc), Some((db, _, d)) if ahs[db] && name(d) == "v_xor_b32")
                    && mentions_hitkind(p, cx.defs, acc, 0))
            {
                continue;
            }
            let masks: Vec<&Inst> = blk.insts[i + 1..]
                .iter()
                .filter(|x| name(x) == "v_cndmask_b32" && x.reads.iter().any(|r| r.1 == c))
                .collect();
            let n = masks.len();
            // Two commits (T and the leaf, no barycentrics) only when one of them
            // takes the candidate's T: every commit group commits T.
            let commits_t = || {
                masks.iter().any(|m| {
                    let s = srcs_values(m);
                    let pend = if ignore { s.first() } else { s.get(1) };
                    pend.copied().flatten().is_some_and(|v| hit_binding(cx, v) == Some(Bind::T))
                })
            };
            if (n >= 3 || (n == 2 && commits_t())) && best.is_none_or(|bb| n > bb.4) {
                best = Some((b, i, c, acc, n, ignore));
            }
        }
    }
    let Some((cb, ci, c, acc, _, ignore)) = best else {
        dbg(|| format!("no commit group: split @{:#x} entry b{} exit b{}", p.blocks[rg.split].offset, rg.entry, rg.exit));
        return Err("any-hit without a commit group");
    };
    for &q in &p.blocks[rg.exit].preds {
        if ahs[q] && !dominates(idom, q, cb) {
            return Err("commit group does not dominate the any-hit exit");
        }
    }
    let mut pairs: Vec<(Value, Value)> = Vec::new();
    let mut first_hit = false;
    for inst in &p.blocks[cb].insts[ci + 1..] {
        if name(inst) != "v_cndmask_b32" || !inst.reads.iter().any(|r| r.1 == c) {
            continue;
        }
        if !ignore && has_src_i32(&inst.fields, 3) && has_src_i32(&inst.fields, 0) {
            first_hit = true;
            continue;
        }
        let s = srcs_values(inst);
        let (Some(a), Some(b)) = (s.first().copied().flatten(), s.get(1).copied().flatten()) else {
            continue;
        };
        if !ignore {
            pairs.push((a, b));
            continue;
        }
        // `c ? b : a` with `c` = ignore: `b` keeps what was committed, `a` the
        // candidate. A `b` the any-hit computed (`min(t, side)`) is side state
        // (its header phi), not a commit.
        if matches!(cx.defs.get(&b), Some(&Def::Inst(db, _)) | Some(&Def::Phi(db, _)) if ahs[db]) {
            continue;
        }
        pairs.push((b, a));
    }

    // 2. Node-field loads inside the any-hit -> Candidate*.
    let mut prov = Prov {
        p,
        defs: cx.defs,
        tlas_roots: cx.tlas_roots,
        memo: HashMap::new(),
        visiting: HashSet::new(),
        dropped: None,
    };
    let (mut replace, mut skip) = classify_loads(&mut prov, ahs, true, &|_| true)?;
    let replaced: HashSet<Site> = replace.iter().map(|r| r.0).chain(skip.iter().copied()).collect();

    // 3. Bindings of every walker value the any-hit reads.
    let pend_set: HashSet<Value> = pairs.iter().map(|x| x.1).collect();
    let old_set: HashSet<Value> = pairs.iter().map(|x| x.0).collect();
    let mut live_in: Vec<Value> = Vec::new();
    let mut real_read: HashSet<Value> = HashSet::new();
    let mut seen = HashSet::new();
    for (b, blk) in p.blocks.iter().enumerate() {
        if !ahs[b] {
            continue;
        }
        for (i, inst) in blk.insts.iter().enumerate() {
            if replaced.contains(&(b, i)) {
                continue;
            }
            for &(r, v) in &inst.reads {
                if matches!(r, Reg::S(126 | 127)) {
                    continue;
                }
                let defined_in_loop = match cx.defs.get(&v) {
                    Some(&Def::Inst(db, _)) | Some(&Def::Phi(db, _)) => cx.inside[db] && !ahs[db],
                    None => false,
                };
                if defined_in_loop {
                    if is_real_src_read(inst, r) {
                        real_read.insert(v);
                    }
                    if seen.insert(v) {
                        live_in.push(v);
                    }
                }
            }
        }
        for phi in &blk.phis {
            for (n, &q) in blk.preds.iter().enumerate() {
                if !ahs[q] {
                    let v = phi.args[n];
                    if let Some(&Def::Inst(db, _)) | Some(&Def::Phi(db, _)) = cx.defs.get(&v)
                        && cx.inside[db]
                        && !ahs[db]
                    {
                        real_read.insert(v);
                        if seen.insert(v) {
                            live_in.push(v);
                        }
                    }
                }
            }
        }
    }
    let reg_of_exit_phi: HashMap<Reg, Value> =
        p.blocks[rg.exit].phis.iter().map(|ph| (ph.reg, ph.value)).collect();
    let side = side_state(cx, &reg_of_exit_phi, ahs);
    let side_vals: HashSet<Value> = side.iter().map(|s| s.0).collect();
    let mut bind: Vec<(Value, Bind)> = Vec::new();
    // Roles of the commit pairs (by PEND).
    let mut t_old: Option<Value> = None;
    for &(old, pend) in &pairs {
        if hit_binding(cx, pend) == Some(Bind::T) {
            t_old = Some(old);
        }
    }
    for &v in &live_in {
        if !real_read.contains(&v) {
            // Only the old value of an exec-masked write: no lane of the any-hit reads it.
            bind.push((v, Bind::Const(0)));
            continue;
        }
        if let Some(bd) = hit_binding(cx, v) {
            bind.push((v, bd));
            continue;
        }
        if matches!(def_inst(p, cx.defs, v), Some((_, _, d)) if name(d) == "v_xor_b32")
            && mentions_hitkind(p, cx.defs, v, 0)
        {
            bind.push((v, Bind::HitKind));
            continue;
        }
        let only_pairs = readers(p, ahs, v).iter().all(|&(b, i, inst, _)| {
            (name(inst) == "v_cndmask_b32" && b == cb && i > ci && inst.reads.iter().any(|r| r.1 == c))
                || replaced.contains(&(b, i))
        });
        if (old_set.contains(&v) || pend_set.contains(&v)) && only_pairs {
            bind.push((v, Bind::Const(0)));
            continue;
        }
        if Some(v) == t_old {
            bind.push((v, Bind::CommT));
            continue;
        }
        match through_phis(cx, ahs, v) {
            Some(Ok(h)) if side_vals.contains(&h) => {
                bind.push((v, Bind::Side(h)));
                continue;
            }
            Some(Ok(h)) => {
                if let Some(orig) = invariant_origin(cx, h) {
                    bind.push((v, Bind::Same(orig)));
                    continue;
                }
            }
            Some(Err(orig)) => {
                bind.push((v, Bind::Same(orig)));
                continue;
            }
            None => {}
        }
        // Packed `RayState`: only bit fields below 7 read (ccw, cull, force-opaque).
        let rd = readers(p, ahs, v);
        if !rd.is_empty()
            && rd.iter().all(|&(_, _, inst, _)| {
                matches!(name(inst), "v_bfe_u32" | "v_bfe_i32")
                    && inst_src_ops(&inst.fields)
                        .iter()
                        .filter_map(op_i32_const)
                        .next()
                        .is_some_and(|o| (1..7).contains(&o))
            })
        {
            bind.push((v, Bind::State));
            continue;
        }
        // Node pointers / addresses: every use is address arithmetic feeding replaced
        // loads, a nonzero test, the kind, or a commit pair.
        if pointer_like(p, ahs, &replaced, cb, ci, c, v) {
            bind.push((v, Bind::Const(1)));
            continue;
        }
        if std::env::var_os("VICTORY_RQ_DEBUG").is_some() {
            let d = match cx.defs.get(&v) {
                Some(&Def::Inst(b, i)) => format!(
                    "inst b{b} @{:#x} {}",
                    p.blocks[b].insts[i].machine.offset,
                    name(&p.blocks[b].insts[i])
                ),
                Some(&Def::Phi(b, i)) => format!("phi b{b} {:?}", p.blocks[b].phis[i].reg),
                None => "none".into(),
            };
            eprintln!("RQDEBUG unbound any-hit live-in {v:?} def={d}");
        }
        return Err("unbound any-hit live-in");
    }

    dbg(|| {
        let pr: Vec<String> = pairs
            .iter()
            .map(|&(o, pe)| format!("{:?}<-{:?}", reg_of(p, cx.defs, o), hit_binding(cx, pe)))
            .collect();
        let sd: Vec<String> = side.iter().map(|x| format!("{:?}", x.3)).collect();
        format!("any-hit split @{:#x}: commit {pr:?} side {sd:?}", p.blocks[rg.split].offset)
    });
    dbg(|| {
        let bd: Vec<String> = bind.iter().map(|&(v, bd)| format!("{:?}={bd:?}", reg_of(p, cx.defs, v))).collect();
        format!("any-hit split @{:#x}: bind {bd:?}", p.blocks[rg.split].offset)
    });
    // 4. Committed registers for exit classification.
    let mut committed = HashMap::new();
    for &(old, pend) in &pairs {
        let Some(reg) = reg_of(p, cx.defs, old) else { continue };
        let kind = match hit_binding(cx, pend) {
            Some(Bind::T) => LiveOut::CommittedT,
            Some(Bind::Bary(k)) => LiveOut::Bary(k),
            _ => {
                if mentions_hitkind(p, cx.defs, pend, 0) {
                    LiveOut::HitKind
                } else {
                    LiveOut::LeafNodePtrNonZero
                }
            }
        };
        committed.insert(reg, kind);
    }

    // 5. Per-lane taint for HT first-lane reads and descriptor loads.
    let mut tainted: HashSet<Value> = bind
        .iter()
        .filter(|(_, b)| !matches!(b, Bind::Const(_) | Bind::Same(_) | Bind::State | Bind::Side(_)))
        .map(|x| x.0)
        .collect();
    for &(site, _) in &replace {
        for w in &p.blocks[site.0].insts[site.1].writes {
            tainted.insert(w.1);
        }
    }
    let mut own_lane = HashSet::new();
    let mut nonuniform = HashSet::new();
    loop {
        let before = tainted.len();
        for (b, blk) in p.blocks.iter().enumerate() {
            if !ahs[b] {
                continue;
            }
            for phi in &blk.phis {
                if phi.args.iter().any(|a| tainted.contains(a)) {
                    tainted.insert(phi.value);
                }
            }
            for (i, inst) in blk.insts.iter().enumerate() {
                if replaced.contains(&(b, i)) {
                    continue;
                }
                if inst.reads.iter().any(|r| !matches!(r.0, Reg::S(126 | 127)) && tainted.contains(&r.1)) {
                    let n = name(inst);
                    if n == "v_readfirstlane_b32" {
                        own_lane.extend(inst.writes.iter().map(|w| w.1));
                    }
                    if n.starts_with("s_load_dword") {
                        nonuniform.insert((b, i));
                    }
                    for w in &inst.writes {
                        if !matches!(w.0, Reg::S(126 | 127)) {
                            tainted.insert(w.1);
                        }
                    }
                }
            }
        }
        if tainted.len() == before {
            break;
        }
    }

    // 6. Dynamic tmin: `t >= M` with `M` from outside the loop.
    let tmin = find_tmin(cx, ahs);

    let side_regs = side.iter().map(|s| (s.3, s.0)).collect();
    let scratch_regs = bind
        .iter()
        .filter(|b| matches!(b.1, Bind::State))
        .filter_map(|b| reg_of(p, cx.defs, b.0))
        .collect();
    replace.sort_by_key(|r| r.0);
    skip.sort();
    Ok(AhsMatch {
        ahs: Ahs {
            entry: rg.entry,
            exit: rg.exit,
            split: rg.split,
            inside: rg.inside.clone(),
            acc: (acc, if ignore { 0xff } else { u32::MAX }),
            first_hit,
            bind,
            side: side.iter().map(|s| (s.0, s.1, s.2)).collect(),
            own_lane,
            nonuniform_loads: nonuniform,
        },
        replace,
        skip,
        tmin,
        first_hit,
        committed,
        side_regs,
        scratch_regs,
    })
}

fn mentions_hitkind(p: &Program, defs: &HashMap<Value, Def>, v: Value, depth: u32) -> bool {
    if depth > 4 {
        return false;
    }
    let Some((_, _, inst)) = def_inst(p, defs, v) else { return false };
    if inst_src_ops(&inst.fields)
        .iter()
        .filter_map(op_i32_const)
        .any(|k| k == 0xfe || k == 0xff)
    {
        return true;
    }
    srcs_values(inst).into_iter().flatten().any(|x| mentions_hitkind(p, defs, x, depth + 1))
}

fn pointer_like(
    p: &Program,
    ahs: &[bool],
    replaced: &HashSet<Site>,
    cb: usize,
    ci: usize,
    c: Value,
    v: Value,
) -> bool {
    let mut work = vec![v];
    let mut seen = HashSet::new();
    while let Some(x) = work.pop() {
        if !seen.insert(x) {
            continue;
        }
        for (b, i, inst, _) in readers(p, ahs, x) {
            if replaced.contains(&(b, i)) {
                continue;
            }
            let n = name(inst);
            if n == "v_cndmask_b32" && b == cb && i > ci && inst.reads.iter().any(|r| r.1 == c) {
                continue;
            }
            let consts: Vec<i32> = inst_src_ops(&inst.fields).iter().filter_map(op_i32_const).collect();
            let is_cmp = n.starts_with("v_cmp_") || n.starts_with("s_cmp_");
            if is_cmp {
                if consts.iter().any(|&k| k == 0 || k == 2) {
                    continue;
                }
                dbg(|| format!("pointer-like {v:?} compared @{:#x} {n}", inst.machine.offset));
                return false;
            }
            let arith = matches!(
                n,
                "v_mov_b32"
                    | "s_mov_b32"
                    | "v_readfirstlane_b32"
                    | "v_lshrrev_b32"
                    | "s_lshr_b32"
                    | "v_lshlrev_b64"
                    | "s_lshl_b64"
                    | "s_lshr_b64"
                    | "v_lshlrev_b32"
                    | "v_add_co_u32"
                    | "v_add_co_ci_u32"
                    | "s_add_u32"
                    | "s_addc_u32"
                    | "v_add_nc_u32"
                    | "v_or_b32"
                    | "s_or_b32"
                    | "v_and_b32"
                    | "v_lshl_add_u32"
                    | "v_cndmask_b32"
            );
            if !arith {
                dbg(|| format!("pointer-like {v:?} reaches @{:#x} {n}", inst.machine.offset));
                return false;
            }
            for w in &inst.writes {
                if !matches!(w.0, Reg::S(126 | 127) | Reg::Scc) {
                    work.push(w.1);
                }
            }
        }
    }
    true
}

fn find_tmin(cx: &Cx<'_>, ahs: &[bool]) -> Option<Value> {
    let p = cx.p;
    for (b, blk) in p.blocks.iter().enumerate() {
        if !cx.inside[b] || ahs[b] {
            continue;
        }
        for inst in &blk.insts {
            let n = name(inst);
            let s = srcs_values(inst);
            let (t, m) = match n {
                "v_cmp_ge_f32" => (s.first().copied().flatten(), s.get(1).copied().flatten()),
                "v_cmp_le_f32" | "v_cmp_gt_f32" => (s.get(1).copied().flatten(), s.first().copied().flatten()),
                _ => continue,
            };
            let (Some(t), Some(m)) = (t, m) else { continue };
            if hit_binding(cx, t) != Some(Bind::T) {
                continue;
            }
            match cx.defs.get(&m) {
                Some(&Def::Inst(db, _)) | Some(&Def::Phi(db, _)) if cx.inside[db] => {
                    if let Some(Ok(h)) = through_phis(cx, ahs, m)
                        && let Some(orig) = invariant_origin(cx, h)
                    {
                        return Some(orig);
                    }
                }
                _ => return Some(m),
            }
        }
    }
    None
}

/// `Committed*` replacement of node-field loads after the loop whose pointer
/// comes out of this loop (`blocks`: outside every planned loop).
pub(super) fn committed_loads(
    p: &Program,
    defs: &HashMap<Value, Def>,
    tlas_roots: &[Site],
    blocks: &[bool],
    inside: &[bool],
    ptr_vals: &HashSet<Value>,
) -> Result<(Vec<(Site, Query)>, Vec<Site>), &'static str> {
    let mut prov = Prov {
        p,
        defs,
        tlas_roots,
        memo: HashMap::new(),
        visiting: HashSet::new(),
        dropped: Some(inside),
    };
    let from_loop = |ptr: Option<Value>| -> bool {
        let Some(mut x) = ptr else { return false };
        let mut seen = HashSet::new();
        let mut work = vec![x];
        while let Some(y) = work.pop() {
            x = y;
            if !seen.insert(x) {
                continue;
            }
            match defs.get(&x) {
                Some(&Def::Inst(b, _)) if inside[b] => return true,
                Some(&Def::Phi(b, pi)) => {
                    if inside[b] {
                        return true;
                    }
                    work.extend(p.blocks[b].phis[pi].args.iter().copied());
                }
                Some(&Def::Inst(b, i)) => {
                    let inst = &p.blocks[b].insts[i];
                    if matches!(name(inst), "v_mov_b32" | "s_mov_b32" | "v_readfirstlane_b32") {
                        work.extend(srcs_values(inst).into_iter().flatten());
                    }
                }
                None => {}
            }
        }
        false
    };
    let (replace, skip) = classify_loads(&mut prov, blocks, false, &from_loop)?;
    // A node read whose address takes `ptr >> 3` of a pointer from this loop
    // but is not one of the fields above (vertex positions by `baryRemap`).
    {
        let handled: HashSet<Site> = replace.iter().map(|r| r.0).chain(skip.iter().copied()).collect();
        for (b, blk) in p.blocks.iter().enumerate() {
            if !blocks[b] {
                continue;
            }
            for (i, inst) in blk.insts.iter().enumerate() {
                if !name(inst).starts_with("global_load") || handled.contains(&(b, i)) {
                    continue;
                }
                let Fields::Flat { addr: Some(Operand::Vector { reg, .. }), .. } = &inst.fields else {
                    continue;
                };
                let mut work: Vec<(Value, u32)> = inst.read(Reg::V(*reg)).into_iter().map(|v| (v, 0)).collect();
                let mut seen = HashSet::new();
                while let Some((v, d)) = work.pop() {
                    if d > 12 || !seen.insert(v) {
                        continue;
                    }
                    let Some((_, _, di)) = def_inst(p, defs, v) else { continue };
                    let dn = name(di);
                    if dn.contains("load") {
                        continue;
                    }
                    let vals: Vec<Value> = srcs_values(di).into_iter().flatten().collect();
                    if matches!(dn, "v_lshrrev_b32" | "s_lshr_b32")
                        && has_src_i32(&di.fields, 3)
                        && vals.iter().any(|&x| from_loop(Some(x)))
                    {
                        dbg(|| format!("post-loop node read by address @{:#x}", inst.machine.offset));
                        return Err("post-loop read of node memory without a DXR query");
                    }
                    work.extend(vals.into_iter().map(|x| (x, d + 1)));
                }
            }
        }
    }
    // Any other memory read whose address derives from a committed node pointer
    // (vertex positions, packed transforms) has no DXR equivalent.
    let handled: HashSet<Site> = replace.iter().map(|r| r.0).chain(skip.iter().copied()).collect();
    let mut tainted: HashSet<Value> = ptr_vals.clone();
    let mut changed = true;
    while changed {
        changed = false;
        for (b, blk) in p.blocks.iter().enumerate() {
            if !blocks[b] {
                continue;
            }
            for phi in &blk.phis {
                // A join of the pointer with itself; a join with another value is
                // an exec-masked merge of a reused register.
                let all = phi.args.iter().all(|a| *a == phi.value || tainted.contains(a));
                if all && tainted.insert(phi.value) {
                    changed = true;
                }
            }
            for (i, inst) in blk.insts.iter().enumerate() {
                let n = name(inst);
                let reads_ptr = inst
                    .reads
                    .iter()
                    .any(|&(r, v)| tainted.contains(&v) && is_real_src_read(inst, r));
                if !reads_ptr || handled.contains(&(b, i)) || n.starts_with("v_cmp") || n.starts_with("s_cmp") {
                    continue;
                }
                if n.contains("load") || n.starts_with("image_") || n.contains("store") || n.contains("atomic") {
                    dbg(|| format!("post-loop node memory read @{:#x} {n}", inst.machine.offset));
                    return Err("post-loop read of node memory without a DXR query");
                }
                for w in &inst.writes {
                    if !matches!(w.0, Reg::S(126 | 127) | Reg::Scc) && tainted.insert(w.1) {
                        changed = true;
                    }
                }
            }
        }
    }
    Ok((replace, skip))
}

/// `s_nop 0`.
const S_NOP_0: u32 = 0xBF80_0000;
/// `s_cbranch_execz`, its 16-bit signed dword offset in the low half.
const S_CBRANCH_EXECZ: u32 = 0xBF88_0000;

/// Exec-masked inline any-hits (no `s_cbranch_execz` after the split) become the
/// branched form [`region`] matches: the `s_nop 0` after the split's
/// `v_cmpx_ne_u32 exec, 1, v_and_or_b32(…, 1, …)` is rewritten to an
/// `s_cbranch_execz` to the instruction restoring exec. Skipping when no lane is
/// left changes nothing only if the body is pure exec-masked VALU work and no
/// scalar value it writes (VOPC results) is read past it; every copy of the block
/// must show that, or nothing is rewritten. Returns the patched (split offset,
/// restore offset) pairs.
pub(super) fn split_inline(native: &mut crate::native::NativeProgram) -> Vec<(usize, usize)> {
    let Ok(p) = crate::spill::build(native) else {
        return Vec::new();
    };
    // Every use of each value, as (block, instruction) or a phi.
    let mut uses: HashMap<Value, Vec<Option<(usize, usize)>>> = HashMap::new();
    for (b, blk) in p.blocks.iter().enumerate() {
        for phi in &blk.phis {
            for a in &phi.args {
                uses.entry(*a).or_default().push(None);
            }
        }
        for (i, inst) in blk.insts.iter().enumerate() {
            for r in &inst.reads {
                uses.entry(r.1).or_default().push(Some((b, i)));
            }
        }
    }
    // split offset -> Some((s_nop offset, restore offset)) while every copy agrees,
    // None once one fails.
    let mut verdict: HashMap<usize, Option<(usize, usize)>> = HashMap::new();
    for (b, blk) in p.blocks.iter().enumerate() {
        for (ii, inst) in blk.insts.iter().enumerate() {
            if name(inst) != "v_cmpx_ne_u32" || !has_src_i32(&inst.fields, 1) {
                continue;
            }
            // The IR drops `s_nop`: look for it in the code, right after the split.
            let nop_at = inst.machine.offset + 4 * inst.machine.words.len();
            if native.code.get(nop_at..nop_at + 4) != Some(&S_NOP_0.to_le_bytes()[..]) {
                continue;
            }
            let Fields::Valu(v) = &inst.fields else { continue };
            let is_split = v.src.iter().filter_map(|op| op_value(inst, op)).any(|x| {
                p.blocks.iter().flat_map(|bb| bb.insts.iter()).any(|d| {
                    d.writes.iter().any(|w| w.1 == x)
                        && name(d) == "v_and_or_b32"
                        && has_src_i32(&d.fields, 1)
                })
            });
            if !is_split {
                continue;
            }
            let at = inst.machine.offset;
            let ok = inline_body(&p, b, ii, &uses).map(|restore| (nop_at, restore));
            dbg(|| format!("inline any-hit split @{at:#x} b{b}: {ok:?}"));
            let e = verdict.entry(at).or_insert(ok);
            if *e != ok {
                *e = None;
            }
        }
    }
    let mut done = Vec::new();
    for (at, found) in verdict {
        let Some((nop_at, restore)) = found else { continue };
        let delta = (restore as i64 - (nop_at as i64 + 4)) / 4;
        let Ok(delta) = i16::try_from(delta) else { continue };
        let word = S_CBRANCH_EXECZ | u32::from(delta as u16);
        let Some(slot) = native.code.get_mut(nop_at..nop_at + 4) else { continue };
        if slot != S_NOP_0.to_le_bytes() {
            continue;
        }
        slot.copy_from_slice(&word.to_le_bytes());
        done.push((at, restore));
    }
    done.sort();
    done
}

/// The restore offset when the body after the split at `blocks[b].insts[ii]`
/// can be skipped when no lane is left (see [`split_inline`]). The IR has no
/// `s_nop`/`s_waitcnt`: the body is `insts[ii + 1..restore]`.
fn inline_body(
    p: &Program,
    b: usize,
    ii: usize,
    uses: &HashMap<Value, Vec<Option<(usize, usize)>>>,
) -> Option<usize> {
    let blk = &p.blocks[b];
    let split = &blk.insts[ii];
    let exec_at_split = split.read(Reg::S(126))?;
    let mut body = Vec::new();
    let mut restore = None;
    for (k, inst) in blk.insts.iter().enumerate().skip(ii + 1) {
        let n = name(inst);
        if n == "s_mov_b32"
            && inst.writes.first().is_some_and(|w| w.0 == Reg::S(126))
        {
            // `s_mov_b32 exec_lo, sN` with sN = `s_mov_b32 sN, exec_lo` taken at the split.
            let saved = inst.reads.iter().find(|r| r.0 != Reg::S(126))?;
            let def = p.blocks.iter().flat_map(|bb| bb.insts.iter()).find(|d| d.writes.iter().any(|w| w.1 == saved.1))?;
            if name(def) != "s_mov_b32" || def.read(Reg::S(126)) != Some(exec_at_split) {
                return None;
            }
            restore = Some((k, inst.machine.offset));
            break;
        }
        if n == "s_nop" || n == "s_waitcnt" {
            continue;
        }
        if !n.starts_with("v_") || n.starts_with("v_cmpx") || n.starts_with("v_writelane") || n.starts_with("v_permlane") {
            return None;
        }
        body.push(k);
        if body.len() > 32 {
            return None;
        }
    }
    let (rk, at) = restore?;
    if body.is_empty() {
        return None;
    }
    // Scalar results of the body (VOPC masks, readlanes) must die inside it.
    for &k in &body {
        for w in &blk.insts[k].writes {
            if !matches!(w.0, Reg::S(_)) || matches!(w.0, Reg::S(126 | 127)) {
                continue;
            }
            let inside = |u: &Option<(usize, usize)>| matches!(*u, Some((ub, ui)) if ub == b && ui > ii && ui < rk);
            if !uses.get(&w.1).is_none_or(|us| us.iter().all(inside)) {
                return None;
            }
        }
    }
    Some(at)
}
