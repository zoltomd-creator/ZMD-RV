//! DXIL 1.6 inline `RayQuery` (DXR Tier 1.1) emission helpers on [`Shader`].
//!
//! Opcodes and overload names match Microsoft DXIL 1.6 (`dxcompiler_xs.dll`
//! opcode table, 178..215) and require `flags::RAYTRACING_TIER_1_1` (`1 << 25`)
//! plus `SFI0` feature bit `0x10_0000`.

#![allow(dead_code)]

use super::bitcode::{Attr, Term, V, pred};
use super::shader::{Shader, flags};

pub(crate) mod op {
    pub const ALLOCATE_RAY_QUERY: u32 = 178;
    pub const TRACE_RAY_INLINE: u32 = 179;
    pub const PROCEED: u32 = 180;
    pub const ABORT: u32 = 181;
    pub const COMMIT_NON_OPAQUE_TRIANGLE_HIT: u32 = 182;
    pub const COMMITTED_STATUS: u32 = 184;
    pub const CANDIDATE_TYPE: u32 = 185;
    pub const CANDIDATE_OBJECT_TO_WORLD_3X4: u32 = 186;
    pub const CANDIDATE_WORLD_TO_OBJECT_3X4: u32 = 187;
    pub const COMMITTED_OBJECT_TO_WORLD_3X4: u32 = 188;
    pub const COMMITTED_WORLD_TO_OBJECT_3X4: u32 = 189;
    pub const CANDIDATE_TRIANGLE_FRONT_FACE: u32 = 191;
    pub const COMMITTED_TRIANGLE_FRONT_FACE: u32 = 192;
    pub const CANDIDATE_TRIANGLE_BARYCENTRICS: u32 = 193;
    pub const COMMITTED_TRIANGLE_BARYCENTRICS: u32 = 194;
    pub const CANDIDATE_TRIANGLE_RAY_T: u32 = 199;
    pub const COMMITTED_RAY_T: u32 = 200;
    pub const CANDIDATE_INSTANCE_INDEX: u32 = 201;
    pub const CANDIDATE_INSTANCE_ID: u32 = 202;
    pub const CANDIDATE_GEOMETRY_INDEX: u32 = 203;
    pub const CANDIDATE_PRIMITIVE_INDEX: u32 = 204;
    pub const COMMITTED_INSTANCE_INDEX: u32 = 207;
    pub const COMMITTED_INSTANCE_ID: u32 = 208;
    pub const COMMITTED_GEOMETRY_INDEX: u32 = 209;
    pub const COMMITTED_PRIMITIVE_INDEX: u32 = 210;
    pub const CANDIDATE_INSTANCE_CONTRIBUTION: u32 = 214;
    pub const COMMITTED_INSTANCE_CONTRIBUTION: u32 = 215;
}

impl Shader {
    /// Emits `dx.op.allocateRayQuery` in `block` (must be the shader entry block)
    /// and sets `flags::RAYTRACING_TIER_1_1`.
    pub(crate) fn allocate_ray_query(&mut self, block: usize, const_ray_flags: u32) -> V {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let flags_val = self.m.i32(const_ray_flags);
        let i32t = self.t.i32;
        self.op(
            block,
            "allocateRayQuery",
            Attr::NoUnwind,
            i32t,
            op::ALLOCATE_RAY_QUERY,
            &[flags_val],
        )
    }

    /// Creates a SM 6.6 `ResourceDescriptorHeap[index]` handle annotated as
    /// `RTAccelerationStructure` (kind `16`, SRV, props1 `0`).
    pub(crate) fn tlas_handle(&mut self, block: usize, heap_index: V, nonuniform: bool) -> V {
        self.heap_handle(block, heap_index, false, nonuniform, (16, 0))
    }

    /// Emits `dx.op.rayQuery_TraceRayInline` (`op 179`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ray_query_trace_inline(
        &mut self,
        block: usize,
        rq: V,
        tlas: V,
        ray_flags: V,
        instance_mask: V,
        origin: [V; 3],
        tmin: V,
        dir: [V; 3],
        tmax: V,
    ) {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let void = self.t.void;
        self.op(
            block,
            "rayQuery_TraceRayInline",
            Attr::NoUnwind,
            void,
            op::TRACE_RAY_INLINE,
            &[
                rq,
                tlas,
                ray_flags,
                instance_mask,
                origin[0],
                origin[1],
                origin[2],
                tmin,
                dir[0],
                dir[1],
                dir[2],
                tmax,
            ],
        );
    }

    /// Emits `dx.op.rayQuery_Proceed.i1` (`op 180`).
    pub(crate) fn ray_query_proceed(&mut self, block: usize, rq: V) -> V {
        let i1 = self.t.i1;
        self.op(block, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, op::PROCEED, &[rq])
    }

    /// Emits `dx.op.rayQuery_Abort` (`op 181`).
    pub(crate) fn ray_query_abort(&mut self, block: usize, rq: V) {
        let void = self.t.void;
        self.op(block, "rayQuery_Abort", Attr::NoUnwind, void, op::ABORT, &[rq]);
    }

    /// Emits `dx.op.rayQuery_CommitNonOpaqueTriangleHit` (`op 182`).
    pub(crate) fn ray_query_commit_non_opaque_triangle(&mut self, block: usize, rq: V) {
        let void = self.t.void;
        self.op(
            block,
            "rayQuery_CommitNonOpaqueTriangleHit",
            Attr::NoUnwind,
            void,
            op::COMMIT_NON_OPAQUE_TRIANGLE_HIT,
            &[rq],
        );
    }

    /// Emits an `i32` `dx.op.rayQuery_StateScalar.i32` query (e.g. `COMMITTED_STATUS`,
    /// `CANDIDATE_TYPE`, `COMMITTED_INSTANCE_INDEX`, `COMMITTED_PRIMITIVE_INDEX`, ...).
    pub(crate) fn ray_query_state_i32(&mut self, block: usize, opcode: u32, rq: V) -> V {
        let i32t = self.t.i32;
        self.op(
            block,
            "rayQuery_StateScalar.i32",
            Attr::ReadOnly,
            i32t,
            opcode,
            &[rq],
        )
    }

    /// Emits an `i1` `dx.op.rayQuery_StateScalar.i1` query (`CANDIDATE/COMMITTED_TRIANGLE_FRONT_FACE`).
    pub(crate) fn ray_query_state_i1(&mut self, block: usize, opcode: u32, rq: V) -> V {
        let i1 = self.t.i1;
        self.op(
            block,
            "rayQuery_StateScalar.i1",
            Attr::ReadOnly,
            i1,
            opcode,
            &[rq],
        )
    }

    /// Emits an `f32` `dx.op.rayQuery_StateScalar.f32` query (`CANDIDATE_TRIANGLE_RAY_T`, `COMMITTED_RAY_T`).
    pub(crate) fn ray_query_state_f32(&mut self, block: usize, opcode: u32, rq: V) -> V {
        let f32t = self.t.f32;
        self.op(
            block,
            "rayQuery_StateScalar.f32",
            Attr::ReadOnly,
            f32t,
            opcode,
            &[rq],
        )
    }

    /// Emits `dx.op.rayQuery_StateVector.f32` (`CANDIDATE/COMMITTED_TRIANGLE_BARYCENTRICS`, `comp` in `0..=1`).
    pub(crate) fn ray_query_bary(&mut self, block: usize, opcode: u32, rq: V, comp: u8) -> V {
        let f32t = self.t.f32;
        let idx = self.m.i8(comp);
        self.op(
            block,
            "rayQuery_StateVector.f32",
            Attr::ReadOnly,
            f32t,
            opcode,
            &[rq, idx],
        )
    }

    /// Emits `dx.op.rayQuery_StateMatrix.f32` (`COMMITTED_OBJECT_TO_WORLD_3X4` / `WORLD_TO_OBJECT_3X4`).
    pub(crate) fn ray_query_matrix(
        &mut self,
        block: usize,
        opcode: u32,
        rq: V,
        row: u32,
        col: u8,
    ) -> V {
        let f32t = self.t.f32;
        let r = self.m.i32(row);
        let c = self.m.i8(col);
        self.op(
            block,
            "rayQuery_StateMatrix.f32",
            Attr::ReadOnly,
            f32t,
            opcode,
            &[rq, r, c],
        )
    }

    /// Terminates `start_block` with a branch into a standard opaque `Proceed()`
    /// loop (committing any non-opaque triangle candidate when `CandidateType == 0`,
    /// `CANDIDATE_NON_OPAQUE_TRIANGLE`) and returns the post-loop `done` block.
    pub(crate) fn emit_opaque_proceed_loop(&mut self, start_block: usize, rq: V) -> usize {
        let loop_hdr = self.m.new_block();
        let body = self.m.new_block();
        let commit = self.m.new_block();
        let done = self.m.new_block();

        self.m.terminate(start_block, Term::Br(loop_hdr));
        let more = self.ray_query_proceed(loop_hdr, rq);
        self.m.terminate(loop_hdr, Term::CondBr(more, body, done));

        // D3D12 CANDIDATE_TYPE: 0 = CANDIDATE_NON_OPAQUE_TRIANGLE, 1 = CANDIDATE_PROCEDURAL_PRIMITIVE.
        let ctype = self.ray_query_state_i32(body, op::CANDIDATE_TYPE, rq);
        let zero = self.m.i32(0);
        let is_tri = self.m.cmp(body, pred::EQ, ctype, zero);
        self.m.terminate(body, Term::CondBr(is_tri, commit, loop_hdr));

        self.ray_query_commit_non_opaque_triangle(commit, rq);
        self.m.terminate(commit, Term::Br(loop_hdr));

        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::bitcode::{Bin, Cast};
    use crate::emit::validator::Validator;

    #[test]
    fn dxil_rayquery_compute_shader_validates_with_dxil_dll() {
        let mut s = Shader::new(false);
        s.threads = Some([32, 1, 1]);

        let entry = s.entry;
        let rq = s.allocate_ray_query(entry, 0);
        let zero_i32 = s.m.i32(0);
        let one_i32 = s.m.i32(1);
        let tlas = s.tlas_handle(entry, zero_i32, false);
        let out_uav = s.heap_handle(entry, one_i32, false, false, (11 | 0x1000, 0));

        let mask = s.m.i32(0xFF);
        let f0 = s.m.f32(0.0f32.to_bits());
        let f1 = s.m.f32(1.0f32.to_bits());
        let fmax = s.m.f32(100.0f32.to_bits());
        s.ray_query_trace_inline(
            entry,
            rq,
            tlas,
            zero_i32,
            mask,
            [f0, f0, f0],
            f0,
            [f0, f0, f1],
            fmax,
        );

        let done = s.emit_opaque_proceed_loop(entry, rq);
        let status = s.ray_query_state_i32(done, op::COMMITTED_STATUS, rq);
        let t = s.ray_query_state_f32(done, op::COMMITTED_RAY_T, rq);
        let u = s.ray_query_bary(done, op::COMMITTED_TRIANGLE_BARYCENTRICS, rq, 0);
        let v = s.ray_query_bary(done, op::COMMITTED_TRIANGLE_BARYCENTRICS, rq, 1);
        let ff = s.ray_query_state_i1(done, op::COMMITTED_TRIANGLE_FRONT_FACE, rq);
        let inst_idx = s.ray_query_state_i32(done, op::COMMITTED_INSTANCE_INDEX, rq);
        let inst_id = s.ray_query_state_i32(done, op::COMMITTED_INSTANCE_ID, rq);
        let geom_idx = s.ray_query_state_i32(done, op::COMMITTED_GEOMETRY_INDEX, rq);
        let prim_idx = s.ray_query_state_i32(done, op::COMMITTED_PRIMITIVE_INDEX, rq);
        let contrib = s.ray_query_state_i32(done, op::COMMITTED_INSTANCE_CONTRIBUTION, rq);
        let m00 = s.ray_query_matrix(done, op::COMMITTED_OBJECT_TO_WORLD_3X4, rq, 0, 0);
        let w00 = s.ray_query_matrix(done, op::COMMITTED_WORLD_TO_OBJECT_3X4, rq, 0, 0);

        let i32t = s.t.i32;
        let ff32 = s.m.cast(done, Cast::ZExt, ff, i32t);
        let mix_i = s.m.bin(done, Bin::Xor, status, inst_idx);
        let mix_i = s.m.bin(done, Bin::Xor, mix_i, inst_id);
        let mix_i = s.m.bin(done, Bin::Xor, mix_i, geom_idx);
        let mix_i = s.m.bin(done, Bin::Xor, mix_i, prim_idx);
        let mix_i = s.m.bin(done, Bin::Xor, mix_i, contrib);
        let mix_i = s.m.bin(done, Bin::Xor, mix_i, ff32);

        let sum_f = s.m.bin(done, Bin::Add, t, u);
        let sum_f = s.m.bin(done, Bin::Add, sum_f, v);
        let sum_f = s.m.bin(done, Bin::Add, sum_f, m00);
        let sum_f = s.m.bin(done, Bin::Add, sum_f, w00);
        let sum_bits = s.m.cast(done, Cast::Bitcast, sum_f, i32t);

        let void = s.t.void;
        let mask_xy = s.m.i8(3);
        let align4 = s.m.i32(4);
        let undef = s.m.undef(i32t);
        s.op(
            done,
            "rawBufferStore.i32",
            Attr::NoUnwind,
            void,
            140,
            &[out_uav, zero_i32, undef, mix_i, sum_bits, undef, undef, mask_xy, align4],
        );
        s.m.terminate(done, Term::Ret);

        let mut container = s.finish();
        assert!(!container.is_empty());
        if let Some(path) = Validator::default_path() {
            let mut validator = Validator::load(Some(&path)).expect("load dxil.dll");
            validator
                .validate(&mut container)
                .expect("DXIL 1.6 RayQuery compute shader must pass dxil.dll validation");
        }
    }
}
