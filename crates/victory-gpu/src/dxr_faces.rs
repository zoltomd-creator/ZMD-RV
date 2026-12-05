//! Native DXR GPU face-normal pool (`VICTORY_NATIVE_DXR_FACE_POOL=1`).
//!
//! Supplies real object-space geometric triangle face normals for RT shaders
//! that inspect hit triangle vertices (`6d7f` T0–T5, `XDXR_GetHitTriangleVertexPositions`)
//! so all 54/54 traces can run natively on DXR 1.1 `RayQuery` and unlock Stage C
//! (`VICTORY_NATIVE_DXR_SKIP_XBOX_BUILDER=1`).
//!
//! Layout of `SLOT_RT_META` (`4 MiB` VRAM `DEFAULT` buffer, `RT_META_DWORDS` = 1M dwords):
//! - Dwords `0..64` (`RT_META_TLAS_SLOTS = 16`, 4 dwords each):
//!   `[tlas_title_va_lo, tlas_title_va_hi, inst_table_dw_off, inst_count]`
//! - Dword `64` (`RT_META_FACES_CAP_DW`): total dwords in `SLOT_RT_FACES` (for shader clamping).
//! - Dwords `68..524_356` (`524,288` dwords = 2 MiB): sequential ring of TLAS instance
//!   tables (`inst_table[instance_index] = blas_geom_base_dw`, 0 if missing).
//! - Dwords `524_356..1_048_576` (~2 MiB): free-list sub-allocated BLAS geometry tables
//!   (`[geom_count, tri_base_dw_0, tri_base_dw_1, ...]`).
//!
//! Layout of `SLOT_RT_FACES` (default `64 MiB` VRAM `DEFAULT` buffer, `VICTORY_NATIVE_DXR_FACE_POOL_MB`):
//! - Dword `0`: reserved fallback `0x0000_0000` (decodes to exact unit `(0, 0, 1)`).
//! - Dwords `1..cap`: packed `snorm16x2` octahedral object-space unit face normals
//!   (`normalize(cross(v1 - v0, v2 - v0))`), 1 dword per triangle.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use victory_shader::emit::{RT_META_DWORDS, RT_META_FACES_CAP_DW, RT_META_TLAS_SLOTS};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT,
    D3D12_RAYTRACING_GEOMETRY_DESC, D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    D3D12_RESOURCE_STATES, D3D12_SHADER_BYTECODE, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12Device,
    ID3D12PipelineState, ID3D12Resource, ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::s;

use crate::dxr::TitleInstanceDesc;

const INST_RING_BASE_DW: u32 = 68;
const INST_RING_LEN_DW: u32 = 524_288; // 2 MiB
const GEOM_POOL_BASE_DW: u32 = INST_RING_BASE_DW + INST_RING_LEN_DW;
const GEOM_POOL_LEN_DW: u32 = RT_META_DWORDS - GEOM_POOL_BASE_DW;
/// Number of TLAS builds to wait before reusing freed face-pool / geom-table ranges.
const RETIRE_EPOCHS: u64 = 64;

const COMPUTE_FACE_NORMALS_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=8, b0), SRV(t0), SRV(t1), SRV(t2), UAV(u0)"

cbuffer Params : register(b0) {
    uint triCount;
    uint dstDwordOff;
    uint vbByteOff;
    uint vbStride;
    uint vbFmt;
    uint ibByteOff;
    uint ibFmt;
    uint hasXform;
};

ByteAddressBuffer vb : register(t0);
ByteAddressBuffer ib : register(t1);
ByteAddressBuffer xf : register(t2);
RWByteAddressBuffer dst : register(u0);

uint load_u16_at(ByteAddressBuffer buf, uint byteOff) {
    uint aligned = byteOff & ~3u;
    uint shift = (byteOff & 2u) * 8u;
    return (buf.Load(aligned) >> shift) & 0xFFFFu;
}

float unpack_snorm16(uint u) {
    int s = (int)(u << 16u) >> 16;
    return max((float)s / 32767.0f, -1.0f);
}

float3 load_vertex(uint idx) {
    uint off = vbByteOff + idx * vbStride;
    float3 p = float3(0.0f, 0.0f, 0.0f);
    if (vbFmt == 6u || vbFmt == 2u) {
        // R32G32B32_FLOAT (6) or R32G32B32A32_FLOAT (2)
        p = asfloat(vb.Load3(off));
    } else if (vbFmt == 10u) {
        // R16G16B16A16_FLOAT (10)
        uint2 w = vb.Load2(off);
        p = float3(f16tof32(w.x & 0xFFFFu), f16tof32(w.x >> 16u), f16tof32(w.y & 0xFFFFu));
    } else if (vbFmt == 13u) {
        // R16G16B16A16_SNORM (13)
        uint2 w = vb.Load2(off);
        p = float3(unpack_snorm16(w.x & 0xFFFFu), unpack_snorm16(w.x >> 16u), unpack_snorm16(w.y & 0xFFFFu));
    } else if (vbFmt == 16u) {
        // R32G32_FLOAT (16)
        p = float3(asfloat(vb.Load2(off)), 0.0f);
    } else if (vbFmt == 34u) {
        // R16G16_FLOAT (34)
        uint w = vb.Load(off);
        p = float3(f16tof32(w & 0xFFFFu), f16tof32(w >> 16u), 0.0f);
    } else if (vbFmt == 37u) {
        // R16G16_SNORM (37)
        uint w = vb.Load(off);
        p = float3(unpack_snorm16(w & 0xFFFFu), unpack_snorm16(w >> 16u), 0.0f);
    }
    if (hasXform != 0u) {
        float4 r0 = asfloat(xf.Load4(0u));
        float4 r1 = asfloat(xf.Load4(16u));
        float4 r2 = asfloat(xf.Load4(32u));
        p = float3(dot(r0.xyz, p) + r0.w, dot(r1.xyz, p) + r1.w, dot(r2.xyz, p) + r2.w);
    }
    return p;
}

uint load_index(uint k) {
    if (ibFmt == 42u) {
        return ib.Load(ibByteOff + k * 4u);
    } else if (ibFmt == 57u) {
        return load_u16_at(ib, ibByteOff + k * 2u);
    }
    return k;
}

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 dtid : SV_DispatchThreadID) {
    uint tri = dtid.x;
    if (tri >= triCount) return;
    uint i0 = load_index(tri * 3u);
    uint i1 = load_index(tri * 3u + 1u);
    uint i2 = load_index(tri * 3u + 2u);
    float3 v0 = load_vertex(i0);
    float3 v1 = load_vertex(i1);
    float3 v2 = load_vertex(i2);
    float3 n = cross(v1 - v0, v2 - v0);
    float len2 = dot(n, n);
    n = (len2 > 1e-24f) ? (n * rsqrt(len2)) : float3(0.0f, 0.0f, 1.0f);
    float sum = abs(n.x) + abs(n.y) + abs(n.z);
    float2 oct = n.xy / max(sum, 1e-12f);
    if (n.z < 0.0f) {
        float2 s = float2(oct.x >= 0.0f ? 1.0f : -1.0f, oct.y >= 0.0f ? 1.0f : -1.0f);
        oct = (1.0f - abs(oct.yx)) * s;
    }
    int ix = clamp((int)round(oct.x * 32767.0f), -32767, 32767);
    int iy = clamp((int)round(oct.y * 32767.0f), -32767, 32767);
    uint packed = ((uint)(ix & 0xFFFF)) | (((uint)(iy & 0xFFFF)) << 16u);
    dst.Store((dstDwordOff + tri) * 4u, packed);
}
"#;

/// Whether the native DXR face-normal pool is enabled (`VICTORY_NATIVE_DXR_FACE_POOL=1`
/// or implicitly when `VICTORY_RAYQUERY_FACE_POOL=1`).
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_NATIVE_DXR_FACE_POOL").is_some_and(|v| v == "1")
            || victory_shader::rayquery_face_pool()
    })
}

fn pool_dwords() -> u32 {
    static DW: OnceLock<u32> = OnceLock::new();
    *DW.get_or_init(|| {
        let mb = std::env::var("VICTORY_NATIVE_DXR_FACE_POOL_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(64)
            .clamp(16, 256);
        mb << 18 // mb * 1024 * 1024 / 4
    })
}

struct FacePipeline {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 root signatures and pipeline states are immutable and thread-safe.
unsafe impl Send for FacePipeline {}
unsafe impl Sync for FacePipeline {}

static PIPELINE: OnceLock<Option<FacePipeline>> = OnceLock::new();

fn pipeline(device: &ID3D12Device) -> Option<&'static FacePipeline> {
    PIPELINE
        .get_or_init(|| {
            let code = crate::host::compile(COMPUTE_FACE_NORMALS_HLSL, s!("main"), s!("cs_5_1"))
                .map_err(|e| tracing::error!(error = %e, "native DXR faces: failed to compile normal shader"))
                .ok()?;
            // SAFETY: valid DXBC with embedded root signature.
            unsafe {
                let root: ID3D12RootSignature = device.CreateRootSignature(0, &code).ok()?;
                let pso: ID3D12PipelineState = device
                    .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(&root),
                        CS: D3D12_SHADER_BYTECODE {
                            pShaderBytecode: code.as_ptr().cast(),
                            BytecodeLength: code.len(),
                        },
                        ..Default::default()
                    })
                    .ok()?;
                tracing::info!("native DXR face-normal compute shader compiled (VICTORY_NATIVE_DXR_FACE_POOL=1)");
                Some(FacePipeline { root, pso })
            }
        })
        .as_ref()
}

/// Simple sorted coalescing free-list over a `u32` dword range.
struct FreeList {
    free: Vec<(u32, u32)>,
}

impl FreeList {
    fn new(start: u32, len: u32) -> Self {
        Self { free: vec![(start, len)] }
    }

    fn alloc(&mut self, len: u32) -> Option<u32> {
        if len == 0 {
            return Some(0);
        }
        let idx = self.free.iter().position(|&(_, l)| l >= len)?;
        let (off, avail) = self.free[idx];
        if avail == len {
            self.free.remove(idx);
        } else {
            self.free[idx] = (off + len, avail - len);
        }
        Some(off)
    }

    fn free(&mut self, off: u32, len: u32) {
        if len == 0 {
            return;
        }
        let pos = self.free.partition_point(|&(o, _)| o < off);
        self.free.insert(pos, (off, len));
        if pos + 1 < self.free.len() && self.free[pos].0 + self.free[pos].1 == self.free[pos + 1].0 {
            self.free[pos].1 += self.free[pos + 1].1;
            self.free.remove(pos + 1);
        }
        if pos > 0 && self.free[pos - 1].0 + self.free[pos - 1].1 == self.free[pos].0 {
            self.free[pos - 1].1 += self.free[pos].1;
            self.free.remove(pos);
        }
    }
}

struct BlasFaces {
    geom_base_dw: u32,
    geom_len_dw: u32,
    tri_base_dw: u32,
    tri_len_dw: u32,
}

struct RetiredSlice {
    epoch: u64,
    geom_base_dw: u32,
    geom_len_dw: u32,
    tri_base_dw: u32,
    tri_len_dw: u32,
}

struct FacePool {
    meta_buf: ID3D12Resource,
    meta_va: u64,
    faces_buf: ID3D12Resource,
    faces_va: u64,
    faces_cap_dw: u32,
    cap_written: bool,
    tlas_slots: [u64; RT_META_TLAS_SLOTS as usize],
    inst_ring_cursor: u32,
    geom_alloc: FreeList,
    tri_alloc: FreeList,
    blas: HashMap<u64, BlasFaces>,
    retired: VecDeque<RetiredSlice>,
    tlas_epoch: u64,
    stats_blas: u64,
    stats_tris: u64,
    stats_alloc_fail: u64,
}

// SAFETY: guarded by global Mutex.
unsafe impl Send for FacePool {}

static POOL: Mutex<Option<FacePool>> = Mutex::new(None);
/// Cached GPU VAs `[meta_va, faces_va]` for lock-free reads from `draw.rs`.
static CACHED_VAS: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

fn create_default_buffer(device: &ID3D12Device, bytes: u64, uav: bool) -> windows::core::Result<(ID3D12Resource, u64)> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: if uav { D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS } else { Default::default() },
        ..Default::default()
    };
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: standard committed DEFAULT buffer creation.
    unsafe {
        device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            None,
            &mut res,
        )?;
        let r = res.ok_or_else(windows::core::Error::empty)?;
        let va = r.GetGPUVirtualAddress();
        Ok((r, va))
    }
}

fn ensure_pool<'a>(guard: &'a mut Option<FacePool>, device: &ID3D12Device) -> Option<&'a mut FacePool> {
    if guard.is_none() {
        let meta_bytes = u64::from(RT_META_DWORDS) * 4;
        let faces_dw = pool_dwords();
        let faces_bytes = u64::from(faces_dw) * 4;
        let (meta_buf, meta_va) = create_default_buffer(device, meta_bytes, false)
            .map_err(|e| tracing::warn!(error = %e, "native DXR faces: failed to allocate meta buffer"))
            .ok()?;
        let (faces_buf, faces_va) = create_default_buffer(device, faces_bytes, true)
            .map_err(|e| tracing::warn!(error = %e, "native DXR faces: failed to allocate face pool"))
            .ok()?;
        CACHED_VAS[0].store(meta_va, std::sync::atomic::Ordering::Release);
        CACHED_VAS[1].store(faces_va, std::sync::atomic::Ordering::Release);
        tracing::info!(
            meta_mb = meta_bytes >> 20,
            faces_mb = faces_bytes >> 20,
            max_tris = faces_dw - 1,
            "native DXR face-normal pool allocated (VICTORY_NATIVE_DXR_FACE_POOL=1)"
        );
        *guard = Some(FacePool {
            meta_buf,
            meta_va,
            faces_buf,
            faces_va,
            faces_cap_dw: faces_dw,
            cap_written: false,
            tlas_slots: [0; RT_META_TLAS_SLOTS as usize],
            inst_ring_cursor: 0,
            geom_alloc: FreeList::new(GEOM_POOL_BASE_DW, GEOM_POOL_LEN_DW),
            tri_alloc: FreeList::new(1, faces_dw - 1), // dword 0 reserved as (0,0,1)
            blas: HashMap::new(),
            retired: VecDeque::new(),
            tlas_epoch: 0,
            stats_blas: 0,
            stats_tris: 0,
            stats_alloc_fail: 0,
        });
    }
    guard.as_mut()
}

/// Returns `(meta_gpu_va, faces_gpu_va)` for binding `SLOT_RT_META` and `SLOT_RT_FACES`
/// in `draw.rs` (allocates lazily via `device` if not yet initialized).
pub(crate) fn root_vas(device: &ID3D12Device) -> Option<(u64, u64)> {
    let m = CACHED_VAS[0].load(std::sync::atomic::Ordering::Acquire);
    let f = CACHED_VAS[1].load(std::sync::atomic::Ordering::Acquire);
    if m != 0 && f != 0 {
        return Some((m, f));
    }
    let mut guard = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let pool = ensure_pool(&mut guard, device)?;
    Some((pool.meta_va, pool.faces_va))
}

fn transition(list: &crate::host::HostList, res: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) {
    let barrier = crate::host::transition(res, before, after);
    // SAFETY: list is open and `res` is kept alive by the global pool.
    unsafe { list.list.barriers(&[barrier]) };
}

fn copy_dwords_to_meta(list: &crate::host::HostList, meta_buf: &ID3D12Resource, dst_dw: u32, dwords: &[u32]) {
    if dwords.is_empty() {
        return;
    }
    let bytes = (dwords.len() * 4) as u64;
    let Some((src_res, src_gpu, src_ptr)) = list.scratch_held(bytes) else {
        return;
    };
    // SAFETY: `src_res` is a live upload buffer and `src_ptr` has `bytes` available.
    unsafe {
        let src_off = src_gpu.saturating_sub(src_res.GetGPUVirtualAddress());
        std::ptr::copy_nonoverlapping(dwords.as_ptr().cast::<u8>(), src_ptr, bytes as usize);
        (&*list.list).CopyBufferRegion(meta_buf, u64::from(dst_dw) * 4, &src_res, src_off, bytes);
    }
}

/// Computes and stores exact geometric face normals for every triangle geometry
/// of a BLAS right after `dxr_unpack` has transitioned unpacked buffers to SRV.
/// Returns `true` if compute pipeline state was touched on `list`.
pub(crate) fn record_blas_faces(
    device: &ID3D12Device,
    list: &crate::host::HostList,
    blas_title_va: u64,
    geoms: &[D3D12_RAYTRACING_GEOMETRY_DESC],
) -> bool {
    if !enabled() || blas_title_va == 0 || geoms.is_empty() {
        return false;
    }
    let Some(pipe) = pipeline(device) else {
        return false;
    };
    let mut tri_counts: Vec<u32> = Vec::with_capacity(geoms.len());
    let mut total_tris: u32 = 0;
    for g in geoms {
        let tc = if g.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
            // SAFETY: union variant checked via `g.Type`.
            let t = unsafe { &g.Anonymous.Triangles };
            if t.IndexCount > 0 {
                t.IndexCount / 3
            } else {
                t.VertexCount / 3
            }
        } else {
            0
        };
        tri_counts.push(tc);
        total_tris = total_tris.saturating_add(tc);
    }
    if total_tris == 0 {
        return false;
    }

    let geom_len_dw = (geoms.len() as u32) + 1;
    let (meta_buf, faces_buf, faces_va, geom_base_dw, tri_base_dw, write_cap, geom_unchanged) = {
        let mut guard = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pool) = ensure_pool(&mut guard, device) else {
            return false;
        };
        // Drain slices retired long enough ago.
        let now = pool.tlas_epoch;
        while pool.retired.front().is_some_and(|r| now.saturating_sub(r.epoch) >= RETIRE_EPOCHS) {
            let r = pool.retired.pop_front().unwrap();
            pool.geom_alloc.free(r.geom_base_dw, r.geom_len_dw);
            pool.tri_alloc.free(r.tri_base_dw, r.tri_len_dw);
        }
        // Reuse exact existing allocation on in-place BLAS refit if sizes match!
        let (geom_base_dw, tri_base_dw, reused) = if let Some(existing) = pool.blas.get(&blas_title_va)
            && existing.geom_len_dw == geom_len_dw
            && existing.tri_len_dw == total_tris
        {
            (existing.geom_base_dw, existing.tri_base_dw, true)
        } else {
            let Some(gb) = pool.geom_alloc.alloc(geom_len_dw) else {
                pool.stats_alloc_fail += 1;
                return false;
            };
            let Some(tb) = pool.tri_alloc.alloc(total_tris) else {
                pool.geom_alloc.free(gb, geom_len_dw);
                pool.stats_alloc_fail += 1;
                return false;
            };
            if let Some(old) = pool.blas.insert(
                blas_title_va,
                BlasFaces {
                    geom_base_dw: gb,
                    geom_len_dw,
                    tri_base_dw: tb,
                    tri_len_dw: total_tris,
                },
            ) && !pool.blas.values().any(|b| b.geom_base_dw == old.geom_base_dw)
            {
                pool.retired.push_back(RetiredSlice {
                    epoch: now,
                    geom_base_dw: old.geom_base_dw,
                    geom_len_dw: old.geom_len_dw,
                    tri_base_dw: old.tri_base_dw,
                    tri_len_dw: old.tri_len_dw,
                });
            }
            (gb, tb, false)
        };
        pool.stats_blas += 1;
        pool.stats_tris += u64::from(total_tris);
        let cap = if !pool.cap_written {
            pool.cap_written = true;
            Some(pool.faces_cap_dw)
        } else {
            None
        };
        (
            pool.meta_buf.clone(),
            pool.faces_buf.clone(),
            pool.faces_va,
            geom_base_dw,
            tri_base_dw,
            cap,
            reused,
        )
    };

    list.time_tag("dxr_faces");

    // Build geom table: [geom_count, tri_off_0, tri_off_1, ...]
    let mut geom_table = Vec::with_capacity(geom_len_dw as usize);
    geom_table.push(geoms.len() as u32);
    let mut tri_cursor = tri_base_dw;

    transition(list, &faces_buf, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    let raw = &*list.list;
    // SAFETY: valid root signature, PSO, and GPU VAs kept alive on `list`.
    unsafe {
        raw.SetComputeRootSignature(&pipe.root);
        raw.SetPipelineState(&pipe.pso);
        raw.SetComputeRootUnorderedAccessView(4, faces_va);
    }

    for (g, &tc) in geoms.iter().zip(&tri_counts) {
        if tc == 0 || g.Type != D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
            geom_table.push(0); // dword 0 fallback (0,0,1)
            continue;
        }
        // SAFETY: union variant checked above.
        let t = unsafe { &g.Anonymous.Triangles };
        let vb_va = t.VertexBuffer.StartAddress;
        if vb_va == 0 {
            geom_table.push(0);
            continue;
        }
        geom_table.push(tri_cursor);
        let vb_aligned = vb_va & !3;
        let vb_off = (vb_va & 3) as u32;
        let ib_fmt = t.IndexFormat.0 as u32;
        let (ib_aligned, ib_off) = if ib_fmt != 0 && t.IndexBuffer != 0 {
            (t.IndexBuffer & !3, (t.IndexBuffer & 3) as u32)
        } else {
            (vb_aligned, 0)
        };
        let (xf_aligned, has_xf) = if t.Transform3x4 != 0 {
            (t.Transform3x4 & !3, 1u32)
        } else {
            (vb_aligned, 0u32)
        };
        let params: [u32; 8] = [
            tc,
            tri_cursor,
            vb_off,
            t.VertexBuffer.StrideInBytes as u32,
            t.VertexFormat.0 as u32,
            ib_off,
            ib_fmt,
            has_xf,
        ];
        // SAFETY: all SRV/UAV VAs are valid and 4-byte aligned.
        unsafe {
            raw.SetComputeRoot32BitConstants(0, 8, params.as_ptr().cast(), 0);
            raw.SetComputeRootShaderResourceView(1, vb_aligned);
            raw.SetComputeRootShaderResourceView(2, ib_aligned);
            raw.SetComputeRootShaderResourceView(3, xf_aligned);
            raw.Dispatch(tc.div_ceil(64), 1, 1);
        }
        tri_cursor += tc;
    }

    // UAV -> SRV transition already orders and flushes UAV writes for subsequent SRV reads.
    transition(list, &faces_buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);

    // On in-place BLAS refits (`geom_unchanged`), the geometry table in `meta_buf`
    // is already populated at `geom_base_dw`: skip 2 GPU transitions + CopyBufferRegion.
    if !geom_unchanged || write_cap.is_some() {
        transition(list, &meta_buf, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
        if let Some(cap) = write_cap {
            copy_dwords_to_meta(list, &meta_buf, RT_META_FACES_CAP_DW, &[cap]);
        }
        if !geom_unchanged {
            copy_dwords_to_meta(list, &meta_buf, geom_base_dw, &geom_table);
        }
        transition(list, &meta_buf, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
    }

    true
}

/// Records the TLAS instance -> `blas_geom_base_dw` table into `SLOT_RT_META`
/// using GPU-ordered `CopyBufferRegion` inside `execute_tlas_build`.
pub(crate) fn record_tlas_instances(
    device: &ID3D12Device,
    list: &crate::host::HostList,
    tlas_title_va: u64,
    src_descs: &[TitleInstanceDesc],
) {
    if !enabled() || tlas_title_va == 0 {
        return;
    }
    let inst_count = src_descs.len() as u32;
    let (meta_buf, slot_idx, inst_off_dw, inst_table, write_cap) = {
        let mut guard = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pool) = ensure_pool(&mut guard, device) else {
            return;
        };
        pool.tlas_epoch = pool.tlas_epoch.wrapping_add(1);
        let slot = if let Some(i) = pool.tlas_slots.iter().position(|&va| va == tlas_title_va) {
            i
        } else if let Some(i) = pool.tlas_slots.iter().position(|&va| va == 0) {
            pool.tlas_slots[i] = tlas_title_va;
            i
        } else {
            let i = (pool.tlas_epoch as usize) % (RT_META_TLAS_SLOTS as usize);
            pool.tlas_slots[i] = tlas_title_va;
            i
        };
        let count_clamped = inst_count.min(INST_RING_LEN_DW);
        if pool.inst_ring_cursor + count_clamped > INST_RING_LEN_DW {
            pool.inst_ring_cursor = 0;
        }
        let off_dw = INST_RING_BASE_DW + pool.inst_ring_cursor;
        pool.inst_ring_cursor += count_clamped;
        let mut table = Vec::with_capacity(count_clamped as usize);
        for inst in src_descs.iter().take(count_clamped as usize) {
            let gbase = if inst.acceleration_structure != 0 {
                pool.blas.get(&inst.acceleration_structure).map_or(0, |b| b.geom_base_dw)
            } else {
                0
            };
            table.push(gbase);
        }
        let cap = if !pool.cap_written {
            pool.cap_written = true;
            Some(pool.faces_cap_dw)
        } else {
            None
        };
        (pool.meta_buf.clone(), slot as u32, off_dw, table, cap)
    };

    let header: [u32; 4] = [
        tlas_title_va as u32,
        (tlas_title_va >> 32) as u32,
        inst_off_dw,
        inst_table.len() as u32,
    ];
    transition(list, &meta_buf, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
    if let Some(cap) = write_cap {
        copy_dwords_to_meta(list, &meta_buf, RT_META_FACES_CAP_DW, &[cap]);
    }
    copy_dwords_to_meta(list, &meta_buf, inst_off_dw, &inst_table);
    copy_dwords_to_meta(list, &meta_buf, slot_idx * 4, &header);
    transition(list, &meta_buf, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
}

/// Aliases face-pool metadata when a BLAS is copied/compacted to a new title VA.
pub(crate) fn copy_blas(source_va: u64, dest_va: u64) {
    if !enabled() || source_va == 0 || dest_va == 0 || source_va == dest_va {
        return;
    }
    let mut guard = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pool) = guard.as_mut() else {
        return;
    };
    let Some(src) = pool.blas.get(&source_va) else {
        return;
    };
    let cloned = BlasFaces {
        geom_base_dw: src.geom_base_dw,
        geom_len_dw: src.geom_len_dw,
        tri_base_dw: src.tri_base_dw,
        tri_len_dw: src.tri_len_dw,
    };
    let epoch = pool.tlas_epoch;
    if let Some(old) = pool.blas.insert(dest_va, cloned)
        && !pool.blas.values().any(|b| b.geom_base_dw == old.geom_base_dw)
    {
        pool.retired.push_back(RetiredSlice {
            epoch,
            geom_base_dw: old.geom_base_dw,
            geom_len_dw: old.geom_len_dw,
            tri_base_dw: old.tri_base_dw,
            tri_len_dw: old.tri_len_dw,
        });
    }
}

/// Retires a swept BLAS's face-pool and geometry-table slices behind `RETIRE_EPOCHS`.
pub(crate) fn release_blas(blas_title_va: u64) {
    if !enabled() {
        return;
    }
    let mut guard = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pool) = guard.as_mut() else {
        return;
    };
    let epoch = pool.tlas_epoch;
    if let Some(old) = pool.blas.remove(&blas_title_va)
        && !pool.blas.values().any(|b| b.geom_base_dw == old.geom_base_dw)
    {
        pool.retired.push_back(RetiredSlice {
            epoch,
            geom_base_dw: old.geom_base_dw,
            geom_len_dw: old.geom_len_dw,
            tri_base_dw: old.tri_base_dw,
            tri_len_dw: old.tri_len_dw,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::FreeList;

    #[test]
    fn freelist_alloc_and_coalesce() {
        let mut fl = FreeList::new(1, 100);
        let a = fl.alloc(30).unwrap();
        let b = fl.alloc(40).unwrap();
        let c = fl.alloc(30).unwrap();
        assert_eq!((a, b, c), (1, 31, 71));
        assert_eq!(fl.alloc(1), None);
        fl.free(b, 40);
        fl.free(a, 30);
        fl.free(c, 30);
        assert_eq!(fl.free, vec![(1, 100)]);
    }
}
