//! Native PC D3D12 DXR 1.1 acceleration structure support (`VICTORY_NATIVE_DXR=1`).
//!
//! Phase 1 foundation:
//! - Probes `D3D12_FEATURE_D3D12_OPTIONS5::RaytracingTier` (requires Tier 1.1
//!   for inline `RayQuery` in shaders) and `ID3D12Device5`.
//! - Translates Xbox D3D12.X geometry and instance descriptions to host PC
//!   GPU virtual addresses.
//! - Manages a registry mapping title acceleration-structure VAs to native
//!   host `D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE` buffers and
//!   a reusable scratch buffer pool.
//!
//! Off by default (`VICTORY_NATIVE_DXR` unset or `0`).

use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC,
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0, D3D12_CPU_DESCRIPTOR_HANDLE,
    D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING, D3D12_ELEMENTS_LAYOUT_ARRAY,
    D3D12_FEATURE_D3D12_OPTIONS5, D3D12_FEATURE_DATA_D3D12_OPTIONS5,
    D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_READBACK,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_MINIMIZE_MEMORY,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_DESERIALIZE,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_SERIALIZE,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_VISUALIZATION_DECODE_FOR_TOOLS,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL, D3D12_RAYTRACING_GEOMETRY_AABBS_DESC,
    D3D12_RAYTRACING_GEOMETRY_DESC, D3D12_RAYTRACING_GEOMETRY_DESC_0,
    D3D12_RAYTRACING_GEOMETRY_FLAGS, D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC,
    D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
    D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES, D3D12_RAYTRACING_TIER_1_0,
    D3D12_RAYTRACING_TIER_1_1, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
    D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_UAV, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_COPY_SOURCE,
    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    D3D12_RESOURCE_UAV_BARRIER,
    D3D12_SHADER_RESOURCE_VIEW_DESC, D3D12_SHADER_RESOURCE_VIEW_DESC_0,
    D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT, D3D12_WRITEBUFFERIMMEDIATE_PARAMETER,
    ID3D12Device, ID3D12Device5, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::core::Interface;

/// Required D3D12 alignment for acceleration-structure and scratch buffers
/// (`D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BYTE_ALIGNMENT`).
pub const AS_BYTE_ALIGNMENT: u64 = 256;

/// Default per-list scratch ring capacity (16 MiB) so hundreds of BLAS builds
/// on one list sub-allocate distinct slices and run in parallel without
/// serializing behind per-BLAS UAV barriers. Each `HostList` exclusively owns
/// its scratch buffer until `HostList::reset()` recycles it to the spare pool.
const DEFAULT_SCRATCH_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum spare scratch buffers retained across list resets.
const MAX_SPARE_SCRATCH_BUFFERS: usize = 8;

/// Whether rehydrated static BLASes should build with `PREFER_FAST_BUILD`
/// instead of Xbox's `PREFER_FAST_TRACE | MINIMIZE_MEMORY` (`0x14`) so large
/// frame-1 streaming batches (400+ meshes) stay well under Windows' 10s TDR
/// (`VICTORY_NATIVE_DXR_FAST_BUILD`, default on; `=0` keeps title flags).
fn fast_build_rehydrate() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NATIVE_DXR_FAST_BUILD").is_none_or(|v| v != "0"))
}

/// `VICTORY_NATIVE_DXR_FAST_TLAS=1` (default off): builds dynamic per-frame
/// TLASes with `PREFER_FAST_BUILD` instead of `PREFER_FAST_TRACE` to reduce
/// per-frame TLAS build GPU cost.
fn fast_build_tlas() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NATIVE_DXR_FAST_TLAS").is_some_and(|v| v == "1"))
}

/// `VICTORY_NATIVE_DXR_COMPACT=1`: compacts static native BLASes
/// (postbuild size readback, two-phase swap, deferred release). Default off.
fn compact_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NATIVE_DXR_COMPACT").is_some_and(|v| v == "1"))
}

/// `VICTORY_NATIVE_DXR_BORN_RELEASE` (default on; `0` disables): when checking
/// whether a swapped-out BLAS buffer can be retired, ignore dormant TLASes
/// whose last recorded build occurred strictly before that BLAS buffer was
/// allocated (such a TLAS cannot hold its GPU VA). Prevents a single rarely
/// rebuilt TLAS from pinning gigabytes of post-compaction BLAS buffers.
fn born_release_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_NATIVE_DXR_BORN_RELEASE")
            .is_none_or(|v| v != "0" && v != "off")
    })
}

/// Optional `VICTORY_NATIVE_DXR_SWEEP_TLAS=<N>`: sweeps native BLASes not
/// referenced by any TLAS for `N` TLAS builds (default `1200`; `0` disables).
fn sweep_tlas_age() -> u64 {
    static AGE: OnceLock<u64> = OnceLock::new();
    *AGE.get_or_init(|| {
        std::env::var("VICTORY_NATIVE_DXR_SWEEP_TLAS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(1200)
    })
}

/// Pure threshold check for stale-BLAS sweeping.
pub const fn is_stale_blas(current_epoch: u64, last_seen: u64, max_age: u64) -> bool {
    max_age > 0 && current_epoch.saturating_sub(last_seen) >= max_age
}

/// Optional `VICTORY_NATIVE_DXR_ONLY_VF6=1`: skips non-`R32G32B32_FLOAT`
/// geometries (i.e. `vf=16`) to bisect `vf=16` NaN/format hangs.
fn only_vf6() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_NATIVE_DXR_ONLY_VF6"))
}

/// Optional `VICTORY_NATIVE_DXR_MAX_BLAS=<N>`: caps total native BLAS builds
/// for binary-searching a specific hanging build.
fn max_blas_limit() -> u64 {
    static LIM: OnceLock<u64> = OnceLock::new();
    *LIM.get_or_init(|| {
        std::env::var("VICTORY_NATIVE_DXR_MAX_BLAS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(u64::MAX)
    })
}

/// Optional comma-separated skip filter (`VICTORY_NATIVE_DXR_SKIP=blas,rehydrate,tlas,copy`)
/// for Stage A bisection.
fn skip_mask() -> u8 {
    static MASK: OnceLock<u8> = OnceLock::new();
    *MASK.get_or_init(|| {
        let Ok(val) = std::env::var("VICTORY_NATIVE_DXR_SKIP") else {
            return 0;
        };
        let mut m = 0u8;
        for tok in val.split(',').map(|s| s.trim().to_ascii_lowercase()) {
            match tok.as_str() {
                "blas" => m |= 1,
                "rehydrate" => m |= 2,
                "tlas" => m |= 4,
                "copy" => m |= 8,
                _ => {}
            }
        }
        m
    })
}

/// Host DXR capability tier recorded at device creation.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DxrTier {
    /// Not probed yet or unsupported.
    Unsupported = 0,
    /// DXR 1.0 (`DispatchRays` only, no inline `RayQuery`).
    Tier1_0 = 1,
    /// DXR 1.1+ (inline `RayQuery` supported — required for `VICTORY_NATIVE_DXR=1`).
    Tier1_1 = 2,
}

static PROBED_TIER: AtomicU8 = AtomicU8::new(DxrTier::Unsupported as u8);

/// Whether `VICTORY_NATIVE_DXR=1` is requested by the user.
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_NATIVE_DXR"))
}

/// Host DXR tier detected on the active D3D12 device.
pub fn tier() -> DxrTier {
    match PROBED_TIER.load(Ordering::Relaxed) {
        2 => DxrTier::Tier1_1,
        1 => DxrTier::Tier1_0,
        _ => DxrTier::Unsupported,
    }
}

/// Whether native DXR is both requested (`VICTORY_NATIVE_DXR=1`) and supported
/// by the host GPU (DXR Tier 1.1+).
pub fn active() -> bool {
    enabled() && tier() == DxrTier::Tier1_1
}

/// Probes host D3D12 DXR support during device creation and records the tier.
pub(crate) fn probe_device(device: &ID3D12Device) -> DxrTier {
    let mut opts = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: `CheckFeatureSupport` writes `opts` when given its exact size.
    let ok = unsafe {
        device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS5,
                (&raw mut opts).cast(),
                size_of_val(&opts) as u32,
            )
            .is_ok()
    };
    let has_device5 = device.cast::<ID3D12Device5>().is_ok();
    let detected = if !ok || !has_device5 {
        DxrTier::Unsupported
    } else if opts.RaytracingTier.0 >= D3D12_RAYTRACING_TIER_1_1.0 {
        DxrTier::Tier1_1
    } else if opts.RaytracingTier.0 >= D3D12_RAYTRACING_TIER_1_0.0 {
        DxrTier::Tier1_0
    } else {
        DxrTier::Unsupported
    };
    PROBED_TIER.store(detected as u8, Ordering::Relaxed);

    if enabled() {
        if detected == DxrTier::Tier1_1 {
            tracing::info!(
                tier = ?detected,
                raw_tier = opts.RaytracingTier.0,
                "native PC DXR 1.1 capability detected (VICTORY_NATIVE_DXR=1)"
            );
        } else {
            tracing::warn!(
                tier = ?detected,
                raw_tier = opts.RaytracingTier.0,
                has_device5,
                "VICTORY_NATIVE_DXR=1 requested, but host GPU lacks DXR Tier 1.1; staying on software BVH"
            );
        }
    }
    detected
}

/// Standard PC D3D12 build-flag mask (`ALLOW_UPDATE` .. `PERFORM_UPDATE`).
/// Strips Xbox-only bits such as `D3D12XBOX_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_DEHYDRATE`
/// (`0x4000_0000`).
pub const PC_BUILD_FLAGS_MASK: u32 = 0x3F;

/// Strips Xbox-only build flags so the value is valid for PC D3D12 DXR.
pub const fn sanitize_build_flags(
    flags: u32,
) -> D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS {
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS((flags & PC_BUILD_FLAGS_MASK) as i32)
}

/// Translates a title `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE` to
/// its PC D3D12 equivalent. Returns `None` for Xbox-only deprecated compress
/// modes (`0x8000_0005`, `0x8000_0006`) or unknown values.
pub const fn translate_copy_mode(
    mode: u32,
) -> Option<D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE> {
    match mode {
        0 => Some(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE),
        1 => Some(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT),
        2 => Some(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_VISUALIZATION_DECODE_FOR_TOOLS),
        3 => Some(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_SERIALIZE),
        4 => Some(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_DESERIALIZE),
        _ => None,
    }
}

/// Mask applied to `TitleInstanceDesc::contribution_and_flags` to keep all 24
/// bits of `InstanceContributionToHitGroupIndex` and PC's 4 `InstanceFlags`
/// bits (`0x0F`), stripping Xbox-only `TAPU4/TAPU16` bits (`0x40`/`0x80`/`0xC0`,
/// `d3d12_xs.h:24615-24617`).
pub const PC_INSTANCE_CONTRIB_AND_FLAGS_MASK: u32 = 0x0FFF_FFFF;

/// Normalizes an Xbox triangle `IndexFormat` for PC D3D12 DXR.
///
/// Xbox titles frequently pass `DXGI_FORMAT_R16_TYPELESS` (`53`) or
/// `DXGI_FORMAT_R32_TYPELESS` (`39`); PC D3D12 DXR strictly requires
/// `R16_UINT` (`57`), `R32_UINT` (`42`), or `UNKNOWN` (`0`, mandatory when
/// `index_count == 0 || index_buffer_va == 0`).
pub const fn normalize_index_format(
    dxgi_format: u32,
    index_count: u32,
    index_buffer_va: u64,
) -> Option<u32> {
    if index_count == 0 || index_buffer_va == 0 {
        return Some(0); // DXGI_FORMAT_UNKNOWN
    }
    match dxgi_format {
        57 | 53 => Some(57), // R16_UINT | R16_TYPELESS -> R16_UINT
        42 | 39 => Some(42), // R32_UINT | R32_TYPELESS -> R32_UINT
        0 => Some(0),
        _ => None,
    }
}

/// Normalizes an Xbox triangle `VertexFormat` to one of the PC D3D12 DXR
/// supported position formats.
pub const fn normalize_vertex_format(dxgi_format: u32) -> Option<u32> {
    match dxgi_format {
        6 | 5 => Some(6),    // R32G32B32_FLOAT | TYPELESS
        16 | 15 => Some(16), // R32G32_FLOAT | TYPELESS
        10 | 9 => Some(10),  // R16G16B16A16_FLOAT | TYPELESS
        34 | 33 => Some(34), // R16G16_FLOAT | TYPELESS
        13 => Some(13),      // R16G16B16A16_SNORM
        37 => Some(37),      // R16G16_SNORM
        _ => None,
    }
}

/// Normalizes an Xbox `VertexBuffer.StrideInBytes`.
///
/// The title passes bit 15 (`0x8000`) set on some 8-byte quantized/packed
/// `vf=16` streams (`stride = 32776 = 0x8008`). Passing 32,776 bytes to PC
/// DXR reads out-of-bounds VRAM 32 KB apart and blows up SAH build times;
/// stripping `0x8000` recovers the true 8-byte stride.
pub const fn normalize_vertex_stride(stride: u64) -> u64 {
    if stride >= 0x8000 && stride < 0x1_0000 {
        stride & 0x7FFF
    } else {
        stride
    }
}

/// Required byte alignment of `VertexBuffer.StartAddress` / `StrideInBytes`
/// for a normalized DXR vertex format.
pub const fn vertex_format_align(dxgi_format: u32) -> u64 {
    match dxgi_format {
        6 | 5 | 16 | 15 => 4,
        10 | 9 | 34 | 33 | 13 | 37 => 2,
        _ => 4,
    }
}

/// Byte size of one index element for standard DXR index `DXGI_FORMAT` values
/// (including Xbox typeless forms `53` and `39`).
pub const fn index_format_bytes(dxgi_format: u32) -> u64 {
    match dxgi_format {
        57 | 53 => 2, // DXGI_FORMAT_R16_UINT / R16_TYPELESS
        42 | 39 => 4, // DXGI_FORMAT_R32_UINT / R32_TYPELESS
        _ => 0,
    }
}

/// Byte size of one vertex position element for DXR-supported `DXGI_FORMAT` values.
pub const fn vertex_format_bytes(dxgi_format: u32) -> u64 {
    match dxgi_format {
        6 => 12,          // R32G32B32_FLOAT
        10 | 11 | 13 => 8, // R16G16B16A16_FLOAT / UNORM / SNORM
        16 => 8,          // R32G32_FLOAT
        24 | 28 | 31 | 34 | 35 | 37 => 4, // R10G10B10A2 / R8G8B8A8 / R16G16
        49 | 51 => 2,     // R8G8
        _ => 12,          // conservative fallback
    }
}

/// Minimal byte spans touched by a [`TitleGeometryDesc`], used to refresh
/// `shadow.rs` buffers before recording a native BLAS build.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GeometrySpans {
    pub vertex_or_aabb: Option<(u64, u64)>,
    pub index: Option<(u64, u64)>,
    pub transform: Option<(u64, u64)>,
}

/// Computes the `(title_va, byte_len)` spans referenced by `title`.
pub const fn geometry_buffer_spans(title: &TitleGeometryDesc) -> GeometrySpans {
    match title.kind {
        TitleGeometryKind::Triangles {
            transform_va,
            index_format,
            vertex_format,
            index_count,
            vertex_count,
            index_buffer_va,
            vertex_buffer_va,
            vertex_stride,
        } => {
            let vertex_or_aabb = if vertex_count > 0 && vertex_buffer_va != 0 {
                let elem = vertex_format_bytes(vertex_format);
                let stride = normalize_vertex_stride(vertex_stride);
                let len = (vertex_count as u64 - 1)
                    .saturating_mul(stride)
                    .saturating_add(elem);
                Some((vertex_buffer_va, len))
            } else {
                None
            };
            let index = if index_count > 0 && index_buffer_va != 0 {
                let elem = index_format_bytes(index_format);
                let len = (index_count as u64).saturating_mul(if elem == 0 { 4 } else { elem });
                Some((index_buffer_va, len))
            } else {
                None
            };
            let transform = if transform_va != 0 {
                Some((transform_va, 48)) // float[3][4]
            } else {
                None
            };
            GeometrySpans {
                vertex_or_aabb,
                index,
                transform,
            }
        }
        TitleGeometryKind::Aabbs {
            count,
            aabbs_va,
            stride,
        } => {
            let vertex_or_aabb = if count > 0 && aabbs_va != 0 {
                let len = (count - 1).saturating_mul(stride).saturating_add(24);
                Some((aabbs_va, len))
            } else {
                None
            };
            GeometrySpans {
                vertex_or_aabb,
                index: None,
                transform: None,
            }
        }
    }
}

/// Rounds a byte size up to [`AS_BYTE_ALIGNMENT`] (256 bytes, minimum 256).
pub const fn align_as_size(bytes: u64) -> u64 {
    let min = if bytes == 0 { AS_BYTE_ALIGNMENT } else { bytes };
    let rem = min % AS_BYTE_ALIGNMENT;
    if rem == 0 {
        min
    } else {
        min.saturating_add(AS_BYTE_ALIGNMENT - rem)
    }
}

/// Chooses the required scratch buffer size for an initial build or in-place
/// refit/update, aligned to [`AS_BYTE_ALIGNMENT`].
pub const fn choose_scratch_size(build_scratch: u64, update_scratch: u64, is_update: bool) -> u64 {
    let raw = if is_update { update_scratch } else { build_scratch };
    align_as_size(raw)
}

/// Acceleration-structure level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsKind {
    Blas,
    Tlas,
}

/// Title-side triangle or AABB geometry description decoded from
/// `D3D12_RAYTRACING_GEOMETRY_DESC` in `XboxBvhBuilder.dll`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleGeometryKind {
    Triangles {
        transform_va: u64,
        index_format: u32,
        vertex_format: u32,
        index_count: u32,
        vertex_count: u32,
        index_buffer_va: u64,
        vertex_buffer_va: u64,
        vertex_stride: u64,
    },
    Aabbs {
        count: u64,
        aabbs_va: u64,
        stride: u64,
    },
}

/// Title-side geometry description ready for VA translation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TitleGeometryDesc {
    pub flags: u32,
    pub kind: TitleGeometryKind,
}

/// Translates a title [`TitleGeometryDesc`] into a host
/// [`D3D12_RAYTRACING_GEOMETRY_DESC`] by resolving each non-zero title VA to a
/// host GPU VA. Returns `None` if any required buffer VA fails to resolve.
#[allow(dead_code)]
pub fn translate_geometry_desc(
    title: &TitleGeometryDesc,
    mut resolve_va: impl FnMut(u64) -> Option<u64>,
) -> Option<D3D12_RAYTRACING_GEOMETRY_DESC> {
    let flags = D3D12_RAYTRACING_GEOMETRY_FLAGS(title.flags as i32);
    match title.kind {
        TitleGeometryKind::Triangles {
            transform_va,
            index_format,
            vertex_format,
            index_count,
            vertex_count,
            index_buffer_va,
            vertex_buffer_va,
            vertex_stride,
        } => {
            let norm_vf = normalize_vertex_format(vertex_format)?;
            let has_verts = vertex_count > 0;
            let norm_if = if has_verts {
                normalize_index_format(index_format, index_count, index_buffer_va)?
            } else {
                0
            };
            let host_vb = if has_verts {
                resolve_va(vertex_buffer_va)?
            } else {
                0
            };
            let host_ib = if has_verts && index_count > 0 && index_buffer_va != 0 {
                resolve_va(index_buffer_va)?
            } else {
                0
            };
            let host_xform = if has_verts && transform_va != 0 {
                resolve_va(transform_va)?
            } else {
                0
            };
            Some(D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: flags,
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        Transform3x4: host_xform,
                        IndexFormat: DXGI_FORMAT(norm_if as i32),
                        VertexFormat: DXGI_FORMAT(norm_vf as i32),
                        IndexCount: if host_ib != 0 { index_count } else { 0 },
                        VertexCount: vertex_count,
                        IndexBuffer: host_ib,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: host_vb,
                            StrideInBytes: normalize_vertex_stride(vertex_stride),
                        },
                    },
                },
            })
        }
        TitleGeometryKind::Aabbs {
            count,
            aabbs_va,
            stride,
        } => {
            let host_aabbs = if count > 0 {
                resolve_va(aabbs_va)?
            } else {
                0
            };
            Some(D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
                Flags: flags,
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    AABBs: D3D12_RAYTRACING_GEOMETRY_AABBS_DESC {
                        AABBCount: count,
                        AABBs: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: host_aabbs,
                            StrideInBytes: stride,
                        },
                    },
                },
            })
        }
    }
}

/// Binary layout of `D3D12_RAYTRACING_INSTANCE_DESC` (64 bytes, identical on
/// Xbox D3D12.X and PC D3D12).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TitleInstanceDesc {
    pub transform: [f32; 12],
    /// Low 24 bits: `InstanceID`, high 8 bits: `InstanceMask`.
    pub instance_id_and_mask: u32,
    /// Low 24 bits: `InstanceContributionToHitGroupIndex`, high 8 bits: `Flags`.
    pub contribution_and_flags: u32,
    /// Title BLAS VA on input; rewritten to host BLAS GPU VA on output.
    pub acceleration_structure: u64,
}

const _: () = assert!(size_of::<TitleInstanceDesc>() == 64);

/// Summary of instance-buffer VA remapping for a TLAS build.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemapStats {
    pub mapped: u32,
    pub null_inactive: u32,
    pub missing: u32,
}

/// Rewrites each instance's `acceleration_structure` title VA to its registered
/// host BLAS GPU VA. Null (`0`) instances stay `0` (inactive per D3D12 spec);
/// unresolved non-zero BLAS VAs are zeroed so the host TLAS build remains valid
/// while counted in [`RemapStats::missing`].
#[allow(dead_code)]
pub fn remap_instance_descs(
    src: &[TitleInstanceDesc],
    mut lookup_blas: impl FnMut(u64) -> Option<u64>,
    out: &mut Vec<TitleInstanceDesc>,
) -> RemapStats {
    out.clear();
    out.reserve(src.len());
    let mut stats = RemapStats::default();
    for inst in src {
        let mut translated = *inst;
        translated.contribution_and_flags &= PC_INSTANCE_CONTRIB_AND_FLAGS_MASK;
        if inst.acceleration_structure == 0 {
            stats.null_inactive += 1;
        } else if let Some(host_va) = lookup_blas(inst.acceleration_structure) {
            translated.acceleration_structure = host_va;
            stats.mapped += 1;
        } else {
            translated.acceleration_structure = 0;
            stats.missing += 1;
        }
        out.push(translated);
    }
    stats
}

/// A native host D3D12 acceleration structure backing a title BVH address.
#[allow(dead_code)]
pub struct NativeAs {
    pub resource: ID3D12Resource,
    pub gpu_va: u64,
    pub size: u64,
    pub kind: AsKind,
    pub allow_update: bool,
    pub generation: u64,
    pub last_seen_tlas: u64,
    /// Bumped (from a registry-global counter) on every `ensure()` of this VA.
    pub build_serial: u64,
    /// TLAS epoch at the last `ensure()`.
    pub build_epoch: u64,
    /// BLAS built with `ALLOW_COMPACTION` and not yet compacted.
    pub compactable: bool,
    pub compacted: bool,
    /// A size query found no worthwhile saving; do not query again until rebuilt.
    pub compact_declined: bool,
    /// BLAS picked for a compaction batch whose GPU size query / `COMPACT`
    /// copy may still read it: `ensure()` must not rebuild it in place (it
    /// reallocates instead). Cleared on swap, decline or drop; a copy that
    /// timed out unconfirmed keeps it until the next rebuild reallocates.
    pub compact_pending: bool,
    /// TLAS only: registry `move_serial` of the last *recorded* build (used to
    /// decide whether an update source may still point at moved BLASes).
    pub move_serial_recorded: u64,
    /// TLAS only: registry `move_serial` of the last build whose list has
    /// *completed* on the GPU (see [`TlasTicket`]); old BLASes are released
    /// against this. New entries start at the current `move_serial`.
    pub move_serial_confirmed: u64,
    /// BLAS only: `tlas_epoch` when the current `resource` buffer was first
    /// placed in the registry; any TLAS with `tlas_max_epoch < born_epoch`
    /// never saw this buffer's GPU VA.
    pub born_epoch: u64,
    /// TLAS only: highest `tlas_epoch` at which this TLAS was recorded (or
    /// copied from a source TLAS).
    pub tlas_max_epoch: u64,
}

/// Committed buffers round up to 64 KiB in VRAM, so smaller BLASes gain nothing.
pub const COMPACT_MIN_BYTES: u64 = 64 * 1024;
/// A BLAS must have been built at least this many TLAS epochs ago to be sized.
pub const COMPACT_MIN_AGE_EPOCHS: u64 = 4;

/// Inputs of the compaction eligibility test (see [`is_compact_eligible`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct CompactInfo {
    pub is_blas: bool,
    pub compactable: bool,
    pub compacted: bool,
    pub declined: bool,
    pub pending: bool,
    pub size: u64,
    pub build_epoch: u64,
    pub last_seen_tlas: u64,
}

/// Pure candidate test: compactable, not done/declined/pending, bigger than
/// 64 KiB, built >= 4 TLAS epochs ago and referenced by a TLAS since that build.
pub const fn is_compact_eligible(info: &CompactInfo, now_epoch: u64) -> bool {
    info.is_blas
        && info.compactable
        && !info.compacted
        && !info.declined
        && !info.pending
        && info.size > COMPACT_MIN_BYTES
        && now_epoch.saturating_sub(info.build_epoch) >= COMPACT_MIN_AGE_EPOCHS
        && info.last_seen_tlas > info.build_epoch
}

const fn align_64k(bytes: u64) -> u64 {
    bytes.saturating_add(65535) & !65535
}

/// Pure size test: a real result, <= 0.9 x the current size, and a real saving
/// once both are rounded to the 64 KiB committed-buffer granularity.
pub const fn should_compact(compacted: u64, size: u64) -> bool {
    if compacted == 0 || compacted == u64::MAX || compacted > size {
        return false;
    }
    let aligned = align_as_size(compacted);
    (aligned as u128) * 10 <= (size as u128) * 9 && align_64k(compacted) < align_64k(size)
}

/// Pure readiness check of the readback size slots (`u64::MAX` = not written).
pub fn slots_ready(slots: &[u64]) -> bool {
    !slots.is_empty() && slots.iter().all(|&s| s != u64::MAX)
}

/// Pure release test for a swapped-out BLAS tagged with move serial `tag`:
/// every registered TLAS has a *completed* build at/after the swap and no TLAS
/// build recorded before it is still in flight (`floor` = [`release_floor`]).
/// `None` (no TLAS registered, none in flight) means nothing can point at it.
/// There is deliberately no age fallback: a TLAS the title built once and
/// keeps tracing would otherwise be left pointing at freed memory.
pub const fn deferred_release_ready(tag: u64, floor: Option<u64>) -> bool {
    match floor {
        Some(min) => tag <= min,
        None => true,
    }
}

/// Pure: with compaction on, replacing a BLAS buffer (reallocation in
/// `ensure`, for a rebuild, a copy destination, a compacted or pending entry)
/// is a *move*: TLASes recorded or built against the old address may still
/// be traced, so the old buffer goes through the release floor instead of
/// being freed with the list that reallocated it. Off: unchanged behaviour.
pub const fn realloc_is_move(compact_on: bool, old_is_blas: bool) -> bool {
    compact_on && old_is_blas
}

/// A BLAS buffer replaced by an `ensure` reallocation while compaction is on,
/// tagged with the `move_serial` bump of that move (see [`realloc_is_move`]).
pub struct MovedBlas {
    pub move_serial: u64,
    pub born_epoch: u64,
    pub size: u64,
    pub resource: ID3D12Resource,
}

/// Minimum of the TLAS confirmed serials and the in-flight TLAS build serials.
pub const fn release_floor(min_confirmed: Option<u64>, min_inflight: Option<u64>) -> Option<u64> {
    match (min_confirmed, min_inflight) {
        (Some(a), Some(b)) => Some(if a < b { a } else { b }),
        (Some(a), None) => Some(a),
        (None, b) => b,
    }
}

/// Release floor for a BLAS buffer born at `born_epoch`: only TLASes whose last
/// recorded build occurred at or after `born_epoch` could ever reference it.
pub fn release_floor_for_born(
    born_epoch: u64,
    tlas_epoch_and_confirmed: &[(u64, u64)],
    min_inflight: Option<u64>,
) -> Option<u64> {
    let confirmed = min_serial(
        tlas_epoch_and_confirmed
            .iter()
            .filter(|&&(max_epoch, _)| max_epoch >= born_epoch)
            .map(|&(_, confirmed)| confirmed),
    );
    release_floor(confirmed, min_inflight)
}

/// Minimum of a set of serials (`None` when empty).
pub fn min_serial(serials: impl Iterator<Item = u64>) -> Option<u64> {
    serials.min()
}

/// Multiset of `move_serial`s captured by TLAS builds that are recorded (or
/// being recorded) but whose list has not completed or been discarded yet.
#[derive(Default)]
pub struct InflightSerials(std::collections::BTreeMap<u64, u32>);

impl InflightSerials {
    pub fn add(&mut self, serial: u64) {
        *self.0.entry(serial).or_insert(0) += 1;
    }

    pub fn remove(&mut self, serial: u64) {
        if let std::collections::btree_map::Entry::Occupied(mut e) = self.0.entry(serial) {
            *e.get_mut() -= 1;
            if *e.get() == 0 {
                e.remove();
            }
        }
    }

    pub fn min(&self) -> Option<u64> {
        self.0.keys().next().copied()
    }

    pub fn len(&self) -> usize {
        self.0.values().map(|&c| c as usize).sum()
    }
}

/// Outcome of a [`TlasTicket`], queued for the next registry drain.
struct TicketDone {
    tlas_va: u64,
    generation: u64,
    serial: u64,
    completed: bool,
}

/// Leaf lock (nothing else is taken while it is held): tickets dropped
/// anywhere, under any other lock, only push here.
static TICKET_DONE: Mutex<Vec<TicketDone>> = Mutex::new(Vec::new());

/// One native TLAS build recorded against BLAS addresses of `move_serial`
/// `serial`. Registered in the registry's in-flight set at remap time (same
/// lock); held by the [`crate::host::HostList`] that recorded it. Completed
/// only when that list's submission has finished on the GPU
/// ([`crate::host::HostList::complete_dxr_tickets`]); a list that is reset
/// without running, or any early return, just drops it. Either way the drop
/// queues the outcome, which the next [`drain_tlas_tickets`] applies.
pub struct TlasTicket {
    tlas_va: u64,
    generation: u64,
    serial: u64,
    completed: bool,
}

impl TlasTicket {
    fn new(registry: &mut AsRegistry, tlas_va: u64, serial: u64) -> Self {
        registry.inflight.add(serial);
        Self { tlas_va, generation: 0, serial, completed: false }
    }

    /// The list holding this ticket has finished executing on the GPU.
    pub(crate) fn complete(mut self) {
        self.completed = true;
    }
}

impl Drop for TlasTicket {
    fn drop(&mut self) {
        TICKET_DONE.lock().unwrap_or_else(|e| e.into_inner()).push(TicketDone {
            tlas_va: self.tlas_va,
            generation: self.generation,
            serial: self.serial,
            completed: self.completed,
        });
    }
}

/// Applies queued ticket outcomes: a completed build confirms its TLAS's
/// serial (if the TLAS allocation is unchanged); every ticket leaves the
/// in-flight set. Called with the runtime lock held.
fn drain_tlas_tickets(registry: &mut AsRegistry) {
    let done = std::mem::take(&mut *TICKET_DONE.lock().unwrap_or_else(|e| e.into_inner()));
    for t in done {
        if t.completed {
            registry.confirm_tlas(t.tlas_va, t.generation, t.serial);
        }
        registry.inflight.remove(t.serial);
    }
}

/// Keeps the `max` largest items (ties by lower VA), largest first.
pub fn pick_largest<T>(items: &mut Vec<T>, max: usize, key: impl Fn(&T) -> (u64, u64)) {
    items.sort_unstable_by(|a, b| {
        let (sa, va) = key(a);
        let (sb, vb) = key(b);
        sb.cmp(&sa).then(va.cmp(&vb))
    });
    items.truncate(max);
}

/// One BLAS selected for a postbuild size query.
pub struct CompactCandidate {
    pub title_va: u64,
    pub build_serial: u64,
    pub gpu_va: u64,
    pub size: u64,
    pub resource: ID3D12Resource,
}

/// Sorted `(title_blas_va, host_blas_gpu_va)` table entry uploaded to a small
/// GPU buffer for the instance-remapper compute shader (handles both CPU- and
/// GPU-written `D3D12_RAYTRACING_INSTANCE_DESC` arrays with zero readback).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlasLutEntry {
    pub title_va: u64,
    pub host_gpu_va: u64,
}

const _: () = assert!(size_of::<BlasLutEntry>() == 16);

/// Binary-searches a sorted [`BlasLutEntry`] slice for `title_va` (matches the
/// host GPU instance-remapper shader algorithm).
#[allow(dead_code)]
pub fn lookup_blas_lut(lut: &[BlasLutEntry], title_va: u64) -> Option<u64> {
    if title_va == 0 {
        return None;
    }
    lut.binary_search_by_key(&title_va, |entry| entry.title_va)
        .ok()
        .map(|idx| lut[idx].host_gpu_va)
}

/// Summary of tracked native acceleration structures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct RegistryStats {
    pub blas_count: usize,
    pub tlas_count: usize,
    pub blas_bytes: u64,
    pub tlas_bytes: u64,
}

/// Maps title acceleration-structure VAs to host D3D12 buffers allocated in
/// `D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE`.
#[derive(Default)]
#[allow(dead_code)]
pub struct AsRegistry {
    entries: HashMap<u64, NativeAs>,
    generation: u64,
    tlas_epoch: u64,
    next_build_serial: u64,
    move_serial: u64,
    /// Serials of TLAS builds not yet completed or discarded ([`TlasTicket`]).
    inflight: InflightSerials,
    /// BLAS buffers moved away by reallocation (compaction on), waiting for
    /// `compact_step` to take them into its floor-guarded release list.
    moved: Vec<MovedBlas>,
}

#[allow(dead_code)]
impl AsRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the host GPU VA for `title_va`, if registered.
    pub fn lookup(&self, title_va: u64) -> Option<u64> {
        self.entries.get(&title_va).map(|entry| entry.gpu_va)
    }

    /// Returns the host GPU VA for `title_va` only if it is a registered BLAS,
    /// marking it live for the current TLAS epoch.
    pub fn lookup_blas_touch(&mut self, title_va: u64) -> Option<u64> {
        let epoch = self.tlas_epoch;
        let entry = self.entries.get_mut(&title_va)?;
        if entry.kind != AsKind::Blas {
            return None;
        }
        entry.last_seen_tlas = epoch;
        Some(entry.gpu_va)
    }

    pub fn advance_tlas_epoch(&mut self) -> u64 {
        self.tlas_epoch = self.tlas_epoch.saturating_add(1);
        self.tlas_epoch
    }

    /// Retires BLASes not referenced by any TLAS for at least `max_age` TLAS
    /// epochs, returning `(count, bytes)` and appending their resources to
    /// `retired` for fence-guarded release on the caller's command list.
    pub fn sweep_stale_blas(
        &mut self,
        max_age: u64,
        retired: &mut Vec<ID3D12Resource>,
    ) -> (u64, u64) {
        if max_age == 0 {
            return (0, 0);
        }
        let epoch = self.tlas_epoch;
        let stale_vas: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(&va, entry)| {
                (entry.kind == AsKind::Blas
                    && is_stale_blas(epoch, entry.last_seen_tlas, max_age))
                .then_some(va)
            })
            .collect();
        let mut count = 0u64;
        let mut bytes = 0u64;
        for va in stale_vas {
            if let Some(old) = self.entries.remove(&va) {
                count += 1;
                bytes += old.size;
                retired.push(old.resource);
                crate::dxr_faces::release_blas(va);
            }
        }
        (count, bytes)
    }

    /// Returns the host GPU VA for `title_va` only if it is a registered BLAS.
    pub fn lookup_blas(&self, title_va: u64) -> Option<u64> {
        self.entries
            .get(&title_va)
            .filter(|entry| entry.kind == AsKind::Blas)
            .map(|entry| entry.gpu_va)
    }

    /// Returns the host GPU VA, resource handle, size, and `allow_update` flag
    /// for `title_va` if it matches `kind`.
    pub fn lookup_with_resource(
        &self,
        title_va: u64,
        kind: AsKind,
    ) -> Option<(u64, ID3D12Resource, u64, bool)> {
        self.entries
            .get(&title_va)
            .filter(|entry| entry.kind == kind)
            .map(|entry| (entry.gpu_va, entry.resource.clone(), entry.size, entry.allow_update))
    }

    /// Returns the host GPU VA, resource, size, kind, and `allow_update` flag
    /// for any registered AS at `title_va`.
    pub fn lookup_any_with_resource(
        &self,
        title_va: u64,
    ) -> Option<(u64, ID3D12Resource, u64, AsKind, bool)> {
        self.entries
            .get(&title_va)
            .map(|entry| (entry.gpu_va, entry.resource.clone(), entry.size, entry.kind, entry.allow_update))
    }

    /// Reuses an existing buffer at `title_va` if it matches `kind` and is at
    /// least `min_size` bytes; otherwise allocates a new native AS buffer and
    /// returns any replaced resource in `retired` so the caller can hold it
    /// until the GPU finishes referencing it.
    pub fn ensure(
        &mut self,
        device: &ID3D12Device,
        title_va: u64,
        min_size: u64,
        kind: AsKind,
        allow_update: bool,
        retired: &mut Vec<ID3D12Resource>,
    ) -> windows::core::Result<(u64, ID3D12Resource)> {
        self.ensure_compactable(device, title_va, min_size, kind, allow_update, false, retired)
    }

    /// [`AsRegistry::ensure`] that also records whether the build carries
    /// `ALLOW_COMPACTION`. Every call (reuse path included) bumps `build_serial`
    /// and resets `compacted` / `compactable` from the new build.
    #[allow(clippy::too_many_arguments)]
    pub fn ensure_compactable(
        &mut self,
        device: &ID3D12Device,
        title_va: u64,
        min_size: u64,
        kind: AsKind,
        allow_update: bool,
        compactable: bool,
        retired: &mut Vec<ID3D12Resource>,
    ) -> windows::core::Result<(u64, ID3D12Resource)> {
        let needed = align_as_size(min_size);
        self.next_build_serial += 1;
        // A BLAS with a compaction query/copy possibly still in flight on the
        // GPU is never rebuilt in place: that copy would read the new build
        // (other flags, larger compacted size) and overrun its destination.
        if let Some(existing) = self.entries.get_mut(&title_va)
            && existing.kind == kind
            && existing.size >= needed
            && !existing.compact_pending
        {
            existing.allow_update = allow_update;
            existing.last_seen_tlas = self.tlas_epoch;
            existing.build_serial = self.next_build_serial;
            existing.build_epoch = self.tlas_epoch;
            existing.compactable = compactable;
            existing.compacted = false;
            existing.compact_declined = false;
            return Ok((existing.gpu_va, existing.resource.clone()));
        }

        // Pre-size TLAS allocations to at least 4 MiB (and power-of-2 growth) so
        // dynamic instance-count fluctuations almost never reallocate/move the
        // TLAS GPU VA or trigger bulk RTAS SRV heap refreshes.
        let alloc_size = if kind == AsKind::Tlas {
            align_as_size(needed.max(4 * 1024 * 1024).next_power_of_two())
        } else {
            needed
        };
        let resource = create_default_buffer(
            device,
            alloc_size,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
        )?;
        // SAFETY: `resource` is a valid buffer resource.
        let gpu_va = unsafe { resource.GetGPUVirtualAddress() };
        let keep = resource.clone();
        self.generation = self.generation.wrapping_add(1);
        let entry = NativeAs {
            resource,
            gpu_va,
            size: alloc_size,
            kind,
            allow_update,
            generation: self.generation,
            last_seen_tlas: self.tlas_epoch,
            build_serial: self.next_build_serial,
            build_epoch: self.tlas_epoch,
            compactable,
            compacted: false,
            compact_declined: false,
            compact_pending: false,
            move_serial_recorded: self.move_serial,
            move_serial_confirmed: self.move_serial,
            born_epoch: self.tlas_epoch,
            tlas_max_epoch: self.tlas_epoch,
        };
        if let Some(old) = self.entries.insert(title_va, entry) {
            if realloc_is_move(compact_enabled(), old.kind == AsKind::Blas) {
                // TLAS updates against the old address are forced to full
                // rebuilds, and the old buffer lives until no TLAS (built,
                // in flight or confirmed) can point at it.
                self.move_serial += 1;
                self.moved.push(MovedBlas {
                    move_serial: self.move_serial,
                    born_epoch: old.born_epoch,
                    size: old.size,
                    resource: old.resource,
                });
            } else {
                retired.push(old.resource);
            }
        }
        Ok((gpu_va, keep))
    }

    /// Removes a title VA from the registry (e.g. when the title frees the
    /// backing range), returning the old resource for deferred GPU release.
    pub fn remove(&mut self, title_va: u64) -> Option<NativeAs> {
        self.entries.remove(&title_va)
    }

    /// Exports all registered BLASes sorted by `title_va` for GPU binary-search
    /// instance VA remapping.
    pub fn blas_lut(&self) -> Vec<BlasLutEntry> {
        let mut lut: Vec<BlasLutEntry> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.kind == AsKind::Blas)
            .map(|(&title_va, entry)| BlasLutEntry {
                title_va,
                host_gpu_va: entry.gpu_va,
            })
            .collect();
        lut.sort_unstable_by_key(|entry| entry.title_va);
        lut
    }

    pub fn tlas_epoch(&self) -> u64 {
        self.tlas_epoch
    }

    /// Bumped whenever a compaction swap changes a BLAS `gpu_va`.
    pub fn move_serial(&self) -> u64 {
        self.move_serial
    }

    /// Up to `max` eligible BLASes, largest first (see [`is_compact_eligible`]).
    /// Each one picked is flagged `compact_pending` (no in-place rebuild while
    /// the GPU may still query or copy it).
    pub fn compact_candidates(&mut self, max: usize) -> Vec<CompactCandidate> {
        let now = self.tlas_epoch;
        let mut out: Vec<CompactCandidate> = self
            .entries
            .iter()
            .filter(|(_, e)| {
                is_compact_eligible(
                    &CompactInfo {
                        is_blas: e.kind == AsKind::Blas,
                        compactable: e.compactable,
                        compacted: e.compacted,
                        declined: e.compact_declined,
                        pending: e.compact_pending,
                        size: e.size,
                        build_epoch: e.build_epoch,
                        last_seen_tlas: e.last_seen_tlas,
                    },
                    now,
                )
            })
            .map(|(&title_va, e)| CompactCandidate {
                title_va,
                build_serial: e.build_serial,
                gpu_va: e.gpu_va,
                size: e.size,
                resource: e.resource.clone(),
            })
            .collect();
        pick_largest(&mut out, max, |c| (c.size, c.title_va));
        for c in &out {
            if let Some(e) = self.entries.get_mut(&c.title_va) {
                e.compact_pending = true;
            }
        }
        out
    }

    /// `(gpu_va, resource, size)` of `title_va` if it is still the same,
    /// uncompacted, compactable BLAS build (`build_serial` unchanged).
    pub fn compact_source(
        &self,
        title_va: u64,
        build_serial: u64,
    ) -> Option<(u64, ID3D12Resource, u64)> {
        self.entries
            .get(&title_va)
            .filter(|e| {
                e.kind == AsKind::Blas
                    && e.build_serial == build_serial
                    && e.compactable
                    && !e.compacted
            })
            .map(|e| (e.gpu_va, e.resource.clone(), e.size))
    }

    pub fn mark_compact_declined(&mut self, title_va: u64, build_serial: u64) {
        if let Some(e) = self.entries.get_mut(&title_va)
            && e.build_serial == build_serial
        {
            e.compact_declined = true;
            e.compact_pending = false;
        }
    }

    /// Drops the `compact_pending` flag of `title_va` if it is still that build
    /// (a rebuilt VA got a fresh, unflagged entry already).
    pub fn clear_compact_pending(&mut self, title_va: u64, build_serial: u64) {
        if let Some(e) = self.entries.get_mut(&title_va)
            && e.build_serial == build_serial
        {
            e.compact_pending = false;
        }
    }

    /// Phase 2 of a compaction: swaps in the compacted copy when the BLAS was
    /// not rebuilt meanwhile. Returns `(new move_serial, old resource, old size, old born_epoch)`,
    /// or gives `new_res` back on a serial mismatch.
    pub fn swap_compacted(
        &mut self,
        title_va: u64,
        build_serial: u64,
        new_res: ID3D12Resource,
        new_va: u64,
        new_size: u64,
    ) -> Result<(u64, ID3D12Resource, u64, u64), ID3D12Resource> {
        let Some(e) = self.entries.get_mut(&title_va).filter(|e| {
            e.kind == AsKind::Blas && e.build_serial == build_serial && e.compactable && !e.compacted
        }) else {
            return Err(new_res);
        };
        let old_size = e.size;
        let old_born = e.born_epoch;
        let old = std::mem::replace(&mut e.resource, new_res);
        e.gpu_va = new_va;
        e.size = new_size;
        e.born_epoch = self.tlas_epoch;
        e.compacted = true;
        e.compact_pending = false;
        self.move_serial += 1;
        Ok((self.move_serial, old, old_size, old_born))
    }

    /// `move_serial` of the last recorded build of TLAS `title_va`.
    pub fn tlas_move_serial(&self, title_va: u64) -> Option<u64> {
        self.entries
            .get(&title_va)
            .filter(|e| e.kind == AsKind::Tlas)
            .map(|e| e.move_serial_recorded)
    }

    /// Records the BLAS move serial (and build epoch) a TLAS build was recorded against.
    pub fn set_tlas_move_serial(&mut self, title_va: u64, serial: u64, build_epoch: u64) {
        if let Some(e) = self.entries.get_mut(&title_va)
            && e.kind == AsKind::Tlas
        {
            e.move_serial_recorded = serial;
            e.tlas_max_epoch = e.tlas_max_epoch.max(build_epoch);
        }
    }

    /// Allocation generation of TLAS `title_va` (tells a ticket's TLAS buffer
    /// apart from a later reallocation at the same title VA).
    pub fn tlas_generation(&self, title_va: u64) -> Option<u64> {
        self.entries
            .get(&title_va)
            .filter(|e| e.kind == AsKind::Tlas)
            .map(|e| e.generation)
    }

    /// A TLAS build recorded against `serial` has completed on the GPU: the
    /// TLAS now points at the BLAS addresses of `serial` (last completed wins;
    /// builds still in flight stay in the in-flight set).
    pub fn confirm_tlas(&mut self, title_va: u64, generation: u64, serial: u64) {
        if let Some(e) = self.entries.get_mut(&title_va)
            && e.kind == AsKind::Tlas
            && e.generation == generation
        {
            e.move_serial_confirmed = serial;
        }
    }

    /// Lowest move serial any TLAS may still point at: confirmed serials of
    /// all registered TLASes and serials of TLAS builds still in flight.
    pub fn release_floor(&self) -> Option<u64> {
        let confirmed = min_serial(
            self.entries
                .values()
                .filter(|e| e.kind == AsKind::Tlas)
                .map(|e| e.move_serial_confirmed),
        );
        release_floor(confirmed, self.inflight.min())
    }

    /// Snapshot of `(tlas_max_epoch, move_serial_confirmed)` for every
    /// registered TLAS plus `inflight.min()`, for per-BLAS born-epoch release.
    pub fn tlas_floor_snapshot(&self) -> (Vec<(u64, u64)>, Option<u64>) {
        let list = self
            .entries
            .values()
            .filter(|e| e.kind == AsKind::Tlas)
            .map(|e| (e.tlas_max_epoch, e.move_serial_confirmed))
            .collect();
        (list, self.inflight.min())
    }

    /// BLAS buffers moved away by reallocation since the last call.
    pub fn take_moved(&mut self) -> Vec<MovedBlas> {
        std::mem::take(&mut self.moved)
    }

    pub fn inflight_tlas_builds(&self) -> usize {
        self.inflight.len()
    }

    /// After an `execute_copy` into `dest_va`: a TLAS clone inherits the
    /// source's recorded serial and lowers its confirmed serial to what the
    /// source may hold when the copy runs; a BLAS clone inherits
    /// `compactable` / `compacted` / `declined`, and a COMPACT-mode copy is
    /// already compacted.
    pub fn inherit_copy(&mut self, src_va: u64, dest_va: u64, compact_mode: bool) {
        if src_va == dest_va {
            return;
        }
        let Some((c, k, d, rec, conf, max_ep)) = self.entries.get(&src_va).map(|s| {
            (
                s.compactable,
                s.compacted,
                s.compact_declined,
                s.move_serial_recorded,
                s.move_serial_confirmed,
                s.tlas_max_epoch,
            )
        }) else {
            return;
        };
        let inflight = self.inflight.min().unwrap_or(u64::MAX);
        if let Some(e) = self.entries.get_mut(&dest_va) {
            match e.kind {
                AsKind::Tlas => {
                    e.move_serial_recorded = rec;
                    e.move_serial_confirmed = e.move_serial_confirmed.min(conf).min(rec).min(inflight);
                    e.tlas_max_epoch = e.tlas_max_epoch.max(max_ep);
                }
                AsKind::Blas => {
                    e.compactable = c;
                    e.compacted = k || compact_mode;
                    e.compact_declined = d;
                }
            }
        }
    }

    pub fn stats(&self) -> RegistryStats {
        let mut s = RegistryStats::default();
        for entry in self.entries.values() {
            match entry.kind {
                AsKind::Blas => {
                    s.blas_count += 1;
                    s.blas_bytes = s.blas_bytes.saturating_add(entry.size);
                }
                AsKind::Tlas => {
                    s.tlas_count += 1;
                    s.tlas_bytes = s.tlas_bytes.saturating_add(entry.size);
                }
            }
        }
        s
    }
}

/// Pure-logic bump-ring offset allocator for [`ScratchPool`].
/// Returns `(offset, wrapped)` where `wrapped == true` means the caller must
/// emit a UAV barrier before reusing the wrapped region.
pub const fn scratch_bump_alloc(
    cursor: u64,
    capacity: u64,
    needed: u64,
) -> Option<(u64, u64, bool)> {
    let aligned = align_as_size(needed);
    if aligned > capacity {
        return None;
    }
    if cursor.saturating_add(aligned) <= capacity {
        Some((cursor, cursor + aligned, false))
    } else {
        Some((0, aligned, true))
    }
}

static SPARE_SCRATCH: OnceLock<Mutex<Vec<(ID3D12Resource, u64, u64)>>> = OnceLock::new();

fn spare_scratch() -> &'static Mutex<Vec<(ID3D12Resource, u64, u64)>> {
    SPARE_SCRATCH.get_or_init(|| Mutex::new(Vec::new()))
}

/// VRAM accounting for scratch buffers (logged in the periodic status line).
static SCRATCH_CREATED_COUNT: AtomicU64 = AtomicU64::new(0);
static SCRATCH_CREATED_BYTES: AtomicU64 = AtomicU64::new(0);
static SCRATCH_MAX_BYTES: AtomicU64 = AtomicU64::new(0);

/// Sum of the sizes of all spare scratch buffers retained across list resets.
fn spare_scratch_bytes() -> u64 {
    let spares = spare_scratch().lock().unwrap_or_else(|e| e.into_inner());
    spares.iter().map(|(_, _, sz)| *sz).sum()
}

/// Per-`HostList` GPU scratch ring buffer for acceleration-structure builds.
///
/// Each `HostList` exclusively owns its scratch buffer while recording and
/// executing on the GPU, eliminating cross-list scratch aliasing and
/// `VICTORY_THIN=1` thread contention. On `HostList::reset()` (after the list's
/// GPU fence has completed), [`ScratchPool::recycle_to_pool`] returns the
/// buffer to a small spare pool for reuse by future lists.
#[derive(Default)]
#[allow(dead_code)]
pub struct ScratchPool {
    buffer: Option<ID3D12Resource>,
    gpu_va: u64,
    size: u64,
    cursor: u64,
    is_srv: bool,
}

#[allow(dead_code)]
impl ScratchPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocates a 256-byte aligned scratch slice of at least `min_size` bytes
    /// exclusively owned by the calling `HostList`, returning
    /// `(gpu_va, resource, needs_uav_barrier_before_use)`. Any replaced buffer
    /// is pushed to `retired` for fence-guarded release on the calling list.
    pub fn alloc(
        &mut self,
        device: &ID3D12Device,
        min_size: u64,
        retired: &mut Vec<ID3D12Resource>,
    ) -> windows::core::Result<(u64, ID3D12Resource, bool)> {
        let (va, res, wrapped, _) = self.alloc_with_state(device, min_size, retired)?;
        Ok((va, res, wrapped))
    }

    /// Like [`ScratchPool::alloc`], additionally returning whether the returned
    /// buffer was previously transitioned to `NON_PIXEL_SHADER_RESOURCE` on
    /// this command list (`was_srv`). When `was_srv` is true, the caller must
    /// transition it back to `UNORDERED_ACCESS` before UAV writes.
    pub(crate) fn alloc_with_state(
        &mut self,
        device: &ID3D12Device,
        min_size: u64,
        retired: &mut Vec<ID3D12Resource>,
    ) -> windows::core::Result<(u64, ID3D12Resource, bool, bool)> {
        let needed = align_as_size(min_size);
        if let Some(buf) = &self.buffer
            && let Some((offset, next_cursor, wrapped)) =
                scratch_bump_alloc(self.cursor, self.size, needed)
        {
            self.cursor = next_cursor;
            let was_srv = self.is_srv;
            return Ok((self.gpu_va + offset, buf.clone(), wrapped, was_srv));
        }

        // Try reusing a fence-completed spare buffer from a reset `HostList`.
        let popped = {
            let mut spares = spare_scratch().lock().unwrap_or_else(|e| e.into_inner());
            spares
                .iter()
                .position(|(_, _, sz)| *sz >= needed)
                .map(|idx| spares.swap_remove(idx))
        };
        if let Some((resource, gpu_va, alloc)) = popped {
            let keep = resource.clone();
            if let Some(old) = self.buffer.replace(resource) {
                retired.push(old);
            }
            self.gpu_va = gpu_va;
            self.size = alloc;
            self.cursor = needed;
            self.is_srv = false;
            return Ok((gpu_va, keep, false, false));
        }

        let alloc = align_as_size(needed.max(DEFAULT_SCRATCH_BYTES).next_power_of_two());
        let resource = create_default_buffer(device, alloc, D3D12_RESOURCE_STATE_COMMON)?;
        SCRATCH_CREATED_COUNT.fetch_add(1, Ordering::Relaxed);
        SCRATCH_CREATED_BYTES.fetch_add(alloc, Ordering::Relaxed);
        SCRATCH_MAX_BYTES.fetch_max(alloc, Ordering::Relaxed);
        // SAFETY: `resource` is a valid buffer resource.
        let gpu_va = unsafe { resource.GetGPUVirtualAddress() };
        let keep = resource.clone();
        if let Some(old) = self.buffer.replace(resource) {
            retired.push(old);
        }
        self.gpu_va = gpu_va;
        self.size = alloc;
        self.cursor = needed;
        self.is_srv = false;
        Ok((gpu_va, keep, false, false))
    }

    pub(crate) fn set_srv(&mut self, is_srv: bool) {
        self.is_srv = is_srv;
    }

    /// Returns this list's scratch buffer to the spare pool once the list's GPU
    /// submission has completed (`HostList::reset`).
    pub(crate) fn recycle_to_pool(&mut self) {
        self.cursor = 0;
        self.is_srv = false;
        let Some(buf) = self.buffer.take() else {
            return;
        };
        let gpu_va = self.gpu_va;
        let size = self.size;
        self.gpu_va = 0;
        self.size = 0;
        let mut spares = spare_scratch().lock().unwrap_or_else(|e| e.into_inner());
        if spares.len() < MAX_SPARE_SCRATCH_BUFFERS {
            spares.push((buf, gpu_va, size));
        }
    }

    pub fn size(&self) -> u64 {
        self.size
    }
}

/// Queries host D3D12 prebuild buffer sizes for `inputs`.
#[allow(dead_code)]
pub fn query_prebuild_info(
    device5: &ID3D12Device5,
    inputs: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
) -> D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO {
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: `inputs` and `info` are valid for the duration of the call.
    unsafe {
        device5.GetRaytracingAccelerationStructurePrebuildInfo(inputs, &mut info);
    }
    info
}

/// Writes a host TLAS shader resource view (`RaytracingAccelerationStructure`)
/// at `dest`. Per D3D12 rules, the resource pointer is `None` and the TLAS
/// location is supplied in the SRV descriptor.
#[allow(dead_code)]
pub fn create_tlas_srv(device: &ID3D12Device, tlas_gpu_va: u64, dest: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_UNKNOWN,
        ViewDimension: D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            RaytracingAccelerationStructure: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV {
                Location: tlas_gpu_va,
            },
        },
    };
    // SAFETY: `dest` is a valid CPU descriptor handle in a shader-visible or staging heap.
    unsafe {
        device.CreateShaderResourceView(None, Some(&desc), dest);
    }
}

fn create_default_buffer(
    device: &ID3D12Device,
    size: u64,
    initial_state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: align_as_size(size),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: plain committed buffer creation on the default heap.
    unsafe {
        device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            initial_state,
            None,
            &mut resource,
        )?;
    }
    Ok(resource.expect("CreateCommittedResource succeeded without returning a resource"))
}

/// A decoded acceleration-structure build captured from
/// `XboxBvhBuilder::BuildRaytracingAccelerationStructureBatched2X`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingBuild {
    pub dest_va: u64,
    pub source_va: u64,
    pub flags: u32,
    pub is_tlas: bool,
    pub instance_count: u32,
    pub instance_descs_va: u64,
    pub geometries: Vec<TitleGeometryDesc>,
}

/// A decoded acceleration-structure copy captured from
/// `XboxBvhBuilder::CopyRaytracingAccelerationStructure`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingCopy {
    pub dest_va: u64,
    pub source_va: u64,
    pub mode: u32,
}

/// A decoded pre-baked BLAS rehydration captured from
/// `XboxBvhBuilder::RehydrateRaytracingAccelerationStructureBatched2X`.
///
/// Per Xbox GDK `xg_xs.h`, `Rehydrate` receives a full
/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC` whose `Inputs` already
/// carry the live vertex/index geometry descriptions — so PC DXR can build a
/// native BLAS directly from `geometries` without decoding the dehydrated Xbox
/// BVH blob at `source_va`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRehydrate {
    pub dest_va: u64,
    pub source_va: u64,
    pub size: u64,
    pub flags: u32,
    pub geometries: Vec<TitleGeometryDesc>,
}

/// Native DXR operations recorded against a title command list (`list_key`),
/// drained when `victory-gpu` translates or resets that list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DxrCommand {
    Build(PendingBuild),
    Copy(PendingCopy),
    Rehydrate(PendingRehydrate),
}

static NEXT_PENDING_TOKEN: AtomicU64 = AtomicU64::new(1);
static PENDING_OPS: OnceLock<Mutex<HashMap<u64, DxrCommand>>> = OnceLock::new();

fn pending_map() -> &'static Mutex<HashMap<u64, DxrCommand>> {
    PENDING_OPS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Stores `cmd` in the inline-command slab and returns its unique token for
/// `list/thin.rs`.
pub(crate) fn store_pending(cmd: DxrCommand) -> u64 {
    let token = NEXT_PENDING_TOKEN.fetch_add(1, Ordering::Relaxed);
    let mut map = pending_map().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(token, cmd);
    token
}

/// Removes and returns the [`DxrCommand`] for `token`, if not already taken.
pub(crate) fn take_pending(token: u64) -> Option<DxrCommand> {
    let mut map = pending_map().lock().unwrap_or_else(|e| e.into_inner());
    map.remove(&token)
}

/// Drops any unconsumed tokens from an abandoned thin recording.
pub(crate) fn discard_pending(tokens: &mut Vec<u64>) {
    if tokens.is_empty() {
        return;
    }
    let mut map = pending_map().lock().unwrap_or_else(|e| e.into_inner());
    for token in tokens.drain(..) {
        map.remove(&token);
    }
}

#[derive(Default)]
struct RuntimeStats {
    blas_built: u64,
    blas_updated: u64,
    rehydrated: u64,
    rehydrate_empty: u64,
    tlas_built: u64,
    copies: u64,
    scratch_wraps: u64,
    skipped_missing_va: u64,
    fallback_scratch_copies: u64,
    tlas_read_failed: u64,
    inst_mapped: u64,
    inst_null: u64,
    inst_missing: u64,
    vf16_unpacked: u64,
    if53_unpacked: u64,
    tlas_srvs_refreshed: u64,
    blas_swept: u64,
}

#[derive(Default)]
struct DxrRuntime {
    registry: AsRegistry,
    stats: RuntimeStats,
    seen_shapes: Vec<(bool, u8, u32, u32, bool, u64, u32, bool)>,
}

static RUNTIME: OnceLock<Mutex<DxrRuntime>> = OnceLock::new();

fn runtime() -> &'static Mutex<DxrRuntime> {
    RUNTIME.get_or_init(|| Mutex::new(DxrRuntime::default()))
}

/// Returns the host TLAS GPU virtual address registered for `title_tlas_va`,
/// if a native TLAS has been built there.
pub(crate) fn lookup_tlas(title_tlas_va: u64) -> Option<u64> {
    if title_tlas_va == 0 || !active() {
        return None;
    }
    let rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
    rt.registry
        .lookup_with_resource(title_tlas_va, AsKind::Tlas)
        .map(|(va, _, _, _)| va)
}

/// Resolves a title VA range via `shadow.rs`, verifying full byte coverage and
/// D3D12 DXR alignment. If the shadow buffer is shorter than `byte_len` (e.g.
/// straddling a window boundary) or misaligned, falls back to copying `byte_len`
/// bytes via `copy_mapped` into `list.scratch` (256-byte aligned, contiguous).
fn resolve_shadow_va(
    list: &crate::host::HostList,
    va: u64,
    byte_len: u64,
    align: u64,
    used_fallback: &mut bool,
) -> Option<u64> {
    if va == 0 {
        return None;
    }
    let len = byte_len.max(1);
    let align = align.max(1);
    let from_shadow = crate::shadow::find_any_with(va, len, |shadow| {
        if shadow.left(va) < len {
            return None;
        }
        let gpu = shadow.gpu(va);
        if gpu % align != 0 {
            return None;
        }
        shadow.refresh(list, va, len);
        list.keep(&shadow.buffer);
        Some(gpu)
    })
    .flatten();
    if let Some(gpu) = from_shadow {
        return Some(gpu);
    }

    let len_usize = usize::try_from(len).ok()?;
    let (upload_va, upload_ptr) = list.scratch(len)?;
    if !crate::host::copy_mapped(upload_ptr, va as *const u8, len_usize, false) {
        return None;
    }
    *used_fallback = true;
    Some(upload_va)
}

/// Emits a global UAV barrier and immediately flushes `Rec::held` so that
/// `VICTORY_JOIN_BARRIERS=1` never delays the barrier past the upcoming
/// `BuildRaytracingAccelerationStructure` / `CopyRaytracingAccelerationStructure`.
fn record_uav_barrier_now(list: &crate::host::HostList) {
    let barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: ManuallyDrop::new(None),
            }),
        },
    };
    // SAFETY: `list` is open; a global UAV barrier (`pResource = None`) is valid.
    unsafe {
        list.list.barriers(&[barrier]);
    }
    // `list4()` flushes any barriers held in `Rec::held` immediately.
    let _ = list.list.list4();
}

/// Records an immediate transition barrier on `resource` and flushes `Rec::held`.
fn record_transition_now(
    list: &crate::host::HostList,
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) {
    let barrier = crate::host::transition(resource, before, after);
    // SAFETY: `list` is open; `resource` is live and kept on `list`.
    unsafe {
        list.list.barriers(&[barrier]);
    }
    let _ = list.list.list4();
}

// ---------------------------------------------------------------------------
// BLAS compaction (`VICTORY_NATIVE_DXR_COMPACT=1`)
// ---------------------------------------------------------------------------

const COMPACT_SLOTS: usize = 1024;
/// Done-markers follow the size slots, one per copy step, each in its own
/// 256-byte area so a CPU cache line is never shared between a slot and a
/// marker or between two markers. A step records at least one copy, so a
/// batch of at most `COMPACT_SLOTS` entries needs at most that many markers.
const COMPACT_MARKER_OFFSET: u64 = (COMPACT_SLOTS as u64) * 8;
const COMPACT_MARKER_STRIDE: u64 = 256;
const COMPACT_MARKERS: usize = COMPACT_SLOTS;
const COMPACT_BACK_BYTES: u64 = COMPACT_MARKER_OFFSET + (COMPACT_MARKERS as u64) * COMPACT_MARKER_STRIDE;
const COMPACT_TIMEOUT_EPOCHS: u64 = 600;
const COMPACT_COPIES_PER_STEP: usize = 128;
const COMPACT_BYTES_PER_STEP: u64 = 64 * 1024 * 1024;

/// Byte offset of copy-step `step`'s done-marker in the readback buffer.
pub const fn compact_marker_offset(step: usize) -> u64 {
    COMPACT_MARKER_OFFSET + (step as u64) * COMPACT_MARKER_STRIDE
}

/// Persistent `post` (GPU UAV, 1024 x u64 postbuild sizes) and `back`
/// (CPU-mapped readback: size slots + per-step marker areas).
struct CompactBuffers {
    post: ID3D12Resource,
    back: ID3D12Resource,
    back_ptr: usize,
    back_va: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CompactPhase {
    /// Size query recorded; waiting for every slot to be written.
    Querying,
    /// Sizes known; recording `COMPACT` copy steps (capped per TLAS build),
    /// each closed by its own marker, and swapping steps whose marker is seen.
    Copying,
}

struct CompactEntry {
    title_va: u64,
    build_serial: u64,
    compacted_size: u64,
    /// The compacted copy, recorded in copy step `step` and not swapped yet.
    new: Option<(ID3D12Resource, u64, u64)>,
    step: usize,
}

struct CompactBatch {
    phase: CompactPhase,
    started_epoch: u64,
    entries: Vec<CompactEntry>,
    next: usize,
    /// Next marker index to hand out.
    next_step: usize,
    /// Copy steps recorded whose marker has not been seen yet.
    pending_steps: Vec<usize>,
}

/// Pure: a batch is finished once every entry was processed and every
/// recorded copy step's marker has been seen.
pub const fn compact_batch_finished(next: usize, len: usize, pending_steps: usize) -> bool {
    next >= len && pending_steps == 0
}

/// A swapped-out BLAS kept alive until no TLAS can still reference it.
struct DeferredRelease {
    move_serial: u64,
    born_epoch: u64,
    size: u64,
    resource: ID3D12Resource,
}

#[derive(Default)]
struct CompactStats {
    batches: u64,
    compacted: u64,
    bytes_before: u64,
    bytes_after: u64,
    skipped_small: u64,
    dropped_serial: u64,
    timeouts: u64,
    alloc_failed: u64,
    released: u64,
    copy_steps: u64,
    realloc_moves: u64,
    realloc_moved_bytes: u64,
}

#[derive(Default)]
struct CompactState {
    bufs: Option<CompactBuffers>,
    bufs_failed: bool,
    batch: Option<CompactBatch>,
    deferred: Vec<DeferredRelease>,
    stats: CompactStats,
    steps: u64,
}

static COMPACT: OnceLock<Mutex<CompactState>> = OnceLock::new();

fn compact_state() -> &'static Mutex<CompactState> {
    COMPACT.get_or_init(|| Mutex::new(CompactState::default()))
}

fn create_compact_buffers(device: &ID3D12Device) -> Option<CompactBuffers> {
    let post = create_default_buffer(
        device,
        (COMPACT_SLOTS * 8) as u64,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    )
    .ok()?;
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: COMPACT_BACK_BYTES,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut back: Option<ID3D12Resource> = None;
    // SAFETY: plain committed readback buffer; mapped once and kept mapped
    // (readback resources may stay mapped for their whole lifetime).
    let ptr = unsafe {
        device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut back,
            )
            .ok()?;
        let back = back.as_ref()?;
        let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
        back.Map(0, None, Some(&mut data)).ok()?;
        data as usize
    };
    let back = back?;
    if ptr == 0 {
        return None;
    }
    // SAFETY: `back` is a valid buffer resource.
    let back_va = unsafe { back.GetGPUVirtualAddress() };
    Some(CompactBuffers { post, back, back_ptr: ptr, back_va })
}

impl CompactBuffers {
    fn slot_ptr(&self, i: usize) -> *mut u64 {
        debug_assert!(i < COMPACT_SLOTS);
        (self.back_ptr as *mut u64).wrapping_add(i)
    }

    fn marker_ptr(&self, step: usize) -> *mut u32 {
        debug_assert!(step < COMPACT_MARKERS);
        (self.back_ptr + compact_marker_offset(step) as usize) as *mut u32
    }

    /// CPU-side reset before a size query: slots to `u64::MAX`, every marker
    /// to 0. Only called with no batch outstanding on these buffers (a
    /// timed-out batch abandons them), so the GPU writes none of these now.
    fn reset(&self, n: usize) {
        // SAFETY: `back_ptr` maps `COMPACT_BACK_BYTES` bytes; `n <= COMPACT_SLOTS`
        // and every marker offset is below `COMPACT_BACK_BYTES`.
        unsafe {
            for i in 0..n {
                self.slot_ptr(i).write_volatile(u64::MAX);
            }
            for k in 0..COMPACT_MARKERS {
                self.marker_ptr(k).write_volatile(0);
            }
        }
    }

    fn read_slots(&self, n: usize) -> Vec<u64> {
        // SAFETY: as in `reset`; the GPU writes these slots, so read volatile.
        let v: Vec<u64> = (0..n).map(|i| unsafe { self.slot_ptr(i).read_volatile() }).collect();
        std::sync::atomic::fence(Ordering::Acquire);
        v
    }

    fn marker_done(&self, step: usize) -> bool {
        // SAFETY: as in `reset`.
        let v = unsafe { self.marker_ptr(step).read_volatile() };
        std::sync::atomic::fence(Ordering::Acquire);
        v != 0
    }
}

/// Stage 1: records the one-call postbuild size query for up to 1024 BLASes
/// (flagged `compact_pending` by the candidate pick).
fn compact_start_batch(
    list: &crate::host::HostList,
    bufs: &CompactBuffers,
    epoch: u64,
) -> Option<CompactBatch> {
    let list4 = list.list.list4()?;
    let cands = {
        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
        rt.registry.compact_candidates(COMPACT_SLOTS)
    };
    if cands.is_empty() {
        return None;
    }
    let n = cands.len();
    bufs.reset(n);
    list.keep(&bufs.post);
    list.keep(&bufs.back);
    for c in &cands {
        list.keep(&c.resource);
    }
    let sources: Vec<u64> = cands.iter().map(|c| c.gpu_va).collect();
    // All prior BLAS builds must be complete before their sizes are emitted.
    record_uav_barrier_now(list);
    // SAFETY: `post` is a valid buffer resource.
    let post_va = unsafe { bufs.post.GetGPUVirtualAddress() };
    let desc = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
        DestBuffer: post_va,
        InfoType: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE,
    };
    // SAFETY: `list4` is open; `post` is in UNORDERED_ACCESS and kept on `list`;
    // `sources` are live BLAS addresses kept on `list` (one result per source,
    // written contiguously from `DestBuffer`, i.e. slot i = candidate i).
    unsafe {
        list4.EmitRaytracingAccelerationStructurePostbuildInfo(&desc, &sources);
    }
    record_transition_now(
        list,
        &bufs.post,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
    );
    // SAFETY: `post` is COPY_SOURCE, `back` is a permanent COPY_DEST readback buffer.
    unsafe {
        list4.CopyBufferRegion(&bufs.back, 0, &bufs.post, 0, (n * 8) as u64);
    }
    record_transition_now(
        list,
        &bufs.post,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    );
    Some(CompactBatch {
        phase: CompactPhase::Querying,
        started_epoch: epoch,
        entries: cands
            .iter()
            .map(|c| CompactEntry {
                title_va: c.title_va,
                build_serial: c.build_serial,
                compacted_size: u64::MAX,
                new: None,
                step: 0,
            })
            .collect(),
        next: 0,
        next_step: 0,
        pending_steps: Vec::new(),
    })
}

/// Stage 3: records one copy step on `list`: up to 128 `COMPACT` copies (64 MB
/// of source) for entries whose build is unchanged and whose size query shows
/// a real saving, then a UAV barrier and this step's own done-marker. Only the
/// entries of a step whose marker is seen are swapped, so a step on a list
/// that never runs (reset unsubmitted, dropped) or runs late is never swapped.
fn compact_record_copies(
    device: &ID3D12Device,
    list: &crate::host::HostList,
    bufs: &CompactBuffers,
    b: &mut CompactBatch,
    stats: &mut CompactStats,
) {
    if b.next_step >= COMPACT_MARKERS {
        return;
    }
    let Some(list4) = list.list.list4() else {
        return;
    };
    let step = b.next_step;
    let mut copies = 0usize;
    let mut bytes = 0u64;
    let mut barriered = false;
    while b.next < b.entries.len() && copies < COMPACT_COPIES_PER_STEP && bytes < COMPACT_BYTES_PER_STEP {
        let idx = b.next;
        b.next += 1;
        let (title_va, serial, csize) = {
            let e = &b.entries[idx];
            (e.title_va, e.build_serial, e.compacted_size)
        };
        let src = {
            let rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
            rt.registry.compact_source(title_va, serial)
        };
        let Some((src_va, src_res, size)) = src else {
            // Rebuilt (into a fresh, unflagged entry) or swept meanwhile.
            stats.dropped_serial += 1;
            continue;
        };
        if !should_compact(csize, size) {
            let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
            rt.registry.mark_compact_declined(title_va, serial);
            stats.skipped_small += 1;
            continue;
        }
        let new_size = align_as_size(csize);
        let Ok(new_res) =
            create_default_buffer(device, new_size, D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE)
        else {
            stats.alloc_failed += 1;
            let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
            rt.registry.clear_compact_pending(title_va, serial);
            continue;
        };
        // SAFETY: `new_res` is a valid buffer resource.
        let new_va = unsafe { new_res.GetGPUVirtualAddress() };
        if !barriered {
            // Sources may have been built on this very list or earlier ones.
            record_uav_barrier_now(list);
            barriered = true;
        }
        list.keep(&src_res);
        list.keep(&new_res);
        // SAFETY: `list4` is open; source is a built BLAS with ALLOW_COMPACTION
        // (it cannot be rebuilt in place while `compact_pending`), dest is an
        // AS-state buffer of the queried compacted size; both are kept.
        unsafe {
            list4.CopyRaytracingAccelerationStructure(
                new_va,
                src_va,
                D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT,
            );
        }
        b.entries[idx].new = Some((new_res, new_va, new_size));
        b.entries[idx].step = step;
        copies += 1;
        bytes += size;
    }
    if copies == 0 {
        return;
    }
    // This step's copies must be visible (L2 flushed) before its marker lands.
    record_uav_barrier_now(list);
    list.keep(&bufs.back);
    let param = D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
        Dest: bufs.back_va + compact_marker_offset(step),
        Value: 1,
    };
    let mode = D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT;
    // SAFETY: `back` is a COPY_DEST readback buffer kept on `list`; Dest is
    // 256-byte aligned and inside `COMPACT_BACK_BYTES`.
    unsafe {
        list4.WriteBufferImmediate(1, &param, Some(&mode));
    }
    b.next_step += 1;
    b.pending_steps.push(step);
    stats.copy_steps += 1;
}

/// Stage 4: swaps in every copy of each step whose marker was seen (that
/// step's list has executed its copies).
fn compact_swap_seen_steps(
    bufs: &CompactBuffers,
    b: &mut CompactBatch,
    deferred: &mut Vec<DeferredRelease>,
    stats: &mut CompactStats,
) {
    let seen: Vec<usize> = b.pending_steps.iter().copied().filter(|&k| bufs.marker_done(k)).collect();
    if seen.is_empty() {
        return;
    }
    b.pending_steps.retain(|k| !seen.contains(k));
    let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
    for e in b.entries.iter_mut().filter(|e| e.new.is_some() && seen.contains(&e.step)) {
        let Some((res, va, size)) = e.new.take() else {
            continue;
        };
        match rt.registry.swap_compacted(e.title_va, e.build_serial, res, va, size) {
            Ok((tag, old, old_size, old_born)) => {
                stats.compacted += 1;
                stats.bytes_before += old_size;
                stats.bytes_after += size;
                deferred.push(DeferredRelease {
                    move_serial: tag,
                    born_epoch: old_born,
                    size: old_size,
                    resource: old,
                });
            }
            Err(_dropped) => stats.dropped_serial += 1,
        }
    }
}

/// Drops a timed-out batch. Entries without a recorded copy lose their
/// `compact_pending` flag; entries whose copy step was recorded but never
/// confirmed keep it (that list may still run its copy), so their next
/// rebuild reallocates instead of writing under it.
fn compact_abandon_batch(b: CompactBatch) {
    let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
    for e in &b.entries {
        if e.new.is_none() {
            rt.registry.clear_compact_pending(e.title_va, e.build_serial);
        }
    }
}

/// Drives the compaction pipeline once; called at the start of every native TLAS build.
fn compact_step(device: &ID3D12Device, list: &crate::host::HostList) {
    let mut guard = match compact_state().try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    let CompactState { bufs, bufs_failed, batch, deferred, stats, steps } = &mut *guard;
    *steps += 1;
    let (epoch, floor, tlas_floors, inflight_min, inflight, moved) = {
        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
        drain_tlas_tickets(&mut rt.registry);
        let (tlas_floors, inflight_min) = rt.registry.tlas_floor_snapshot();
        (
            rt.registry.tlas_epoch(),
            rt.registry.release_floor(),
            tlas_floors,
            inflight_min,
            rt.registry.inflight_tlas_builds(),
            rt.registry.take_moved(),
        )
    };
    // BLAS buffers moved away by reallocation join the same floor-guarded list.
    for m in moved {
        stats.realloc_moves += 1;
        stats.realloc_moved_bytes += m.size;
        deferred.push(DeferredRelease {
            move_serial: m.move_serial,
            born_epoch: m.born_epoch,
            size: m.size,
            resource: m.resource,
        });
    }

    // Release swapped-out BLASes no TLAS can still point at: every TLAS that
    // could reference the buffer has a completed build against the new
    // addresses and no older build is in flight. `retire_resource` then waits
    // for submissions running now.
    let use_born = born_release_enabled();
    let mut i = 0;
    while i < deferred.len() {
        let item_floor = if use_born {
            release_floor_for_born(deferred[i].born_epoch, &tlas_floors, inflight_min)
        } else {
            floor
        };
        if deferred_release_ready(deferred[i].move_serial, item_floor) {
            let d = deferred.swap_remove(i);
            crate::host::retire_resource(d.resource);
            stats.released += 1;
        } else {
            i += 1;
        }
    }

    // A batch stuck for too long (list never ran, or GPU far behind) is dropped
    // with nothing more swapped, and the post/back pair is abandoned (a late
    // list may still write into the old one, which that list keeps alive).
    if batch.as_ref().is_some_and(|b| epoch.saturating_sub(b.started_epoch) >= COMPACT_TIMEOUT_EPOCHS) {
        if let Some(b) = batch.take() {
            compact_abandon_batch(b);
        }
        *bufs = None;
        stats.timeouts += 1;
    }
    if bufs.is_none() {
        if !*bufs_failed {
            *bufs = create_compact_buffers(device);
            *bufs_failed = bufs.is_none();
        }
        if bufs.is_none() {
            return;
        }
    }
    let Some(b_ref) = bufs.as_ref() else {
        return;
    };

    if let Some(b) = batch.as_mut() {
        if b.phase == CompactPhase::Querying {
            let slots = b_ref.read_slots(b.entries.len());
            if slots_ready(&slots) {
                for (e, s) in b.entries.iter_mut().zip(slots) {
                    e.compacted_size = s;
                }
                b.phase = CompactPhase::Copying;
            }
        }
        if b.phase == CompactPhase::Copying {
            compact_swap_seen_steps(b_ref, b, deferred, stats);
            if b.next < b.entries.len() {
                compact_record_copies(device, list, b_ref, b, stats);
            }
            if compact_batch_finished(b.next, b.entries.len(), b.pending_steps.len()) {
                *batch = None;
            }
        }
    } else if let Some(nb) = compact_start_batch(list, b_ref, epoch) {
        stats.batches += 1;
        *batch = Some(nb);
    }

    if *steps == 1 || *steps % 600 == 0 {
        let pending_bytes: u64 = deferred.iter().map(|d| d.size).sum();
        tracing::info!(
            compact_batches = stats.batches,
            compact_copy_steps = stats.copy_steps,
            compacted = stats.compacted,
            compact_mb_before = stats.bytes_before / (1024 * 1024),
            compact_mb_after = stats.bytes_after / (1024 * 1024),
            compact_skipped_small = stats.skipped_small,
            compact_dropped_serial = stats.dropped_serial,
            compact_timeouts = stats.timeouts,
            compact_alloc_failed = stats.alloc_failed,
            compact_released = stats.released,
            realloc_moves = stats.realloc_moves,
            realloc_moves_mb = stats.realloc_moved_bytes / (1024 * 1024),
            deferred_release_pending = deferred.len(),
            deferred_release_pending_mb = pending_bytes / (1024 * 1024),
            tlas_builds_in_flight = inflight,
            release_floor = floor.unwrap_or(u64::MAX),
            "native DXR BLAS compaction status (VICTORY_NATIVE_DXR_COMPACT=1)"
        );
    }
}

/// Translates and records one [`DxrCommand`] on `list` using native D3D12 DXR
/// (`ID3D12GraphicsCommandList4`). Returns `true` if internal compute unpackers
/// ran on `list` (so the caller must invalidate cached compute pipeline/root state).
pub(crate) fn execute_on_list(list: &crate::host::HostList, cmd: DxrCommand) -> bool {
    if !active() {
        return false;
    }
    let Some(host) = crate::host::host() else {
        return false;
    };
    let Ok(device5) = host.device.cast::<ID3D12Device5>() else {
        return false;
    };
    if list.list.list4().is_none() {
        return false;
    }

    let skip = skip_mask();
    match cmd {
        DxrCommand::Build(build) if build.is_tlas => {
            if skip & 4 != 0 {
                return false;
            }
            list.time_tag("dxr_tlas");
            execute_tlas_build(&host.device, &device5, list, &build);
            false
        }
        DxrCommand::Build(build) => {
            if skip & 1 != 0 {
                return false;
            }
            list.time_tag("dxr_blas");
            execute_blas_build(
                &host.device,
                &device5,
                list,
                build.dest_va,
                build.source_va,
                build.flags,
                &build.geometries,
                false,
            )
        }
        DxrCommand::Rehydrate(rehydrate) => {
            if skip & 2 != 0 {
                return false;
            }
            if rehydrate.geometries.is_empty() {
                let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
                rt.stats.rehydrate_empty += 1;
                return false;
            }
            execute_blas_build(
                &host.device,
                &device5,
                list,
                rehydrate.dest_va,
                0,
                rehydrate.flags,
                &rehydrate.geometries,
                true,
            )
        }
        DxrCommand::Copy(copy) => {
            if skip & 8 != 0 {
                return false;
            }
            execute_copy(&host.device, list, copy);
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_blas_build(
    device: &ID3D12Device,
    device5: &ID3D12Device5,
    list: &crate::host::HostList,
    dest_va: u64,
    source_va: u64,
    raw_flags: u32,
    geometries: &[TitleGeometryDesc],
    is_rehydrate: bool,
) -> bool {
    if dest_va == 0 || geometries.is_empty() {
        return false;
    }
    let max_blas = max_blas_limit();
    if max_blas != u64::MAX {
        let rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
        if rt.stats.blas_built + rt.stats.rehydrated >= max_blas {
            return false;
        }
    }
    if only_vf6()
        && geometries.iter().any(|g| {
            !matches!(
                g.kind,
                TitleGeometryKind::Triangles {
                    vertex_format: 6 | 5,
                    ..
                }
            )
        })
    {
        return false;
    }

    let need_unpack = crate::dxr_unpack::total_unpack_output_bytes(geometries);
    let mut retired = Vec::new();
    let mut unpack_res: Option<ID3D12Resource> = None;
    let mut unpack_base_va = 0u64;
    let mut unpack_off = 0u64;
    let unpack_pipes = if need_unpack > 0 {
        let Some(pipes) = crate::dxr_unpack::pipelines(device) else {
            return false;
        };
        let (u_va, u_res, u_wrapped, u_was_srv) = {
            let mut pool = list
                .dxr_unpack_scratch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Ok(got) = pool.alloc_with_state(device, need_unpack, &mut retired) else {
                return false;
            };
            if got.3 {
                pool.set_srv(false);
            }
            got
        };
        list.keep(&u_res);
        for old in retired.drain(..) {
            list.keep(&old);
        }
        if u_was_srv {
            record_transition_now(
                list,
                &u_res,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            );
        } else if u_wrapped {
            record_uav_barrier_now(list);
        } else {
            let _ = list.list.list4();
        }
        unpack_base_va = u_va;
        unpack_res = Some(u_res);
        Some(pipes)
    } else {
        None
    };

    let mut host_geoms = Vec::with_capacity(geometries.len());
    let mut fallback_copies = 0u64;
    let mut dispatched_unpack = false;
    let mut vf16_count = 0u64;
    let mut if53_count = 0u64;
    for g in geometries {
        let shape = match g.kind {
            TitleGeometryKind::Triangles {
                transform_va,
                index_format,
                vertex_format,
                index_count,
                vertex_count,
                vertex_stride,
                ..
            } => (
                is_rehydrate,
                0u8,
                vertex_format,
                index_format,
                transform_va != 0,
                vertex_stride,
                raw_flags,
                vertex_count == 0 || (index_count > 0 && index_count % 3 != 0),
            ),
            TitleGeometryKind::Aabbs { count, stride, .. } => (
                is_rehydrate,
                1u8,
                0,
                0,
                false,
                stride,
                raw_flags,
                count == 0,
            ),
        };
        {
            let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
            if rt.seen_shapes.len() < 48 && !rt.seen_shapes.contains(&shape) {
                rt.seen_shapes.push(shape);
                tracing::info!(
                    rehyd = shape.0,
                    kind = shape.1,
                    vf = shape.2,
                    ifmt = shape.3,
                    has_xform = shape.4,
                    stride = shape.5,
                    raw_flags = format_args!("{:#x}", shape.6),
                    odd_counts = shape.7,
                    geoms = geometries.len(),
                    "native DXR geometry shape"
                );
            }
        }
        let geom_opt = match g.kind {
            TitleGeometryKind::Triangles {
                transform_va,
                index_format,
                vertex_format,
                index_count,
                vertex_count,
                index_buffer_va,
                vertex_buffer_va,
                vertex_stride,
            } if vertex_format == 16 || index_format == 53 => {
                let flags = D3D12_RAYTRACING_GEOMETRY_FLAGS(g.flags as i32);
                let has_verts = vertex_count > 0;
                let (host_vf, host_vb, host_stride) = if !has_verts {
                    (6u32, 0u64, 12u64)
                } else if vertex_format == 16 {
                    let Some(pipes) = unpack_pipes else {
                        return dispatched_unpack;
                    };
                    if vertex_buffer_va < 32 {
                        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
                        rt.stats.skipped_missing_va += 1;
                        return dispatched_unpack;
                    }
                    let stride = normalize_vertex_stride(vertex_stride);
                    let src_len = 32u64
                        .saturating_add(u64::from(vertex_count - 1).saturating_mul(stride))
                        .saturating_add(8);
                    let mut fell_back = false;
                    let Some(src_hdr_va) = resolve_shadow_va(
                        list,
                        vertex_buffer_va - 32,
                        src_len,
                        4,
                        &mut fell_back,
                    ) else {
                        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
                        rt.stats.skipped_missing_va += 1;
                        return dispatched_unpack;
                    };
                    if fell_back {
                        fallback_copies += 1;
                    }
                    let dst_vb_va = unpack_base_va + unpack_off;
                    unpack_off += align_as_size(u64::from(vertex_count) * 12);
                    crate::dxr_unpack::dispatch_vf16(
                        pipes,
                        list,
                        src_hdr_va,
                        dst_vb_va,
                        vertex_count,
                        vertex_stride,
                    );
                    dispatched_unpack = true;
                    vf16_count += 1;
                    (6u32, dst_vb_va, 12u64)
                } else {
                    let Some(norm_vf) = normalize_vertex_format(vertex_format) else {
                        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
                        rt.stats.skipped_missing_va += 1;
                        return dispatched_unpack;
                    };
                    let spans = geometry_buffer_spans(g);
                    let len = spans.vertex_or_aabb.map_or(1, |(_, l)| l);
                    let mut fell_back = false;
                    let Some(vb) = resolve_shadow_va(
                        list,
                        vertex_buffer_va,
                        len,
                        vertex_format_align(vertex_format),
                        &mut fell_back,
                    ) else {
                        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
                        rt.stats.skipped_missing_va += 1;
                        return dispatched_unpack;
                    };
                    if fell_back {
                        fallback_copies += 1;
                    }
                    (norm_vf, vb, normalize_vertex_stride(vertex_stride))
                };

                let (host_if, host_ib, host_ic) = if !has_verts
                    || index_count == 0
                    || index_buffer_va == 0
                {
                    (0u32, 0u64, 0u32)
                } else if index_format == 53 {
                    let tri_count = index_count / 3;
                    if tri_count == 0 {
                        (0u32, 0u64, 0u32)
                    } else {
                        let Some(pipes) = unpack_pipes else {
                            return dispatched_unpack;
                        };
                        let Some(ib_len) =
                            crate::dxr_unpack::if53_buffer_bytes(index_buffer_va, tri_count)
                        else {
                            let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
                            rt.stats.skipped_missing_va += 1;
                            return dispatched_unpack;
                        };
                        let ib_byte_off = (index_buffer_va & 3) as u32;
                        let aligned_ib_va = index_buffer_va & !3;
                        let aligned_len = ib_len.saturating_add(u64::from(ib_byte_off));
                        let mut fell_back = false;
                        let Some(src_ib_va) = resolve_shadow_va(
                            list,
                            aligned_ib_va,
                            aligned_len,
                            4,
                            &mut fell_back,
                        ) else {
                            let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
                            rt.stats.skipped_missing_va += 1;
                            return dispatched_unpack;
                        };
                        if fell_back {
                            fallback_copies += 1;
                        }
                        let dst_ib_va = unpack_base_va + unpack_off;
                        unpack_off += align_as_size(u64::from(tri_count) * 12);
                        let flip_winding = (vertex_stride & 0x8000) != 0;
                        crate::dxr_unpack::dispatch_if53(
                            pipes,
                            list,
                            src_ib_va,
                            ib_byte_off,
                            aligned_len.min(u64::from(u32::MAX)) as u32,
                            dst_ib_va,
                            tri_count,
                            flip_winding,
                            vertex_count,
                        );
                        dispatched_unpack = true;
                        if53_count += 1;
                        (42u32, dst_ib_va, tri_count * 3)
                    }
                } else {
                    let Some(norm_if) =
                        normalize_index_format(index_format, index_count, index_buffer_va)
                    else {
                        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
                        rt.stats.skipped_missing_va += 1;
                        return dispatched_unpack;
                    };
                    let spans = geometry_buffer_spans(g);
                    let len = spans.index.map_or(1, |(_, l)| l);
                    let mut fell_back = false;
                    let Some(ib) = resolve_shadow_va(
                        list,
                        index_buffer_va,
                        len,
                        index_format_bytes(index_format).max(2),
                        &mut fell_back,
                    ) else {
                        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
                        rt.stats.skipped_missing_va += 1;
                        return dispatched_unpack;
                    };
                    if fell_back {
                        fallback_copies += 1;
                    }
                    (norm_if, ib, index_count)
                };

                let host_xform = if has_verts && transform_va != 0 {
                    let mut fell_back = false;
                    let Some(xf) = resolve_shadow_va(list, transform_va, 48, 16, &mut fell_back)
                    else {
                        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
                        rt.stats.skipped_missing_va += 1;
                        return dispatched_unpack;
                    };
                    if fell_back {
                        fallback_copies += 1;
                    }
                    xf
                } else {
                    0
                };

                Some(D3D12_RAYTRACING_GEOMETRY_DESC {
                    Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                    Flags: flags,
                    Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                        Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                            Transform3x4: host_xform,
                            IndexFormat: DXGI_FORMAT(host_if as i32),
                            VertexFormat: DXGI_FORMAT(host_vf as i32),
                            IndexCount: host_ic,
                            VertexCount: vertex_count,
                            IndexBuffer: host_ib,
                            VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                                StartAddress: host_vb,
                                StrideInBytes: host_stride,
                            },
                        },
                    },
                })
            }
            _ => {
                let spans = geometry_buffer_spans(g);
                let (vb_align, ib_align) = match g.kind {
                    TitleGeometryKind::Triangles {
                        vertex_format,
                        index_format,
                        ..
                    } => (
                        vertex_format_align(vertex_format),
                        index_format_bytes(index_format).max(2),
                    ),
                    TitleGeometryKind::Aabbs { .. } => (8, 4),
                };
                translate_geometry_desc(g, |va| {
                    let (len, align) = if spans.vertex_or_aabb.is_some_and(|(a, _)| a == va) {
                        (spans.vertex_or_aabb.unwrap().1, vb_align)
                    } else if spans.index.is_some_and(|(a, _)| a == va) {
                        (spans.index.unwrap().1, ib_align)
                    } else if spans.transform.is_some_and(|(a, _)| a == va) {
                        (spans.transform.unwrap().1, 16)
                    } else {
                        (1, 4)
                    };
                    let mut fell_back = false;
                    let resolved = resolve_shadow_va(list, va, len, align, &mut fell_back);
                    if fell_back {
                        fallback_copies += 1;
                    }
                    resolved
                })
            }
        };
        let Some(geom) = geom_opt else {
            let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
            rt.stats.skipped_missing_va += 1;
            return dispatched_unpack;
        };
        host_geoms.push(geom);
    }

    if dispatched_unpack && let Some(u_res) = &unpack_res {
        record_transition_now(
            list,
            u_res,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        );
        list.dxr_unpack_scratch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_srv(true);
    }

    if crate::dxr_faces::record_blas_faces(device, list, dest_va, &host_geoms) {
        dispatched_unpack = true;
        list.time_tag("dxr_blas");
    }

    let mut flags = sanitize_build_flags(raw_flags);
    if is_rehydrate && fast_build_rehydrate() {
        flags &= !(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE
            | D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_MINIMIZE_MEMORY);
        flags |= D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD;
    }
    let wants_update = flags.contains(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE);

    let (source_gpu_va, source_res) = if wants_update && source_va != 0 {
        let rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
        match rt.registry.lookup_with_resource(source_va, AsKind::Blas) {
            Some((va, res, _, true)) => (va, Some(res)),
            _ => {
                flags &= !D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE;
                (0, None)
            }
        }
    } else {
        if wants_update {
            flags &= !D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE;
        }
        (0, None)
    };
    let is_update = source_res.is_some();
    let allow_update = flags.contains(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE);
    // Static BLASes (never a PERFORM_UPDATE source) may be compacted later.
    let compactable = compact_enabled() && !allow_update && !is_update;
    if compactable {
        flags |= D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION;
    }

    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
        Flags: flags,
        NumDescs: host_geoms.len() as u32,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            pGeometryDescs: host_geoms.as_ptr(),
        },
    };
    let prebuild = query_prebuild_info(device5, &inputs);
    if prebuild.ResultDataMaxSizeInBytes == 0 {
        return dispatched_unpack;
    }
    let scratch_bytes = choose_scratch_size(
        prebuild.ScratchDataSizeInBytes,
        prebuild.UpdateScratchDataSizeInBytes,
        is_update,
    );

    let (scratch_gpu_va, scratch_res, wrapped) = {
        let mut scratch = list.dxr_scratch.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(got) = scratch.alloc(device, scratch_bytes, &mut retired) else {
            return dispatched_unpack;
        };
        got
    };
    let (dest_gpu_va, dest_res) = {
        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
        let Ok((d_va, d_res)) = rt.registry.ensure_compactable(
            device,
            dest_va,
            prebuild.ResultDataMaxSizeInBytes,
            AsKind::Blas,
            allow_update,
            compactable,
            &mut retired,
        ) else {
            return dispatched_unpack;
        };
        rt.stats.fallback_scratch_copies += fallback_copies;
        rt.stats.vf16_unpacked += vf16_count;
        rt.stats.if53_unpacked += if53_count;
        if wrapped {
            rt.stats.scratch_wraps += 1;
        }
        if is_rehydrate {
            rt.stats.rehydrated += 1;
        } else if is_update {
            rt.stats.blas_updated += 1;
        } else {
            rt.stats.blas_built += 1;
        }
        (d_va, d_res)
    };

    list.keep(&dest_res);
    list.keep(&scratch_res);
    if let Some(src) = &source_res {
        list.keep(src);
    }
    for old in &retired {
        list.keep(old);
    }

    if wrapped || is_update {
        record_uav_barrier_now(list);
    }

    let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
        DestAccelerationStructureData: dest_gpu_va,
        Inputs: inputs,
        SourceAccelerationStructureData: source_gpu_va,
        ScratchAccelerationStructureData: scratch_gpu_va,
    };
    #[cfg(feature = "diagnostics")]
    list.note_read(
        || {
            let first = geometries.first().map(|g| match g.kind {
                TitleGeometryKind::Triangles {
                    transform_va,
                    index_format,
                    vertex_format,
                    index_count,
                    vertex_count,
                    vertex_stride,
                    ..
                } => format!(
                    "tri vf={vertex_format} if={index_format} vc={vertex_count} ic={index_count} st={vertex_stride} xf={:#x}",
                    transform_va
                ),
                TitleGeometryKind::Aabbs { count, stride, .. } => {
                    format!("aabb n={count} st={stride}")
                }
            });
            format!(
                "dxr blas rehyd={is_rehydrate} upd={is_update} geoms={} {} flags={:#x} dest={:#x} sz={}",
                host_geoms.len(),
                first.unwrap_or_default(),
                flags.0,
                dest_va,
                prebuild.ResultDataMaxSizeInBytes
            )
        },
        (dest_gpu_va, dest_gpu_va.saturating_add(prebuild.ResultDataMaxSizeInBytes)),
    );
    let Some(list4) = list.list.list4() else {
        return dispatched_unpack;
    };
    // SAFETY: `list4` is open with all held barriers flushed; `dest`, `source`,
    // `scratch`, and all geometry buffers are live and kept on `list`.
    unsafe {
        list4.BuildRaytracingAccelerationStructure(&desc, None);
    }
    dispatched_unpack
}

fn execute_tlas_build(
    device: &ID3D12Device,
    device5: &ID3D12Device5,
    list: &crate::host::HostList,
    build: &PendingBuild,
) {
    if build.dest_va == 0 {
        return;
    }
    if compact_enabled() {
        compact_step(device, list);
    }
    let mut flags = sanitize_build_flags(build.flags);
    if fast_build_tlas() {
        flags &= !(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE
            | D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_MINIMIZE_MEMORY);
        flags |= D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD;
    }
    let wants_update = flags.contains(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE);

    // With compaction on, the BLAS-address serial this build is recorded
    // against stays in the registry's in-flight set (registered under the
    // remap's lock) until the list completes or is discarded ([`TlasTicket`]).
    let compacting = compact_enabled();
    let (instance_gpu_va, remap_stats, move_serial_now, build_epoch_now, mut ticket) = if build.instance_count > 0 {
        let Some(bytes_u64) = u64::from(build.instance_count).checked_mul(size_of::<TitleInstanceDesc>() as u64) else {
            return;
        };
        let Ok(bytes_usize) = usize::try_from(bytes_u64) else {
            return;
        };
        let mut src_descs = vec![TitleInstanceDesc::default(); build.instance_count as usize];
        let ok = crate::host::copy_mapped(
            src_descs.as_mut_ptr().cast::<u8>(),
            build.instance_descs_va as *const u8,
            bytes_usize,
            false,
        );
        if !ok {
            let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
            rt.stats.tlas_read_failed += 1;
            return;
        }
        let mut remapped = Vec::with_capacity(src_descs.len());
        let (stats, serial, build_epoch, ticket) = {
            let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
            let build_epoch = rt.registry.advance_tlas_epoch();
            let serial = rt.registry.move_serial();
            let ticket = compacting.then(|| TlasTicket::new(&mut rt.registry, build.dest_va, serial));
            let stats =
                remap_instance_descs(&src_descs, |va| rt.registry.lookup_blas_touch(va), &mut remapped);
            (stats, serial, build_epoch, ticket)
        };
        let Some((upload_va, upload_ptr)) = list.scratch(bytes_u64) else {
            return;
        };
        // SAFETY: `upload_ptr` is mapped for at least `bytes_usize` bytes on `list`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                remapped.as_ptr().cast::<u8>(),
                upload_ptr,
                bytes_usize,
            );
        }
        crate::dxr_faces::record_tlas_instances(device, list, build.dest_va, &src_descs);
        (upload_va, stats, serial, build_epoch, ticket)
    } else {
        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
        let serial = rt.registry.move_serial();
        let ticket = compacting.then(|| TlasTicket::new(&mut rt.registry, build.dest_va, serial));
        drop(rt);
        crate::dxr_faces::record_tlas_instances(device, list, build.dest_va, &[]);
        (0, RemapStats::default(), serial, 0, ticket)
    };

    let (source_gpu_va, source_res) = if wants_update && build.source_va != 0 {
        let rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
        match rt.registry.lookup_with_resource(build.source_va, AsKind::Tlas) {
            // A source TLAS built before a BLAS moved (compaction) forces a full rebuild.
            Some((va, res, _, true))
                if rt
                    .registry
                    .tlas_move_serial(build.source_va)
                    .is_none_or(|s| s >= move_serial_now) =>
            {
                (va, Some(res))
            }
            _ => {
                flags &= !D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE;
                (0, None)
            }
        }
    } else {
        if wants_update {
            flags &= !D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE;
        }
        (0, None)
    };
    let is_update = source_res.is_some();
    let allow_update = flags.contains(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE);

    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
        Flags: flags,
        NumDescs: build.instance_count,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            InstanceDescs: instance_gpu_va,
        },
    };
    let prebuild = query_prebuild_info(device5, &inputs);
    if prebuild.ResultDataMaxSizeInBytes == 0 {
        return;
    }
    let scratch_bytes = choose_scratch_size(
        prebuild.ScratchDataSizeInBytes,
        prebuild.UpdateScratchDataSizeInBytes,
        is_update,
    );

    let mut retired = Vec::new();
    let (scratch_gpu_va, scratch_res, scratch_sz, wrapped) = {
        let mut scratch = list.dxr_scratch.lock().unwrap_or_else(|e| e.into_inner());
        let Ok((s_va, s_res, w)) = scratch.alloc(device, scratch_bytes, &mut retired) else {
            return;
        };
        (s_va, s_res, scratch.size(), w)
    };
    let (dest_gpu_va, dest_res, tlas_va_changed, log_snapshot) = {
        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
        let prev_va = rt.registry.lookup(build.dest_va);
        let Ok((d_va, d_res)) = rt.registry.ensure(
            device,
            build.dest_va,
            prebuild.ResultDataMaxSizeInBytes,
            AsKind::Tlas,
            allow_update,
            &mut retired,
        ) else {
            return;
        };
        let va_changed = prev_va != Some(d_va);
        if let Some(t) = ticket.as_mut() {
            t.generation = rt.registry.tlas_generation(build.dest_va).unwrap_or(0);
        }
        if wrapped {
            rt.stats.scratch_wraps += 1;
        }
        rt.stats.tlas_built += 1;
        rt.stats.inst_mapped += u64::from(remap_stats.mapped);
        rt.stats.inst_null += u64::from(remap_stats.null_inactive);
        rt.stats.inst_missing += u64::from(remap_stats.missing);
        if rt.stats.tlas_built % 300 == 0 {
            let (swept, _) = rt.registry.sweep_stale_blas(sweep_tlas_age(), &mut retired);
            rt.stats.blas_swept += swept;
        }
        let should_log = rt.stats.tlas_built == 1 || rt.stats.tlas_built % 600 == 0;
        let snap = should_log.then(|| {
            (
                rt.registry.stats(),
                scratch_sz,
                rt.stats.blas_built,
                rt.stats.blas_updated,
                rt.stats.rehydrated,
                rt.stats.rehydrate_empty,
                rt.stats.tlas_built,
                rt.stats.copies,
                rt.stats.scratch_wraps,
                rt.stats.skipped_missing_va,
                rt.stats.fallback_scratch_copies,
                rt.stats.tlas_read_failed,
                rt.stats.inst_mapped,
                rt.stats.inst_null,
                rt.stats.inst_missing,
                rt.stats.vf16_unpacked,
                rt.stats.if53_unpacked,
                rt.stats.tlas_srvs_refreshed,
                rt.stats.blas_swept,
            )
        });
        (d_va, d_res, va_changed, snap)
    };
    if tlas_va_changed {
        let refreshed = crate::descriptor::host::refresh_tlas_srvs(build.dest_va, dest_gpu_va);
        if refreshed > 0 {
            let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
            rt.stats.tlas_srvs_refreshed += refreshed;
        }
    }

    list.keep(&dest_res);
    list.keep(&scratch_res);
    if let Some(src) = &source_res {
        list.keep(src);
    }
    for old in &retired {
        list.keep(old);
    }

    // Flush a global UAV barrier immediately before the TLAS build so all prior
    // BLAS builds (on this list and earlier lists in the queue) have completed.
    record_uav_barrier_now(list);

    let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
        DestAccelerationStructureData: dest_gpu_va,
        Inputs: inputs,
        SourceAccelerationStructureData: source_gpu_va,
        ScratchAccelerationStructureData: scratch_gpu_va,
    };
    #[cfg(feature = "diagnostics")]
    list.note_read(
        || {
            format!(
                "dxr tlas upd={is_update} inst={} mapped={} missing={} flags={:#x} dest={:#x} sz={}",
                build.instance_count,
                remap_stats.mapped,
                remap_stats.missing,
                flags.0,
                build.dest_va,
                prebuild.ResultDataMaxSizeInBytes
            )
        },
        (dest_gpu_va, dest_gpu_va.saturating_add(prebuild.ResultDataMaxSizeInBytes)),
    );
    let Some(list4) = list.list.list4() else {
        return;
    };
    // Recorded only now, after every early return: this TLAS build really
    // points at the BLAS addresses of `move_serial_now`. The confirmed serial
    // (what old-BLAS release goes by) moves only when `list` has completed.
    runtime()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .registry
        .set_tlas_move_serial(build.dest_va, move_serial_now, build_epoch_now);
    if let Some(t) = ticket.take() {
        list.hold_dxr_ticket(t);
    }
    // SAFETY: `list4` is open with held barriers flushed; `dest`, `source`,
    // `scratch`, and upload `InstanceDescs` are live and kept on `list`.
    unsafe {
        list4.BuildRaytracingAccelerationStructure(&desc, None);
    }
    record_uav_barrier_now(list);

    if let Some((
        reg,
        scratch_sz,
        blas_built,
        blas_updated,
        rehydrated,
        rehydrate_empty,
        tlas_built,
        copies,
        scratch_wraps,
        skipped_missing_va,
        fallback_scratch_copies,
        tlas_read_failed,
        inst_mapped,
        inst_null,
        inst_missing,
        vf16_unpacked,
        if53_unpacked,
        tlas_srvs_refreshed,
        blas_swept,
    )) = log_snapshot
    {
        tracing::info!(
            blas_live = reg.blas_count,
            tlas_live = reg.tlas_count,
            blas_mb = reg.blas_bytes / (1024 * 1024),
            tlas_mb = reg.tlas_bytes / (1024 * 1024),
            scratch_mb = scratch_sz / (1024 * 1024),
            blas_built,
            blas_updated,
            rehydrated,
            rehydrate_empty,
            tlas_built,
            copies,
            scratch_wraps,
            skipped_missing_va,
            fallback_scratch_copies,
            tlas_read_failed,
            inst_mapped,
            inst_null,
            inst_missing,
            vf16_unpacked,
            if53_unpacked,
            tlas_srvs_refreshed,
            blas_swept,
            scratch_created_count = SCRATCH_CREATED_COUNT.load(Ordering::Relaxed),
            scratch_created_mb = SCRATCH_CREATED_BYTES.load(Ordering::Relaxed) / (1024 * 1024),
            scratch_max_mb = SCRATCH_MAX_BYTES.load(Ordering::Relaxed) / (1024 * 1024),
            spare_mb = spare_scratch_bytes() / (1024 * 1024),
            "native DXR shadow build status (VICTORY_NATIVE_DXR=1)"
        );
    }
}

fn execute_copy(
    device: &ID3D12Device,
    list: &crate::host::HostList,
    copy: PendingCopy,
) {
    let Some(mode) = translate_copy_mode(copy.mode) else {
        return;
    };
    if copy.dest_va == 0 || copy.source_va == 0 {
        return;
    }
    let mut retired = Vec::new();
    let (dest_gpu_va, dest_res, src_gpu_va, src_res) = {
        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
        let Some((s_va, s_res, s_size, s_kind, s_allow_update)) =
            rt.registry.lookup_any_with_resource(copy.source_va)
        else {
            return;
        };
        let Ok((d_va, d_res)) = rt.registry.ensure(
            device,
            copy.dest_va,
            s_size,
            s_kind,
            s_allow_update,
            &mut retired,
        ) else {
            return;
        };
        rt.stats.copies += 1;
        rt.registry.inherit_copy(
            copy.source_va,
            copy.dest_va,
            mode == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT,
        );
        if s_kind == AsKind::Blas {
            crate::dxr_faces::copy_blas(copy.source_va, copy.dest_va);
        }
        (d_va, d_res, s_va, s_res)
    };
    list.keep(&dest_res);
    list.keep(&src_res);
    for old in &retired {
        list.keep(old);
    }
    record_uav_barrier_now(list);
    let Some(list4) = list.list.list4() else {
        return;
    };
    // SAFETY: `list4` is open with held barriers flushed; source and
    // destination AS resources are live and kept.
    unsafe {
        list4.CopyRaytracingAccelerationStructure(dest_gpu_va, src_gpu_va, mode);
    }
    record_uav_barrier_now(list);
}

#[cfg(test)]
mod tests {
    use super::{
        AS_BYTE_ALIGNMENT, BlasLutEntry, DxrCommand, GeometrySpans, PC_BUILD_FLAGS_MASK,
        PendingBuild, PendingCopy, PendingRehydrate, RemapStats, TitleGeometryDesc,
        TitleGeometryKind, TitleInstanceDesc, align_as_size, choose_scratch_size,
        discard_pending, geometry_buffer_spans, lookup_blas_lut, normalize_index_format,
        normalize_vertex_format, normalize_vertex_stride, remap_instance_descs,
        sanitize_build_flags, scratch_bump_alloc, store_pending, take_pending,
        translate_copy_mode, translate_geometry_desc,
    };
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE,
        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT,
        D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
        D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
    };

    #[test]
    fn is_stale_blas_respects_epoch_age_and_disable() {
        assert!(!super::is_stale_blas(1200, 100, 0));
        assert!(!super::is_stale_blas(1200, 100, 1200));
        assert!(super::is_stale_blas(1300, 100, 1200));
        assert!(!super::is_stale_blas(50, 100, 10));
    }

    #[test]
    fn align_as_size_rounds_to_256() {
        assert_eq!(align_as_size(0), AS_BYTE_ALIGNMENT);
        assert_eq!(align_as_size(1), 256);
        assert_eq!(align_as_size(256), 256);
        assert_eq!(align_as_size(257), 512);
        assert_eq!(align_as_size(1024 * 1024 + 13), 1024 * 1024 + 256);
    }

    #[test]
    fn choose_scratch_size_selects_build_or_update() {
        assert_eq!(choose_scratch_size(4000, 1000, false), 4096);
        assert_eq!(choose_scratch_size(4000, 1000, true), 1024);
        assert_eq!(choose_scratch_size(0, 0, true), 256);
    }

    #[test]
    fn remap_instance_descs_rewrites_blas_va_and_preserves_fields() {
        let src = [
            TitleInstanceDesc {
                transform: [1.0, 0.0, 0.0, 10.0, 0.0, 1.0, 0.0, 20.0, 0.0, 0.0, 1.0, 30.0],
                instance_id_and_mask: 0xFF_00_0042,
                // Includes Xbox TAPU16 extended flag bits (0xC0) alongside PC flags (0x05).
                contribution_and_flags: 0xC5_00_0007,
                acceleration_structure: 0x1000_0000,
            },
            TitleInstanceDesc {
                acceleration_structure: 0,
                ..Default::default()
            },
            TitleInstanceDesc {
                instance_id_and_mask: 0x01_00_0009,
                acceleration_structure: 0x2000_0000,
                ..Default::default()
            },
        ];
        let mut out = Vec::new();
        let stats = remap_instance_descs(
            &src,
            |va| (va == 0x1000_0000).then_some(0xBEEF_0000),
            &mut out,
        );
        assert_eq!(
            stats,
            RemapStats {
                mapped: 1,
                null_inactive: 1,
                missing: 1,
            }
        );
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].acceleration_structure, 0xBEEF_0000);
        assert_eq!(out[0].transform, src[0].transform);
        assert_eq!(out[0].instance_id_and_mask, 0xFF_00_0042);
        assert_eq!(out[0].contribution_and_flags, 0x05_00_0007);
        assert_eq!(out[1].acceleration_structure, 0);
        assert_eq!(out[2].acceleration_structure, 0);
    }

    #[test]
    fn translate_triangle_geometry_resolves_vas_and_optional_fields() {
        let title = TitleGeometryDesc {
            flags: 1,
            kind: TitleGeometryKind::Triangles {
                transform_va: 0x3000,
                index_format: 57, // DXGI_FORMAT_R16_UINT
                vertex_format: 6, // DXGI_FORMAT_R32G32B32_FLOAT
                index_count: 36,
                vertex_count: 24,
                index_buffer_va: 0x2000,
                vertex_buffer_va: 0x1000,
                vertex_stride: 12,
            },
        };
        let host = translate_geometry_desc(&title, |va| Some(va + 0xA000_0000)).unwrap();
        assert_eq!(host.Type, D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES);
        assert_eq!(host.Flags.0, 1);
        // SAFETY: `Type` is `TRIANGLES`.
        let tri = unsafe { host.Anonymous.Triangles };
        assert_eq!(tri.Transform3x4, 0xA000_3000);
        assert_eq!(tri.IndexBuffer, 0xA000_2000);
        assert_eq!(tri.VertexBuffer.StartAddress, 0xA000_1000);
        assert_eq!(tri.VertexBuffer.StrideInBytes, 12);
        assert_eq!(tri.IndexCount, 36);
        assert_eq!(tri.VertexCount, 24);
        assert_eq!(tri.IndexFormat.0, 57);
        assert_eq!(tri.VertexFormat.0, 6);

        // Missing required vertex buffer fails translation cleanly.
        assert!(translate_geometry_desc(&title, |_| None).is_none());
    }

    #[test]
    fn translate_aabb_geometry_resolves_va() {
        let title = TitleGeometryDesc {
            flags: 0,
            kind: TitleGeometryKind::Aabbs {
                count: 8,
                aabbs_va: 0x4000,
                stride: 24,
            },
        };
        let host = translate_geometry_desc(&title, |va| Some(va + 0xB000_0000)).unwrap();
        assert_eq!(
            host.Type,
            D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS
        );
        // SAFETY: `Type` is `PROCEDURAL_PRIMITIVE_AABBS`.
        let aabbs = unsafe { host.Anonymous.AABBs };
        assert_eq!(aabbs.AABBCount, 8);
        assert_eq!(aabbs.AABBs.StartAddress, 0xB000_4000);
        assert_eq!(aabbs.AABBs.StrideInBytes, 24);
    }

    #[test]
    fn pending_token_slab_round_trips_and_discards() {
        let t1 = store_pending(DxrCommand::Build(PendingBuild {
            dest_va: 0x1000,
            source_va: 0,
            flags: 4,
            is_tlas: true,
            instance_count: 12,
            instance_descs_va: 0x2000,
            geometries: Vec::new(),
        }));
        let t2 = store_pending(DxrCommand::Copy(PendingCopy {
            dest_va: 0x3000,
            source_va: 0x1000,
            mode: 1,
        }));
        let t3 = store_pending(DxrCommand::Rehydrate(PendingRehydrate {
            dest_va: 0x4000,
            source_va: 0x5000,
            size: 8192,
            flags: 0x4000_0004,
            geometries: Vec::new(),
        }));

        assert!(matches!(
            take_pending(t1),
            Some(DxrCommand::Build(ref b)) if b.is_tlas && b.instance_count == 12
        ));
        assert!(take_pending(t1).is_none());
        assert!(matches!(
            take_pending(t2),
            Some(DxrCommand::Copy(c)) if c.dest_va == 0x3000 && c.mode == 1
        ));

        let mut leftover = vec![t2, t3];
        discard_pending(&mut leftover);
        assert!(leftover.is_empty());
        assert!(take_pending(t3).is_none());
    }

    #[test]
    fn sanitize_build_flags_strips_xbox_dehydrate_bit() {
        let xbox_dehydrate = 0x4000_0000_u32;
        assert_eq!(sanitize_build_flags(xbox_dehydrate | 0x05).0, 0x05);
        assert_eq!(
            sanitize_build_flags(u32::MAX).0 as u32,
            PC_BUILD_FLAGS_MASK
        );
    }

    #[test]
    fn translate_copy_mode_accepts_pc_and_rejects_xbox_compress() {
        assert_eq!(
            translate_copy_mode(0),
            Some(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE)
        );
        assert_eq!(
            translate_copy_mode(1),
            Some(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT)
        );
        assert_eq!(translate_copy_mode(0x8000_0005), None);
        assert_eq!(translate_copy_mode(0x8000_0006), None);
    }

    #[test]
    fn geometry_buffer_spans_computes_minimal_ranges() {
        let tri = TitleGeometryDesc {
            flags: 1,
            kind: TitleGeometryKind::Triangles {
                transform_va: 0x9000,
                index_format: 57, // R16_UINT
                vertex_format: 6, // R32G32B32_FLOAT
                index_count: 30,
                vertex_count: 10,
                index_buffer_va: 0x2000,
                vertex_buffer_va: 0x1000,
                vertex_stride: 16,
            },
        };
        assert_eq!(
            geometry_buffer_spans(&tri),
            GeometrySpans {
                vertex_or_aabb: Some((0x1000, 9 * 16 + 12)),
                index: Some((0x2000, 30 * 2)),
                transform: Some((0x9000, 48)),
            }
        );

        let aabb = TitleGeometryDesc {
            flags: 0,
            kind: TitleGeometryKind::Aabbs {
                count: 4,
                aabbs_va: 0x5000,
                stride: 32,
            },
        };
        assert_eq!(
            geometry_buffer_spans(&aabb),
            GeometrySpans {
                vertex_or_aabb: Some((0x5000, 3 * 32 + 24)),
                index: None,
                transform: None,
            }
        );
    }

    #[test]
    fn lookup_blas_lut_binary_searches_sorted_entries() {
        let lut = [
            BlasLutEntry {
                title_va: 0x1000,
                host_gpu_va: 0xAAAA_1000,
            },
            BlasLutEntry {
                title_va: 0x3000,
                host_gpu_va: 0xAAAA_3000,
            },
            BlasLutEntry {
                title_va: 0x8000,
                host_gpu_va: 0xAAAA_8000,
            },
        ];
        assert_eq!(lookup_blas_lut(&lut, 0), None);
        assert_eq!(lookup_blas_lut(&lut, 0x1000), Some(0xAAAA_1000));
        assert_eq!(lookup_blas_lut(&lut, 0x8000), Some(0xAAAA_8000));
        assert_eq!(lookup_blas_lut(&lut, 0x2000), None);
    }

    #[test]
    fn normalize_formats_converts_xbox_typeless_indices_and_vertices() {
        assert_eq!(normalize_index_format(53, 12, 0x1000), Some(57));
        assert_eq!(normalize_index_format(39, 12, 0x1000), Some(42));
        assert_eq!(normalize_index_format(53, 0, 0x1000), Some(0));
        assert_eq!(normalize_index_format(57, 12, 0), Some(0));
        assert_eq!(normalize_index_format(999, 12, 0x1000), None);

        assert_eq!(normalize_vertex_format(6), Some(6));
        assert_eq!(normalize_vertex_format(5), Some(6));
        assert_eq!(normalize_vertex_format(16), Some(16));
        assert_eq!(normalize_vertex_format(15), Some(16));
        assert_eq!(normalize_vertex_format(999), None);

        assert_eq!(normalize_vertex_stride(8), 8);
        assert_eq!(normalize_vertex_stride(12), 12);
        assert_eq!(normalize_vertex_stride(32776), 8);
    }

    #[test]
    fn scratch_bump_alloc_packs_slices_and_flags_wrap() {
        assert_eq!(scratch_bump_alloc(0, 1024, 300), Some((0, 512, false)));
        assert_eq!(scratch_bump_alloc(512, 1024, 512), Some((512, 1024, false)));
        assert_eq!(scratch_bump_alloc(1024, 1024, 256), Some((0, 256, true)));
        assert_eq!(scratch_bump_alloc(0, 1024, 2048), None);
    }

    #[test]
    fn compact_candidate_eligibility() {
        use super::{CompactInfo, is_compact_eligible};
        let ok = CompactInfo {
            is_blas: true,
            compactable: true,
            compacted: false,
            declined: false,
            pending: false,
            size: 1 << 20,
            build_epoch: 10,
            last_seen_tlas: 12,
        };
        assert!(is_compact_eligible(&ok, 14));
        assert!(!is_compact_eligible(&ok, 13), "built < 4 epochs ago");
        assert!(!is_compact_eligible(&CompactInfo { last_seen_tlas: 10, ..ok }, 20), "never touched since build");
        assert!(!is_compact_eligible(&CompactInfo { size: 64 * 1024, ..ok }, 20), "<= 64 KiB");
        assert!(!is_compact_eligible(&CompactInfo { compactable: false, ..ok }, 20));
        assert!(!is_compact_eligible(&CompactInfo { compacted: true, ..ok }, 20));
        assert!(!is_compact_eligible(&CompactInfo { declined: true, ..ok }, 20));
        assert!(!is_compact_eligible(&CompactInfo { pending: true, ..ok }, 20), "already in a batch");
        assert!(!is_compact_eligible(&CompactInfo { is_blas: false, ..ok }, 20));
    }

    #[test]
    fn pick_largest_orders_by_size_then_va_and_truncates() {
        let mut v = vec![(0x30u64, 100u64), (0x10, 500), (0x20, 500), (0x40, 50)];
        super::pick_largest(&mut v, 3, |&(va, size)| (size, va));
        assert_eq!(v, vec![(0x10, 500), (0x20, 500), (0x30, 100)]);
    }

    #[test]
    fn compact_slots_ready_only_when_all_written() {
        use super::slots_ready;
        assert!(!slots_ready(&[]));
        assert!(!slots_ready(&[1, u64::MAX, 3]));
        assert!(slots_ready(&[0, 1, 2]));
    }

    #[test]
    fn compact_size_threshold_is_0_9_and_64k_aware() {
        use super::should_compact;
        let mb = 10 * 256 * 1024; // 0.9 x mb is a 256-byte multiple
        assert!(should_compact(mb / 2, mb));
        assert!(should_compact(9 * mb / 10, mb), "exactly 0.9 passes");
        assert!(!should_compact(9 * mb / 10 + 256, mb), "> 0.9 rejected");
        assert!(!should_compact(mb, mb));
        assert!(!should_compact(0, mb));
        assert!(!should_compact(u64::MAX, mb));
        assert!(!should_compact(2 * mb, mb), "garbage larger than source");
        // 64 KiB committed-buffer rounding: 90 KiB -> 40 KiB frees a 64 KiB page.
        assert!(should_compact(40 * 1024, 90 * 1024));
        // 64 KiB -> 32 KiB passes 0.9 but both round to 64 KiB: no real saving.
        assert!(!should_compact(32 * 1024, 64 * 1024));
    }

    #[test]
    fn deferred_release_has_no_age_fallback() {
        use super::{deferred_release_ready, min_serial};
        assert_eq!(min_serial([5u64, 3, 9].into_iter()), Some(3));
        assert_eq!(min_serial(std::iter::empty()), None);
        // every TLAS confirmed at/after the swap tag, nothing older in flight -> release
        assert!(deferred_release_ready(3, Some(3)));
        assert!(deferred_release_ready(3, Some(7)));
        // a TLAS (or in-flight build) older than the swap may still point at it -> hold, forever
        assert!(!deferred_release_ready(4, Some(3)));
        // no TLAS registered and none in flight -> nothing can reference it
        assert!(deferred_release_ready(1, None));
    }

    #[test]
    fn blas_realloc_is_a_move_only_with_compaction_on() {
        use super::realloc_is_move;
        assert!(realloc_is_move(true, true));
        assert!(!realloc_is_move(false, true), "compaction off: freed with the list, as before");
        assert!(!realloc_is_move(true, false), "TLAS reallocations are not BLAS moves");
        assert!(!realloc_is_move(false, false));
    }

    #[test]
    fn release_floor_takes_min_of_confirmed_and_inflight() {
        use super::release_floor;
        assert_eq!(release_floor(None, None), None);
        assert_eq!(release_floor(Some(5), None), Some(5));
        assert_eq!(release_floor(None, Some(2)), Some(2));
        assert_eq!(release_floor(Some(5), Some(2)), Some(2));
        assert_eq!(release_floor(Some(1), Some(2)), Some(1));
    }

    #[test]
    fn release_floor_for_born_ignores_dormant_tlas() {
        use super::{deferred_release_ready, release_floor_for_born};
        // Dormant TLAS last built at epoch 10 (confirmed 514); active TLASes at epoch 500 (confirmed 6000).
        let tlases = [(10, 514), (500, 6000), (500, 5999)];
        // BLAS born at epoch 11 cannot be in the dormant epoch-10 TLAS: releases at move_serial 5999.
        let floor_new = release_floor_for_born(11, &tlases, Some(6000));
        assert_eq!(floor_new, Some(5999));
        assert!(deferred_release_ready(5999, floor_new));
        // BLAS born at epoch 10 (or earlier) MAY still be in the dormant TLAS: stays pinned at 514.
        let floor_old = release_floor_for_born(10, &tlases, Some(6000));
        assert_eq!(floor_old, Some(514));
        assert!(!deferred_release_ready(520, floor_old));
        // In-flight TLAS build still caps the floor even for new BLASes.
        assert_eq!(release_floor_for_born(11, &tlases, Some(5500)), Some(5500));
    }

    #[test]
    fn inflight_serials_is_a_multiset() {
        let mut s = super::InflightSerials::default();
        assert_eq!(s.min(), None);
        s.add(7);
        s.add(3);
        s.add(3);
        assert_eq!((s.min(), s.len()), (Some(3), 3));
        s.remove(3);
        assert_eq!(s.min(), Some(3), "one of two 3s still in flight");
        s.remove(3);
        assert_eq!(s.min(), Some(7));
        s.remove(42); // unknown serial: no-op
        s.remove(7);
        assert_eq!((s.min(), s.len()), (None, 0));
    }

    #[test]
    fn tlas_ticket_leaves_inflight_set_on_drop_or_completion() {
        use super::{AsRegistry, TlasTicket, drain_tlas_tickets};
        let mut reg = AsRegistry::new();
        let dropped = TlasTicket::new(&mut reg, 0x1000, 4);
        let completed = TlasTicket::new(&mut reg, 0x2000, 6);
        assert_eq!(reg.release_floor(), Some(4));
        drop(dropped); // discarded list / early return
        completed.complete(); // list ran (no TLAS entry: confirm is a no-op)
        drain_tlas_tickets(&mut reg);
        assert_eq!(reg.inflight_tlas_builds(), 0);
        assert_eq!(reg.release_floor(), None);
    }

    #[test]
    fn compact_markers_have_own_256_byte_areas() {
        use super::{COMPACT_BACK_BYTES, COMPACT_MARKERS, COMPACT_SLOTS, compact_marker_offset};
        assert!(COMPACT_MARKERS >= COMPACT_SLOTS, "one step records >= 1 copy");
        assert!(compact_marker_offset(0) >= (COMPACT_SLOTS as u64) * 8);
        for k in 0..COMPACT_MARKERS {
            let off = compact_marker_offset(k);
            assert_eq!(off % 256, 0);
            assert!(off + 256 <= COMPACT_BACK_BYTES);
            if k > 0 {
                assert!(off >= compact_marker_offset(k - 1) + 256);
            }
        }
    }

    #[test]
    fn compact_batch_finishes_only_with_no_pending_steps() {
        use super::compact_batch_finished;
        assert!(!compact_batch_finished(3, 5, 0), "entries left");
        assert!(!compact_batch_finished(5, 5, 1), "a step's marker not seen yet");
        assert!(compact_batch_finished(5, 5, 0));
    }
}
