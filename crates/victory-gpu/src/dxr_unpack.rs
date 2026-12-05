//! GPU compute unpackers for Xbox-proprietary DXR geometry encodings
//! (`VICTORY_NATIVE_DXR=1`).
//!
//! Disassembly of `XboxBvhBuilder.dll` (`LeafRehydration` + `LoadTriangles`)
//! revealed two custom console encodings that PC D3D12 DXR cannot read directly:
//!
//! 1. **`VertexFormat = 16` (`DXGI_FORMAT_R32G32_FLOAT`)**: quantized 3D
//!    positions packed into 8 bytes (`24/24/16-bit`), with a 32-byte
//!    `(offset[3], axisMode, scale[3])` header immediately *before*
//!    `VertexBuffer.StartAddress` (`VB - 32`).
//! 2. **`IndexFormat = 53` (`DXGI_FORMAT_R16_TYPELESS`)**: a block-compressed
//!    triangle index stream with `StrideInBytes & 0x8000` indicating a triangle
//!    winding swap (`i0 <-> i2`).
//!
//! Before building a native PC DXR BLAS, this module dispatches tiny root-SRV /
//! root-UAV compute shaders (`cs_5_1`) into a dedicated per-`HostList` scratch
//! ring to unpack `vf=16` into standard `R32G32B32_FLOAT` (`vf=6`, stride 12)
//! and `if=53` into standard `R32_UINT` (`if=42`, 12 bytes/triangle), preserving
//! exact triangle order and winding so `PrimitiveIndex`, barycentrics, and front
//! face match the console.

use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_SHADER_BYTECODE, ID3D12Device, ID3D12PipelineState,
    ID3D12RootSignature,
};
use windows::core::s;

use crate::dxr::{TitleGeometryDesc, TitleGeometryKind, align_as_size, normalize_vertex_stride};

const UNPACK_VF16_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), UAV(u0)"
ByteAddressBuffer src : register(t0);
RWByteAddressBuffer dst : register(u0);
cbuffer Params : register(b0) {
    uint vertexCount;
    uint stride;
    uint _pad0;
    uint _pad1;
};

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint tid : SV_DispatchThreadID) {
    if (tid >= vertexCount) return;
    float3 off = asfloat(src.Load3(0));
    uint axisMode = src.Load(12);
    float3 scale = asfloat(src.Load3(16));
    uint2 v = src.Load2(32 + tid * stride);
    uint lo = v.x;
    uint hi = v.y;
    uint A = (lo >> 8) & 0xFFFFFFu;
    uint B = ((hi & 0xFFFFu) << 8) | (lo & 0xFFu);
    uint C = hi >> 16;
    float a = (float)A * scale.x + off.x;
    float b = (float)B * scale.y + off.y;
    float c = (float)C * scale.z + off.z;
    float3 pos = (axisMode == 0u) ? float3(c, b, a)
               : (axisMode == 1u) ? float3(b, c, a)
                                  : float3(a, b, c);
    if (!all(isfinite(pos))) pos = float3(0.0, 0.0, 0.0);
    dst.Store3(tid * 12u, asuint(pos));
}
"#;

const UNPACK_IF53_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=5, b0), SRV(t0), UAV(u0)"
ByteAddressBuffer ib : register(t0);
RWByteAddressBuffer dst : register(u0);
cbuffer Params : register(b0) {
    uint triCount;
    uint flipWinding;
    uint ibByteOff;
    uint maxVertex;
    uint ibBytes;
};

uint load_u32(uint byteAt) {
    uint off = ibByteOff + byteAt;
    uint aligned = off & ~3u;
    if (aligned + 4u > ibBytes) return 0u;
    uint shift = (off & 3u) * 8u;
    uint w0 = ib.Load(aligned);
    if (shift == 0u) return w0;
    if (aligned + 8u > ibBytes) return w0 >> shift;
    uint w1 = ib.Load(aligned + 4u);
    return (w0 >> shift) | (w1 << (32u - shift));
}

uint load_u16(uint byteAt) {
    uint off = ibByteOff + byteAt;
    uint aligned = off & ~3u;
    if (aligned + 4u > ibBytes) return 0u;
    uint shift = (off & 3u) * 8u;
    uint w0 = ib.Load(aligned);
    if (shift <= 16u) return (w0 >> shift) & 0xFFFFu;
    if (aligned + 8u > ibBytes) return (w0 >> shift) & 0xFFFFu;
    uint w1 = ib.Load(aligned + 4u);
    return ((w0 >> shift) | (w1 << (32u - shift))) & 0xFFFFu;
}

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint tri : SV_DispatchThreadID) {
    if (tri >= triCount) return;
    uint h0 = load_u32(0u);
    uint h1 = load_u32(4u);
    uint triTable = 12u + 16u * (h0 & 0x1FFFFu);
    uint T = load_u32(triTable + 4u * tri);
    uint blk = T >> 21;
    uint b0 = load_u32(12u + 16u * blk);
    uint b1 = load_u32(16u + 16u * blk);
    uint base = (((b0 >> 14) & 1u) << 16) | (b1 & 0xFFFFu);
    uint pool = triTable + 4u * h1;
    uint l0 = T & 0x7Fu;
    uint l1 = (T >> 7) & 0x7Fu;
    uint l2 = (T >> 14) & 0x7Fu;
    uint i0 = load_u16(pool + 2u * (base + l0));
    uint i1 = load_u16(pool + 2u * (base + l1));
    uint i2 = load_u16(pool + 2u * (base + l2));
    if (flipWinding != 0u) {
        uint tmp = i0;
        i0 = i2;
        i2 = tmp;
    }
    if (maxVertex > 0u) {
        uint last = maxVertex - 1u;
        i0 = min(i0, last);
        i1 = min(i1, last);
        i2 = min(i2, last);
    }
    dst.Store3(tri * 12u, uint3(i0, i1, i2));
}
"#;

pub(crate) struct UnpackPipelines {
    vf16_root: ID3D12RootSignature,
    vf16_pso: ID3D12PipelineState,
    if53_root: ID3D12RootSignature,
    if53_pso: ID3D12PipelineState,
}

// SAFETY: D3D12 root signatures and pipeline states are immutable and free-threaded.
unsafe impl Send for UnpackPipelines {}
unsafe impl Sync for UnpackPipelines {}

static PIPELINES: OnceLock<Option<UnpackPipelines>> = OnceLock::new();

fn build_compute_pso(
    device: &ID3D12Device,
    hlsl: &str,
) -> windows::core::Result<(ID3D12RootSignature, ID3D12PipelineState)> {
    let code = crate::host::compile(hlsl, s!("main"), s!("cs_5_1"))?;
    // SAFETY: `code` is valid DXBC with an embedded root signature.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &code)?;
        let pso: ID3D12PipelineState =
            device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })?;
        Ok((root, pso))
    }
}

pub(crate) fn pipelines(device: &ID3D12Device) -> Option<&'static UnpackPipelines> {
    PIPELINES
        .get_or_init(|| {
            let (vf16_root, vf16_pso) = match build_compute_pso(device, UNPACK_VF16_HLSL) {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!(error = %e, "native DXR: failed to compile vf=16 unpack shader");
                    return None;
                }
            };
            let (if53_root, if53_pso) = match build_compute_pso(device, UNPACK_IF53_HLSL) {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!(error = %e, "native DXR: failed to compile if=53 unpack shader");
                    return None;
                }
            };
            tracing::info!("native DXR geometry unpack shaders compiled (vf=16, if=53)");
            Some(UnpackPipelines {
                vf16_root,
                vf16_pso,
                if53_root,
                if53_pso,
            })
        })
        .as_ref()
}

/// Computes the total byte size of unpacked output buffers needed for all
/// geometries in a single BLAS (256-byte aligned per allocation).
pub(crate) fn total_unpack_output_bytes(geometries: &[TitleGeometryDesc]) -> u64 {
    let mut total = 0u64;
    for g in geometries {
        if let TitleGeometryKind::Triangles {
            vertex_format,
            index_format,
            vertex_count,
            index_count,
            vertex_buffer_va,
            index_buffer_va,
            ..
        } = g.kind
        {
            if vertex_count > 0 && vertex_buffer_va != 0 && vertex_format == 16 {
                total = total.saturating_add(align_as_size(u64::from(vertex_count) * 12));
            }
            if vertex_count > 0 && index_count >= 3 && index_buffer_va != 0 && index_format == 53 {
                let tris = u64::from(index_count / 3);
                total = total.saturating_add(align_as_size(tris * 12));
            }
        }
    }
    total
}

/// Computes the byte span of an `IndexFormat = 53` compressed index stream
/// given its header words `(h0, h1)` and block header array (`16` bytes each).
pub(crate) fn if53_span_from_headers(
    h0: u32,
    h1: u32,
    blocks: &[[u32; 4]],
    tri_count: u32,
) -> Option<u64> {
    let num_blocks = u64::from(h0 & 0x1FFFF);
    let tri_table = 12u64.checked_add(num_blocks.checked_mul(16)?)?;
    let tri_end = tri_table.checked_add(u64::from(tri_count).checked_mul(4)?)?;
    let pool = tri_table.checked_add(u64::from(h1).checked_mul(4)?)?;
    let mut max_base = 0u64;
    for blk in blocks {
        let base = u64::from((((blk[0] >> 14) & 1) << 16) | (blk[1] & 0xFFFF));
        if base > max_base {
            max_base = base;
        }
    }
    let pool_end = pool.checked_add(max_base.checked_add(128)?.checked_mul(2)?)?;
    Some(tri_end.max(pool_end))
}

/// Reads the `if=53` header and block descriptors from title memory to compute
/// the exact input byte span required for `shadow.refresh` / fallback copy.
pub(crate) fn if53_buffer_bytes(ib_va: u64, tri_count: u32) -> Option<u64> {
    if ib_va == 0 || tri_count == 0 {
        return None;
    }
    let mut hdr = [0u32; 3];
    if !crate::host::copy_mapped(hdr.as_mut_ptr().cast(), ib_va as *const u8, 12, false) {
        return None;
    }
    let num_blocks = (hdr[0] & 0x1FFFF) as usize;
    if num_blocks > 65536 {
        return None;
    }
    let mut blocks = vec![[0u32; 4]; num_blocks];
    if num_blocks > 0
        && !crate::host::copy_mapped(
            blocks.as_mut_ptr().cast(),
            ib_va.wrapping_add(12) as *const u8,
            num_blocks * 16,
            false,
        )
    {
        return None;
    }
    if53_span_from_headers(hdr[0], hdr[1], &blocks, tri_count)
}

/// Dispatches `UNPACK_VF16_HLSL` on `list`, reading the 32-byte header +
/// quantized vertices from `src_header_gpu_va` and writing `vertex_count`
/// `R32G32B32_FLOAT` vertices to `dst_gpu_va`.
pub(crate) fn dispatch_vf16(
    pipes: &UnpackPipelines,
    list: &crate::host::HostList,
    src_header_gpu_va: u64,
    dst_gpu_va: u64,
    vertex_count: u32,
    raw_stride: u64,
) {
    let stride = normalize_vertex_stride(raw_stride) as u32;
    let params = [vertex_count, stride, 0u32, 0u32];
    let groups = vertex_count.div_ceil(64);
    // SAFETY: `list` is open; root signature, PSO, and GPU VAs are live and kept.
    unsafe {
        let l = &*list.list;
        l.SetComputeRootSignature(&pipes.vf16_root);
        l.SetPipelineState(&pipes.vf16_pso);
        l.SetComputeRoot32BitConstants(0, 4, params.as_ptr().cast(), 0);
        l.SetComputeRootShaderResourceView(1, src_header_gpu_va);
        l.SetComputeRootUnorderedAccessView(2, dst_gpu_va);
        l.Dispatch(groups, 1, 1);
    }
}

/// Dispatches `UNPACK_IF53_HLSL` on `list`, reading the compressed index stream
/// from `src_aligned_gpu_va + ib_byte_off` and writing `tri_count * 3`
/// `R32_UINT` indices to `dst_gpu_va`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_if53(
    pipes: &UnpackPipelines,
    list: &crate::host::HostList,
    src_aligned_gpu_va: u64,
    ib_byte_off: u32,
    ib_total_bytes: u32,
    dst_gpu_va: u64,
    tri_count: u32,
    flip_winding: bool,
    vertex_count: u32,
) {
    let params = [
        tri_count,
        u32::from(flip_winding),
        ib_byte_off,
        vertex_count,
        ib_total_bytes,
    ];
    let groups = tri_count.div_ceil(64);
    // SAFETY: `list` is open; root signature, PSO, and GPU VAs are live and kept.
    unsafe {
        let l = &*list.list;
        l.SetComputeRootSignature(&pipes.if53_root);
        l.SetPipelineState(&pipes.if53_pso);
        l.SetComputeRoot32BitConstants(0, 5, params.as_ptr().cast(), 0);
        l.SetComputeRootShaderResourceView(1, src_aligned_gpu_va);
        l.SetComputeRootUnorderedAccessView(2, dst_gpu_va);
        l.Dispatch(groups, 1, 1);
    }
}

/// Pure-Rust reference decoder for one `vf=16` quantized 3D vertex (matches
/// `UNPACK_VF16_HLSL` and `XboxBvhBuilder.dll` `LeafRehydration` / `LoadTriangles`).
#[cfg(test)]
pub(crate) fn decode_vf16_vertex(header: &[u8; 32], lo: u32, hi: u32) -> [f32; 3] {
    let f = |at: usize| f32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
    let off = [f(0), f(4), f(8)];
    let axis_mode = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
    let scale = [f(16), f(20), f(24)];

    let a_q = (lo >> 8) & 0x00FF_FFFF;
    let b_q = ((hi & 0xFFFF) << 8) | (lo & 0xFF);
    let c_q = hi >> 16;

    let a = (a_q as f32) * scale[0] + off[0];
    let b = (b_q as f32) * scale[1] + off[1];
    let c = (c_q as f32) * scale[2] + off[2];
    match axis_mode {
        0 => [c, b, a],
        1 => [b, c, a],
        _ => [a, b, c],
    }
}

/// Pure-Rust reference decoder for one `if=53` compressed triangle (matches
/// `UNPACK_IF53_HLSL` and `XboxBvhBuilder.dll` `LeafRehydration` / `LoadTriangles`).
#[cfg(test)]
pub(crate) fn decode_if53_triangle(ib: &[u8], tri: u32, flip_winding: bool) -> Option<[u32; 3]> {
    let u32_at = |at: usize| -> Option<u32> {
        let s = ib.get(at..at + 4)?;
        Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    };
    let u16_at = |at: usize| -> Option<u32> {
        let s = ib.get(at..at + 2)?;
        Some(u32::from(u16::from_le_bytes([s[0], s[1]])))
    };

    let h0 = u32_at(0)?;
    let h1 = u32_at(4)?;
    let tri_table = 12usize + 16 * ((h0 & 0x1FFFF) as usize);
    let t = u32_at(tri_table + 4 * tri as usize)?;
    let blk = (t >> 21) as usize;
    let b0 = u32_at(12 + 16 * blk)?;
    let b1 = u32_at(16 + 16 * blk)?;
    let base = ((((b0 >> 14) & 1) << 16) | (b1 & 0xFFFF)) as usize;
    let pool = tri_table + 4 * h1 as usize;
    let l0 = (t & 0x7F) as usize;
    let l1 = ((t >> 7) & 0x7F) as usize;
    let l2 = ((t >> 14) & 0x7F) as usize;
    let i0 = u16_at(pool + 2 * (base + l0))?;
    let i1 = u16_at(pool + 2 * (base + l1))?;
    let i2 = u16_at(pool + 2 * (base + l2))?;
    Some(if flip_winding { [i2, i1, i0] } else { [i0, i1, i2] })
}

#[cfg(test)]
mod tests {
    use super::{decode_if53_triangle, decode_vf16_vertex, if53_span_from_headers};

    #[test]
    fn decode_vf16_vertex_unpacks_24_24_16_and_axis_modes() {
        let make_hdr = |axis: u32| -> [u8; 32] {
            let mut h = [0u8; 32];
            h[0..4].copy_from_slice(&1.0f32.to_le_bytes());
            h[4..8].copy_from_slice(&2.0f32.to_le_bytes());
            h[8..12].copy_from_slice(&3.0f32.to_le_bytes());
            h[12..16].copy_from_slice(&axis.to_le_bytes());
            h[16..20].copy_from_slice(&0.5f32.to_le_bytes());
            h[20..24].copy_from_slice(&0.25f32.to_le_bytes());
            h[24..28].copy_from_slice(&2.0f32.to_le_bytes());
            h
        };
        // A = 10, B = (0x0001 << 8) | 0x04 = 260, C = 5
        let lo = (10u32 << 8) | 0x04;
        let hi = (5u32 << 16) | 0x0001;
        // a = 10*0.5 + 1 = 6.0, b = 260*0.25 + 2 = 67.0, c = 5*2 + 3 = 13.0
        assert_eq!(decode_vf16_vertex(&make_hdr(0), lo, hi), [13.0, 67.0, 6.0]);
        assert_eq!(decode_vf16_vertex(&make_hdr(1), lo, hi), [67.0, 13.0, 6.0]);
        assert_eq!(decode_vf16_vertex(&make_hdr(2), lo, hi), [6.0, 67.0, 13.0]);
    }

    #[test]
    fn decode_vf16_live_quad_sample_forms_planar_rectangle() {
        // Real captured dwords from live game rehydrate sample (15:22:06.133).
        let mut h = [0u8; 32];
        h[12..16].copy_from_slice(&2u32.to_le_bytes());
        h[16..20].copy_from_slice(&1.0f32.to_le_bytes());
        h[20..24].copy_from_slice(&1.0f32.to_le_bytes());
        h[24..28].copy_from_slice(&1.0f32.to_le_bytes());
        let v0 = decode_vf16_vertex(&h, 0xcaa59ad4, 0x6d2b00bb);
        let v1 = decode_vf16_vertex(&h, 0xcaa59ad4, 0xa6a700bb);
        let v2 = decode_vf16_vertex(&h, 0xcac172f5, 0xa6a7413c);
        let v3 = decode_vf16_vertex(&h, 0xcac172f5, 0x6d2b413c);
        assert_eq!(v0[0], v1[0]);
        assert_eq!(v0[1], v1[1]);
        assert_eq!(v1[2], v2[2]);
        assert_eq!(v2[0], v3[0]);
        assert_eq!(v2[1], v3[1]);
        assert_eq!(v3[2], v0[2]);
    }

    #[test]
    fn decode_if53_triangle_handles_blocks_and_winding_flip() {
        // 1 block, h1 = 1 triangle, base = 2, pool indices [10, 20, 30, 40, 50]
        let mut ib = Vec::new();
        ib.extend_from_slice(&1u32.to_le_bytes()); // h0: 1 block
        ib.extend_from_slice(&1u32.to_le_bytes()); // h1: 1 tri
        ib.extend_from_slice(&0u32.to_le_bytes()); // h2
        // block 0 at offset 12..28: b0=0, b1=2 (base=2)
        ib.extend_from_slice(&0u32.to_le_bytes());
        ib.extend_from_slice(&2u32.to_le_bytes());
        ib.extend_from_slice(&0u32.to_le_bytes());
        ib.extend_from_slice(&0u32.to_le_bytes());
        // triTable at offset 28: blk=0, l0=0, l1=1, l2=2
        let t = 0u32 | (1u32 << 7) | (2u32 << 14);
        ib.extend_from_slice(&t.to_le_bytes());
        // pool at offset 32: u16 array
        for v in [10u16, 20, 30, 40, 50] {
            ib.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(decode_if53_triangle(&ib, 0, false), Some([30, 40, 50]));
        assert_eq!(decode_if53_triangle(&ib, 0, true), Some([50, 40, 30]));
        assert_eq!(if53_span_from_headers(1, 1, &[[0, 2, 0, 0]], 1), Some(32 + (2 + 128) * 2));
    }
}
