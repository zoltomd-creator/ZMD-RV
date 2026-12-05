//! Extended live-gameplay HLSL compute shaders sharing root signature `RS_EXT`.
//!
//! Uses reverse-engineered engine data directly:
//! - Exact per-pixel `IS_INTERIOR` flag from Scene Stencil `(0, 464)` bit 3 (`0x08`)
//! - Exact GBuffer world normals `(1, 16)` (12+12-bit octahedral)
//! - Source-level `CS_ScreenProbe_RayMiss` sky-miss & firefly suppression
//! - Dual-output `CS_ScreenProbes_TemporalResolve` diffuse + rough-specular GI
//! - Interior-accurate reflection (`CS_RayMiss` + `CS_TemporalResolve*`), alpha
//!   froxel (`CS_SpatialFilterAlpha`), and air inscattering stand-ins
//! - `LIGHTFLAG_INTERIOR_ONLY` / `LIGHTFLAG_EXTERIOR_ONLY` local light filtering
//! - Depth-based laser sight and GPU particle collision stand-ins

pub(super) const SOURCE_EXT: &str = r#"
#define RS_EXT "RootConstants(num32BitConstants=16, b0), DescriptorTable(SRV(t0)), DescriptorTable(SRV(t1)), DescriptorTable(SRV(t2)), DescriptorTable(UAV(u0)), DescriptorTable(UAV(u6)), UAV(u1), UAV(u2), UAV(u3), UAV(u4), UAV(u5), StaticSampler(s0, filter = FILTER_MIN_MAG_MIP_LINEAR)"
#define CX 64
#define CY 36
#define CELLS (CX * CY)
#define PX 160
#define PY 90
#define BANDS 8
#define LOCAL_RAW (PX * PY + BANDS)
#define LOCAL_AT  (LOCAL_RAW + PX * PY)
#define TITLE_AT 192
#define SCALE_AT 200
#define INT_SCALE_AT 204
#define TALLY 64
#define BINS 32
#define PROBE_AT 208
#define BOUNCE_AT 224
#define INT_MEAN_AT 240
#define OUT_FROM 0.1
#define OUT_TO 0.25
#define LIT_FROM 0.02
#define LIT_TO 0.06
#define CACHED_W 640
#define CACHED_H 360
#define EXTRA_HAS_STENCIL 80
#define EXTRA_INT_MASK 84
#define EXTRA_EXT_MASK 88
#define EXTRA_LIGHTS 128
#define MAX_LIGHTS 32
#define EXTRA_DEPTH 1152

cbuffer Set : register(b0) {
    float level; float constant; float strength; float radius;
    float near; float tan_y; uint width; uint height;
    float follow; float most; float air; uint probe;
    float jump; float fresh; float dt; uint extra_u;
};
RWStructuredBuffer<float4> cells : register(u1);
RWStructuredBuffer<float4> points : register(u2);
RWByteAddressBuffer stats : register(u3);
RWStructuredBuffer<float4> sky : register(u4);
RWByteAddressBuffer extra : register(u5);
static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);

float energy(float3 c) {
    return max(dot(c, LUMA), 0.65 * max(c.r, max(c.g, c.b)));
}

bool ok1(float v) { return !(isnan(v) || isinf(v)); }
bool ok3(float3 v) { return !(any(isnan(v)) || any(isinf(v))); }

#ifndef AMBIENT_FILTER
#define AMBIENT_FILTER 2
#endif
bool garbage(float3 c) {
#if AMBIENT_FILTER == 0
    return false;
#else
    if (!ok3(c) || any(c < 0.0)) return true;
    float lo = min(c.r, c.b);
    float hi = max(c.r, c.b);
    bool magenta = c.g < 0.1 * lo && lo > 0.35 * hi && hi > 0.15;
    bool green = c.g > 1.8 * max(c.r, c.b) && c.g > 0.05;
#if AMBIENT_FILTER >= 2
    bool blue = c.b > 2.5 * c.g && c.b > c.r && c.b > 0.02;
    return magenta || green || blue;
#else
    return magenta || green;
#endif
#endif
}

// Sky-blue hue detector for interior leak suppression (daylight sky is
// ~0.45:0.68:1.0, where b > 1.18 * max(r, g) and b > 1.35 * r).
bool is_sky_tinted(float3 c) {
    return c.b > 1.16 * max(c.r, c.g) && c.b > 1.32 * c.r && c.b > 0.015;
}

float title_light() { return asfloat(stats.Load(TITLE_AT)); }

float4 sky_probe_mean() { return asfloat(stats.Load4(PROBE_AT)); }

float outdoors_of(float t) {
    float shown = max(dot(cells[CELLS].rgb, LUMA), 1e-6);
    return smoothstep(OUT_FROM, OUT_TO, t / shown);
}

float sky_lit_of(float t) {
    float4 sky_probe = sky_probe_mean();
    if (sky_probe.w <= 0.0) return 1.0;
    return smoothstep(LIT_FROM, LIT_TO, t / max(energy(sky_probe.rgb), 1e-6));
}

float noise_at(int2 p) {
    return frac(52.9829189 * frac(dot(float2(p), float2(0.06711056, 0.00583715))));
}

float3 unpack(uint v) {
    return float3(v & 511u, (v >> 9u) & 511u, (v >> 18u) & 511u) * exp2(float(v >> 27u) - 24.0);
}
uint pack(float3 c) {
    c = clamp(c, 0.0, 65408.0);
    float top = max(c.r, max(c.g, c.b));
    int e = clamp(int(floor(log2(max(top, 1e-9)))) + 16, 0, 31);
    float scale = exp2(float(24 - e));
    if (top * scale >= 511.5) { e = min(e + 1, 31); scale = exp2(float(24 - e)); }
    uint3 m = min(uint3(c * scale + 0.5), 511u);
    return m.r | (m.g << 9u) | (m.b << 18u) | (uint(e) << 27u);
}

struct CamFrame {
    float3 pos;
    float near_z;
    float3 right;
    float tan_x;
    float3 up;
    float tan_y;
    float3 forward;
    float far_z;
    bool valid;
};

CamFrame decode_view288(ByteAddressBuffer view_buf) {
    CamFrame cf;
    cf.pos = 0; cf.right = float3(1, 0, 0); cf.up = float3(0, 1, 0); cf.forward = float3(0, 0, 1);
    cf.near_z = 0.1; cf.far_z = 10000.0; cf.tan_x = 0.8; cf.tan_y = 0.45; cf.valid = false;
    float4 d0 = asfloat(view_buf.Load4(0));
    float4 d4 = asfloat(view_buf.Load4(16));
    float4 d8 = asfloat(view_buf.Load4(32));
    float4 d12 = asfloat(view_buf.Load4(48));
    float tx = d0.x, ty = d0.y, pa = d0.z, nz = d12.y, fz = d12.z;
    if (!ok1(tx) || !ok1(ty) || !ok1(pa) || !ok1(nz) || !ok1(fz)) return cf;
    if (tx < 0.01 || tx > 10.0 || ty < 0.01 || ty > 10.0 || nz < 1e-4 || nz > 100.0 || fz <= nz * 2.0 || fz >= 1e7) return cf;
    if (abs(pa - (-nz * fz / (fz - nz))) > 0.01 * nz) return cf;
    float3 r = float3(d4.x, d4.w, d8.z) / tx;
    float3 u = float3(d4.y, d8.x, d8.w) / ty;
    float3 f = float3(d4.z, d8.y, d12.x);
    float rl = length(r), ul = length(u), fl = length(f);
    if (!ok3(r) || !ok3(u) || !ok3(f) || rl < 1e-4 || ul < 1e-4 || fl < 1e-4) return cf;
    cf.right = r / rl;
    cf.up = u / ul;
    cf.forward = f / fl;
    cf.tan_x = tx;
    cf.tan_y = ty;
    cf.near_z = nz;
    cf.far_z = fz;
    float4 p0 = asfloat(view_buf.Load4(160));
    float4 p1 = asfloat(view_buf.Load4(176));
    float4 p2 = asfloat(view_buf.Load4(192));
    float4 p3 = asfloat(view_buf.Load4(208));
    float3 c12 = cross(p1.xyz, p2.xyz);
    float3 c20 = cross(p2.xyz, p0.xyz);
    float3 c01 = cross(p0.xyz, p1.xyz);
    float det = dot(p0.xyz, c12);
    if (!ok1(det) || abs(det) < 1e-6) return cf;
    float3 pos = (-p0.w * c12 - p1.w * c20 - p2.w * c01) / det;
    if (!ok3(pos) || abs(dot(p3.xyz, pos) + p3.w) > 0.05) return cf;
    cf.pos = pos;
    cf.valid = true;
    return cf;
}

CamFrame load_cam() {
    CamFrame cf;
    float4 a = asfloat(extra.Load4(0));
    float4 b = asfloat(extra.Load4(16));
    float4 c = asfloat(extra.Load4(32));
    float4 d = asfloat(extra.Load4(48));
    uint4 m = extra.Load4(64);
    cf.pos = a.xyz; cf.near_z = a.w;
    cf.right = b.xyz; cf.tan_x = b.w;
    cf.up = c.xyz; cf.tan_y = c.w;
    cf.forward = d.xyz; cf.far_z = d.w;
    cf.valid = m.z != 0u;
    return cf;
}

float3 world_to_view(CamFrame cf, float3 wp) {
    float3 rel = wp - cf.pos;
    return float3(dot(rel, cf.right), dot(rel, cf.up), dot(rel, cf.forward));
}

float3 world_dir_to_view(CamFrame cf, float3 wd) {
    return normalize(float3(dot(wd, cf.right), dot(wd, cf.up), dot(wd, cf.forward)));
}

float2 view_to_uv(CamFrame cf, float3 vp) {
    float inv_z = 1.0 / max(vp.z, 1e-4);
    float nx = vp.x * inv_z / cf.tan_x;
    float ny = vp.y * inv_z / cf.tan_y;
    return float2(nx * 0.5 + 0.5, 0.5 - ny * 0.5);
}

// Signed cached depth: negative values encode Scene Stencil bit 3 (0x08,
// DEFERRED_MATERIAL_INTERIOR) written by `cache_depth`.
float cached_signed_z_at(int2 p) {
    int2 q = clamp(p, int2(0, 0), int2(CACHED_W - 1, CACHED_H - 1));
    return asfloat(extra.Load(EXTRA_DEPTH + uint(q.y * CACHED_W + q.x) * 4u));
}

float cached_z_at(int2 p) {
    return abs(cached_signed_z_at(p));
}

bool stencil_cache_ready() {
    return extra.Load(EXTRA_HAS_STENCIL) != 0u;
}

// Depth-aware bilateral lookup of the exact per-pixel interior stencil bit
// cached in `extra[EXTRA_DEPTH..]`. Returns [0..1] interior confidence.
float cached_interior_at(float2 uv, float ref_z) {
    if (!stencil_cache_ready()) return 0.0;
    float2 g = uv * float2(CACHED_W, CACHED_H) - 0.5;
    int2 g0 = int2(floor(g));
    float2 f = saturate(g - float2(g0));
    float isum = 0.0, wsum = 0.0;
    for (int k = 0; k < 4; k++) {
        int2 pt = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(CACHED_W - 1, CACHED_H - 1));
        float sz = cached_signed_z_at(pt);
        float az = abs(sz);
        float bw = (k & 1 ? f.x : 1.0 - f.x) * (k >> 1 ? f.y : 1.0 - f.y);
        float dz = abs(az - ref_z) / max(ref_z, 0.15);
        float w = (bw + 1e-3) / (0.04 + dz * dz * 4.0);
        isum += w * (sz < 0.0 ? 1.0 : 0.0);
        wsum += w;
    }
    return wsum > 0.0 ? saturate(isum / wsum) : 0.0;
}

// 3x3 column interior summary for 3D volume/froxel passes (alpha & air).
float cached_col_interior(float2 uv) {
    if (!stencil_cache_ready()) return 0.0;
    int2 c = int2(uv * float2(CACHED_W, CACHED_H));
    float sum = 0.0;
    for (int dy = -2; dy <= 2; dy += 2) {
        for (int dx = -2; dx <= 2; dx += 2) {
            float sz = cached_signed_z_at(c + int2(dx, dy));
            sum += (sz < 0.0) ? 1.0 : 0.0;
        }
    }
    return sum / 9.0;
}

float3 cached_pos_vs(CamFrame cf, int2 p) {
    float z = cached_z_at(p);
    float2 ndc = (float2(p) + 0.5) / float2(CACHED_W, CACHED_H) * 2.0 - 1.0;
    return float3(ndc.x * cf.tan_x * z, -ndc.y * cf.tan_y * z, z);
}

float3 cached_normal_ws(CamFrame cf, int2 p) {
    float3 c = cached_pos_vs(cf, p);
    float3 l = cached_pos_vs(cf, p + int2(-1, 0));
    float3 r = cached_pos_vs(cf, p + int2(1, 0));
    float3 u = cached_pos_vs(cf, p + int2(0, -1));
    float3 d = cached_pos_vs(cf, p + int2(0, 1));
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n_vs = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n_vs, c) > 0.0) n_vs = -n_vs;
    return normalize(n_vs.x * cf.right + n_vs.y * cf.up + n_vs.z * cf.forward);
}

// Exact 12+12-bit octahedral GBuffer world normal decoding verified from
// `CS_ScreenProbes_TemporalResolve` and `TL_PS_PBR_MATERIAL_STANDARD`.
float3 decode_gbuf_normal_ws(float3 raw_rgb) {
    uint3 b = uint3(saturate(raw_rgb) * 255.0 + 0.5);
    uint packed24 = b.r | (b.g << 8u) | (b.b << 16u);
    float ox = float(packed24 & 0xfffu) * (2.0 / 4095.0) - 1.0;
    float oy = float((packed24 >> 12u) & 0xfffu) * (2.0 / 4095.0) - 1.0;
    float oz = 1.0 - abs(ox) - abs(oy);
    float t = saturate(-oz);
    ox += (ox >= 0.0) ? -t : t;
    oy += (oy >= 0.0) ? -t : t;
    float3 n = float3(ox, oy, oz);
    float len2 = dot(n, n);
    return len2 > 1e-6 ? n * rsqrt(len2) : float3(0, 0, 1);
}

float3 decode_oct12_ws(uint packed) {
    float ox = float(packed & 0xfffu) * (2.0 / 4095.0) - 1.0;
    float oy = float((packed >> 12u) & 0xfffu) * (2.0 / 4095.0) - 1.0;
    float oz = 1.0 - abs(ox) - abs(oy);
    float t = saturate(-oz);
    ox += (ox >= 0.0) ? -t : t;
    oy += (oy >= 0.0) ? -t : t;
    return normalize(float3(ox, oy, oz));
}

float3 decode_oct13_ws(uint packed) {
    float ox = float(packed & 0x1fffu) * (2.0 / 8191.0) - 1.0;
    float oy = float((packed >> 13u) & 0x1fffu) * (2.0 / 8191.0) - 1.0;
    float oz = 1.0 - abs(ox) - abs(oy);
    float t = saturate(-oz);
    ox += (ox >= 0.0) ? -t : t;
    oy += (oy >= 0.0) ? -t : t;
    return normalize(float3(ox, oy, oz));
}

// Camera-angle-invariant daylight bounce through windows/doors for interiors,
// anchored to the game's 6-face sky probe (`PROBE_AT`) and slowly decaying
// window visibility memory (`INT_MEAN_AT.a`). Drops smoothly to 0 at night and
// in windowless underground/closed rooms.
float3 interior_portal_floor(float window_mem) {
    if (window_mem <= 1e-4) return float3(0, 0, 0);
    float4 sp = sky_probe_mean();
    if (sp.w <= 0.0) return float3(0, 0, 0);
    float sp_luma = energy(max(sp.rgb, 0.0));
    float day_gate = smoothstep(0.15, 1.2, sp_luma);
    if (day_gate <= 0.0) return float3(0, 0, 0);
    float3 day_tint = lerp(float3(1.02, 0.99, 0.94) * sp_luma, max(sp.rgb, 0.0), 0.20);
    float3 portal = day_tint * (0.045 * day_gate * window_mem);
    float pl = dot(portal, LUMA);
    if (pl > 0.26) portal *= 0.26 / pl;
    return portal;
}

// Compute warm/neutral indoor room floor color from interior-only slow mean +
// multi-bounce buffer + camera-invariant daylight portal floor so turning away
// from windows never plunges sunlit rooms into darkness.
float3 room_bounce_base() {
    float4 im4 = asfloat(stats.Load4(INT_MEAN_AT));
    float3 slow_int = ok3(im4.rgb) ? max(im4.rgb, 0.0) : float3(0, 0, 0);
    float3 slow_glob = max(cells[CELLS].rgb, 0.0);
    float3 slow = dot(slow_int, LUMA) > 1e-6 ? slow_int : slow_glob;
    float4 b4 = asfloat(stats.Load4(BOUNCE_AT));
    float3 bounce = b4.a > 0.0 ? max(b4.rgb, 0.0) : slow;
    float3 base = lerp(slow, bounce, 0.25);
    // Desaturate excessive sky-blue bleed in the room average itself so indoor
    // corners stay warm/neutral rather than inheriting window sky tint.
    float bl = dot(base, LUMA);
    if (base.b > 1.2 * max(base.r, base.g) && bl > 1e-5) {
        float3 neutral = float3(1.02, 0.99, 0.94) * bl;
        base = lerp(base, neutral, 0.65);
    }
    float wmem = ok1(im4.a) ? saturate(im4.a) : 0.0;
    base = max(base, interior_portal_floor(wmem));
    // Gentle dark-adaptation floor so windowless interiors are grounded, never
    // crushed to pure #000000 black.
    return max(base, float3(0.018, 0.017, 0.015));
}

#if defined(RAYMISS) || defined(MIRROR_EXT) || defined(RAISE_EXT) || defined(SECONDARY_U32) || defined(SECONDARY_F32) || defined(SECONDARY_F16) || defined(ADD_LIGHTS) || defined(CACHE_DEPTH) || defined(TALLY_RAW) || defined(PLACE_EXT) || defined(GATHER_EXT)
Texture2D<float> depth : register(t0);

float3 seen(int2 p, float2 size) {
    float d = depth.Load(int3(clamp(p, int2(0, 0), int2(size) - 1), 0));
    float z = min(near / max(d, 1e-7), 1000.0);
    float2 ndc = (float2(p) + 0.5) / size * 2.0 - 1.0;
    return float3(ndc.x * tan_y * size.x / size.y * z, -ndc.y * tan_y * z, z);
}

float3 normal_at(int2 p, float2 size, out float3 c) {
    c = seen(p, size);
    float3 l = seen(p + int2(-1, 0), size), r = seen(p + int2(1, 0), size);
    float3 u = seen(p + int2(0, -1), size), d = seen(p + int2(0, 1), size);
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n, c) > 0.0) n = -n;
    return n;
}

void around(int2 p, float2 size, float z, float noise, out uint q[4], out float w[4]) {
    float2 g = (float2(p) + 0.5) / size * float2(PX, PY) - 0.5 + (noise - 0.5) * 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    for (int k = 0; k < 4; k++) {
        int2 at = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float there = seen(int2((float2(at) + 0.5) * size / float2(PX, PY)), size).z;
        float2 b = float2(k & 1 ? f.x : 1.0 - f.x, k >> 1 ? f.y : 1.0 - f.y);
        w[k] = (b.x * b.y + 1e-3) / (0.02 + abs(there - z) / max(z, 0.05));
        q[k] = uint(at.y * PX + at.x);
    }
}
#endif

#ifdef PLACE_EXT
// Stencil-aware `place` (64x36): encodes `DEFERRED_MATERIAL_INTERIOR` into the
// sign of `cells[CELLS + 1 + i].w` (`-(z^2)` for interior cells, `+(z^2)` for
// exterior/sky cells) so `mean` and `gather_ext` separate room surfaces from
// bright outdoor deck/ocean/sky seen through windows.
Texture2D<uint2> stencil_tex : register(t1);

[RootSignature(RS_EXT)]
[numthreads(8, 4, 1)]
void place_ext(uint3 at : SV_DispatchThreadID) {
    if (at.x >= CX || at.y >= CY) return;
    float2 size = float2(width, height);
    float2 cell = size / float2(CX, CY);
    int2 center = clamp(int2((float2(at.xy) + 0.5) * cell), int2(0, 0), int2(size) - 1);
    float3 p = seen(center, size);
    bool is_int = false;
    if ((extra_u & 1u) != 0u && p.z < 900.0) {
        uint hits = 0u;
        for (uint k = 0u; k < 4u; k++) {
            int2 q = clamp(int2((float2(at.xy) + float2(k & 1u, k >> 1u) * 0.5 + 0.25) * cell), int2(0, 0), int2(size) - 1);
            if ((stencil_tex.Load(int3(q, 0)).g & 8u) != 0u) hits += 1u;
        }
        is_int = hits >= 2u;
    }
    float zz = p.z * p.z;
    cells[CELLS + 1 + at.y * CX + at.x] = float4(p, is_int ? -zz : zz);
}
#endif

#ifdef GATHER_EXT
// Stencil-aware 160x90 directional SH gather: keeps interior probes anchored
// to interior surfaces + bounded warm window portals so outdoor deck/ocean
// cells (z < 900) seen through windows never cause 5x brightness swings or
// scale-collapse blackouts when panning the camera across doorways.
groupshared float4 gs_gpos[64];
groupshared float4 gs_gcol[64];
groupshared float gs_gscale;
groupshared float gs_gint_scale;
groupshared float3 gs_gint_base;
groupshared float gs_gint_base_l;

[RootSignature(RS_EXT)]
[numthreads(8, 8, 1)]
void gather_ext(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi == 0u) {
        float sc = asfloat(stats.Load(SCALE_AT));
        gs_gscale = (ok1(sc) && sc > 0.0 && sc <= 1.0) ? sc : 1.0;
        float isc = asfloat(stats.Load(INT_SCALE_AT));
        gs_gint_scale = (ok1(isc) && isc >= 0.4 && isc <= 2.0) ? isc : 1.0;
        gs_gint_base = room_bounce_base();
        gs_gint_base_l = max(dot(gs_gint_base, LUMA), 0.02);
    }
    bool valid = at.x < PX && at.y < PY;
    float2 size = float2(width, height);
    float2 uv = (float2(at.xy) + 0.5) / float2(PX, PY);
    float3 p = valid ? seen(int2(uv * size), size) : float3(0, 0, 1);
    bool p_int = valid && p.z < 900.0 && stencil_cache_ready() && cached_interior_at(uv, p.z) > 0.5;
    float r2 = 0.25 + 0.0025 * p.z * p.z;
    float whole = 0;
    float3 toward = 0, light = 0, red = 0, green = 0, blue = 0;
    float sky_whole = 0, sky_share_acc = 0;
    float3 sky_toward = 0, sky_open = 0;
    GroupMemoryBarrierWithGroupSync();
    float ext_cap = max(3.5 * gs_gint_base_l, 0.45);
    for (uint base = 0u; base < CELLS; base += 64u) {
        gs_gpos[gi] = cells[CELLS + 1 + base + gi];
        gs_gcol[gi] = cells[base + gi];
        GroupMemoryBarrierWithGroupSync();
        if (valid) {
            for (uint k = 0u; k < 64u; k++) {
                float4 c = gs_gpos[k];
                float4 cell = gs_gcol[k];
                float3 d = c.xyz - p;
                float dd = dot(d, d);
                float inv_dr = rcp(dd + r2);
                bool is_sky = c.z > 900.0;
                bool cell_int = (c.w < 0.0) && !is_sky;
                float cw = abs(c.w);
                float3 L = cell.rgb * (1.0 + min(max(cell.a - 1.0, 0.0), 4.0) * (r2 * inv_dr));
                float w_raw = cw * inv_dr;
                float w = w_raw;
                if (p_int) {
                    if (is_sky) {
                        w = w_raw * 0.02;
                    } else if (!cell_int) {
                        // Exterior surface seen through a window/doorway: bound
                        // spatial area (no 200m ocean dominating a 3m room) and
                        // softly cap + warm-neutralize luminance.
                        w = min(cw, 25.0) * inv_dr * 0.12;
                        float ll = energy(L);
                        if (ll > ext_cap) {
                            L *= ext_cap / max(ll, 1e-6);
                        }
                        float l_luma = dot(L, LUMA);
                        if (L.b > 1.15 * max(L.r, L.g) && l_luma > 1e-5) {
                            L = lerp(L, float3(1.02, 0.99, 0.94) * l_luma, 0.60);
                        }
                    }
                } else if (is_sky) {
                    w = w_raw * 0.04;
                }
                float3 dir = d * rsqrt(dd + 0.25 * r2);
                whole += w;
                toward += w * dir;
                light += w * L;
                red += w * L.r * dir;
                green += w * L.g * dir;
                blue += w * L.b * dir;
                sky_whole += w_raw;
                sky_toward += w_raw * dir;
                if (is_sky) {
                    sky_share_acc += w_raw;
                    sky_open += w_raw * dir;
                }
            }
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (!valid) return;
    float scale = p_int ? gs_gint_scale : gs_gscale;
    whole = max(whole, 1e-6);
    toward /= whole;
    whole /= scale;
    light /= whole;
    if (p_int) {
        light = max(light, gs_gint_base * 0.50);
    }
    uint idx = at.y * PX + at.x;
    uint at0 = idx * 3u;
    points[at0] = float4(red / whole - light.r * toward, light.r);
    points[at0 + 1u] = float4(green / whole - light.g * toward, light.g);
    points[at0 + 2u] = float4(blue / whole - light.b * toward, light.b);
    sky_whole = max(sky_whole, 1e-6);
    float sh = sky_share_acc / sky_whole;
    sky[idx] = float4(sky_open / sky_whole - sh * (sky_toward / sky_whole), sh);
}
#endif

#ifdef TALLY_RAW
// Pre-temporal diffuse tally: reads current-frame un-temporalized probe
// radiance (`RAW_LIGHT`) and exact Scene Stencil `(0, 464)` (when `extra_u & 1`).
// Excludes interior pixels (`stencil & 8`) from the global exterior median
// (`TITLE_AT`) so indoor sky-miss leaks or bright lamps never make rooms look
// outdoors, while accurately tracking true exterior sunlight through doorways.
Texture2D<float3> raw_light : register(t1);
Texture2D<uint2> stencil_tex : register(t2);
groupshared uint gs_rbins[BINS];

uint octave(float l) {
    return l < exp2(-16.0) ? 0u : uint(clamp(floor(log2(l)) + 17.0, 1.0, BINS - 1.0));
}

[RootSignature(RS_EXT)]
[numthreads(8, 8, 1)]
void tally_raw(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi < BINS) gs_rbins[gi] = 0u;
    GroupMemoryBarrierWithGroupSync();
    bool has_stencil = (extra_u & 1u) != 0u;
    if (at.x < PX && at.y < PY) {
        float2 size = float2(width, height);
        float2 cell = size / float2(PX, PY);
        float lsum = 0.0, lmax = 0.0, zsum = 0.0;
        uint valid = 0u, int_cnt = 0u;
        for (uint k = 0u; k < 4u; k++) {
            int2 p = clamp(int2((float2(at.xy) + float2(k & 1u, k >> 1u) * 0.5 + 0.25) * cell), int2(0, 0), int2(size) - 1);
            float z = seen(p, size).z;
            if (z > 900.0) continue;
            bool is_int = has_stencil && ((stencil_tex.Load(int3(p, 0)).g & 8u) != 0u);
            if (is_int) int_cnt += 1u;
            float3 c = max(raw_light.Load(int3(p, 0)), 0.0);
            if (!ok3(c) || garbage(c)) continue;
            float l = dot(c, LUMA);
            lsum += l;
            lmax = max(lmax, l);
            zsum += z;
            valid += 1u;
            if (!is_int) {
                uint ignored;
                InterlockedAdd(gs_rbins[octave(l)], 1u, ignored);
            }
        }
        float local_l = valid >= 3u ? (lsum - lmax) / float(valid - 1u) : (valid > 0u ? lsum / float(valid) : 0.0);
        float local_z = valid > 0u ? zsum / float(valid) : 1000.0;
        float int_frac = valid > 0u ? float(int_cnt) / float(valid) : 0.0;
        sky[LOCAL_RAW + at.y * PX + at.x] = float4(local_l, float(valid), local_z, int_frac);
    }
    GroupMemoryBarrierWithGroupSync();
    if (gi < BINS) {
        uint cnt = gs_rbins[gi];
        if (cnt > 0u) {
            uint ignored;
            stats.InterlockedAdd(TALLY + 4u * gi, cnt, ignored);
        }
    }
}
#endif

#ifdef PROBE_RAYMISS
// Source-level ScreenProbe ray-miss stand-in right after `CS_ScreenProbe_RayMiss`:
// replaces missed rays on interior probes (`cached_interior_at > 0.5`) with
// directional room bounce from our 160x90 SH field BEFORE `Inject`, `Prefilter`,
// `SpatialFilter`, `Upscale`, and `TemporalResolve`, stopping sky-blue diffuse/
// rough-specular GI leaks and sun-disk white fireflies at the source!
ByteAddressBuffer probe_headers : register(t0);
Buffer<uint> probe_raydirs : register(t1);
ByteAddressBuffer view_buf : register(t2);
RWBuffer<uint> probe_rad : register(u0);
RWBuffer<float> probe_dist : register(u6);
groupshared CamFrame gs_pcf;
groupshared float gs_sky_cap;
groupshared uint gs_max_rays;
groupshared float3 gs_proom_base;

[RootSignature(RS_EXT)]
[numthreads(64, 1, 1)]
void clean_probe_raymiss(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi == 0u) {
        gs_pcf = decode_view288(view_buf);
        gs_proom_base = room_bounce_base();
        float4 sp = sky_probe_mean();
        float se = sp.w > 0.0 ? energy(sp.rgb) : 6.0;
        gs_sky_cap = clamp(6.0 * se, 2.0, 48.0);
        uint rad_len = 0u, dist_len = 0u, dir_len = 0u, hdr_bytes = 0u;
        probe_rad.GetDimensions(rad_len);
        probe_dist.GetDimensions(dist_len);
        probe_raydirs.GetDimensions(dir_len);
        probe_headers.GetDimensions(hdr_bytes);
        uint hdr_rays = (hdr_bytes / 12u) << 7u;
        gs_max_rays = min(min(extra_u, rad_len), min(dist_len, min(dir_len, hdr_rays)));
    }
    GroupMemoryBarrierWithGroupSync();
    uint ray_idx = at.x;
    if (ray_idx >= gs_max_rays) return;

    float dist = probe_dist[ray_idx];
    uint packed_rad = probe_rad[ray_idx];
    float3 rad = unpack(packed_rad);
    bool bad = !ok3(rad) || garbage(rad);
    float has = bad ? 0.0 : energy(rad);

    // Real screen-space hit (`dist < 50 m`): preserve real bounce light (sunlit
    // floors, lamps, neon), clamping only NaN/garbage/absurd white fireflies.
    if (ok1(dist) && dist > 0.0 && dist < 50.0) {
        if (bad) {
            probe_rad[ray_idx] = 0u;
        } else if (has > gs_sky_cap * 1.5) {
            probe_rad[ray_idx] = pack(rad * (gs_sky_cap * 1.5 / has));
        }
        return;
    }

    // Missed ray written by `CS_ScreenProbe_RayMiss` (`dist >= 50 m` or invalid).
    uint probe_idx = ray_idx >> 7u;
    uint3 hdr = probe_headers.Load3(probe_idx * 12u);
    uint px = hdr.x & 0x1fffu;
    uint py = (hdr.x >> 13u) & 0x1fffu;
    float probe_z = asfloat(hdr.y);
    if (px >= width || py >= height || !ok1(probe_z) || probe_z <= 0.01 || probe_z > 900.0) {
        if (bad || has > gs_sky_cap) {
            probe_rad[ray_idx] = bad ? 0u : pack(rad * (gs_sky_cap / max(has, 1e-6)));
        }
        return;
    }

    float2 uv = (float2(px, py) + 0.5) / float2(width, height);
    float interior = cached_interior_at(uv, probe_z);

    if (interior <= 0.35) {
        // Exterior probe: keep full natural sky/cloud/atmosphere GI; clamp only
        // extreme sun-disk white fireflies that cause 1-px sparkles.
        if (bad) {
            probe_rad[ray_idx] = 0u;
        } else if (has > gs_sky_cap) {
            probe_rad[ray_idx] = pack(rad * (gs_sky_cap / has));
        }
        return;
    }

    // Interior probe missed ray: evaluate directional room bounce along the
    // ray's actual direction from our 160x90 SH field.
    CamFrame cf = gs_pcf;
    float3 r_ws = decode_oct13_ws(probe_raydirs[ray_idx]);
    float3 r_vs = cf.valid ? world_dir_to_view(cf, r_ws) : float3(0, 0, 1);

    int2 pt = clamp(int2(uv * float2(PX, PY)), int2(0, 0), int2(PX - 1, PY - 1));
    uint q = uint(pt.y * PX + pt.x);
    uint at0 = q * 3u;
    float4 sr = points[at0];
    float4 sg = points[at0 + 1u];
    float4 sb = points[at0 + 2u];
    float4 so = sky[q];

    float3 all = max(float3(sr.w, sg.w, sb.w), 0.0);
    float3 room_dir = all + 1.2 * float3(dot(sr.xyz, r_vs), dot(sg.xyz, r_vs), dot(sb.xyz, r_vs));
    room_dir = clamp(room_dir, 0.2 * all, 2.5 * all);
    float3 room_rad = lerp(room_dir, gs_proom_base, 0.40) * max(level, 0.5);

    // Only let modest bounded daylight through if this ray points forward
    // toward visible sky through a doorway/window, keeping ceilings and floors
    // free of bright sky patches.
    float near_open = saturate(so.w + 2.0 * dot(so.xyz, r_vs));
    float window_open = saturate((near_open - 0.18) * 2.5) * saturate(r_vs.z * 2.0);
    float indoor_sky_cap = min(gs_sky_cap, max(6.0 * energy(gs_proom_base), 1.5));
    float3 sky_clamped = bad ? room_rad : (has > indoor_sky_cap ? rad * (indoor_sky_cap / has) : rad);
    float3 replacement = lerp(room_rad, sky_clamped, window_open * 0.28);
    float3 out_rad = lerp(sky_clamped, replacement, smoothstep(0.35, 0.65, interior));

    probe_rad[ray_idx] = pack(out_rad);
    // Bring missed indoor ray distance from ~1000 m down to a realistic room
    // radius so ScreenProbe prefilter/upscale weights behave naturally and
    // repeated dispatches in the same frame remain idempotent.
    if (interior > 0.5 && window_open < 0.35) {
        probe_dist[ray_idx] = 4.0;
    }
}
#endif

#ifdef RAISE_EXT
// Full-resolution Diffuse GI + Rough-Surface Specular GI stand-in right after
// `CS_ScreenProbes_TemporalResolve*`:
// - Exact current-frame Scene Stencil `(0, 464)` bit 3 (`0x08`) = IS_INTERIOR
// - Exact current-frame GBuffer World Normal `(1, 16)` (12+12-bit octahedral)
// - 3x3 cross firefly suppressor eliminating 1-2 px white sparkles
// - 2-ring multi-radius horizon-based contact + corner AO
// - Clean indoor sky-blue removal & multi-bounce fill without suppressing dark
//   rooms by outdoor `typical`
// - Simultaneous Rough-Surface Specular GI cleanup in `u6` (`(1, 160)`/`(1, 168)`)
Texture2D<uint2> stencil_tex : register(t1);
Texture2D<float4> gbuf_normal : register(t2);
RWTexture2D<uint> light : register(u0);
RWTexture2D<uint> rough_spec : register(u6);
groupshared CamFrame gs_rcam;
groupshared float3 gs_room_base;
groupshared float gs_typical;
groupshared float gs_ramp;
groupshared float gs_ext_firefly_cap;

// 2-ring horizon-based AO: 5 tight contact taps (0.35 * radius) + 7 room
// corner taps (1.0 * radius) using the exact surface normal.
float compute_ao(int2 p, float2 size, float3 c, float3 n, float noise, float px) {
    if (strength <= 0.0 || px < 1.5 || c.z >= 400.0) return 1.0;
    float ao_contact = 0.0;
    float ao_room = 0.0;
    float r_contact = max(radius * 0.35, 0.12);
    float inv_rc2 = rcp(r_contact * r_contact);
    float inv_rr2 = rcp(radius * radius);
    float px_c = clamp(px * 0.35, 1.5, 42.0);
    float px_r = min(px, 128.0);
    float bias = 0.002 * c.z + 0.003;
    for (int i = 0; i < 5; i++) {
        float a = float(i) * 2.399963 + noise * 6.2831853;
        float2 o = float2(cos(a), sin(a)) * (sqrt((float(i) + 0.5) / 5.0) * px_c);
        float3 v = seen(p + int2(round(o)), size) - c;
        float vv = dot(v, v);
        float over = dot(v, n) - bias;
        ao_contact += max(over, 0.0) * rsqrt(vv + 1e-6) * saturate(1.0 - vv * inv_rc2);
    }
    for (int j = 0; j < 7; j++) {
        float a = float(j + 5) * 2.399963 + noise * 6.2831853;
        float2 o = float2(cos(a), sin(a)) * (sqrt((float(j) + 0.5) / 7.0) * px_r);
        float3 v = seen(p + int2(round(o)), size) - c;
        float vv = dot(v, v);
        float over = dot(v, n) - bias * 1.5;
        ao_room += max(over, 0.0) * rsqrt(vv + 1e-6) * saturate(1.0 - vv * inv_rr2);
    }
    float occ = 0.45 * (ao_contact / 5.0) + 0.55 * (ao_room / 7.0);
    return saturate(1.0 - strength * 2.15 * occ);
}

// 4-neighbor firefly suppressor: rejects isolated 1-2 px white/bright spikes
// by comparing against the 2nd-brightest cardinal neighbor.
float3 suppress_firefly(int2 p, int2 lim, float3 center, bool is_interior, out bool clipped) {
    clipped = false;
    float ce = energy(center);
    if (ce < 0.06) return center;
    float e0 = energy(unpack(light[clamp(p + int2(-1, 0), int2(0, 0), lim)]));
    float e1 = energy(unpack(light[clamp(p + int2( 1, 0), int2(0, 0), lim)]));
    float e2 = energy(unpack(light[clamp(p + int2( 0,-1), int2(0, 0), lim)]));
    float e3 = energy(unpack(light[clamp(p + int2( 0, 1), int2(0, 0), lim)]));
    float hi1 = max(max(e0, e1), max(e2, e3));
    float hi2 = max(min(max(e0, e1), max(e2, e3)), max(min(e0, e1), min(e2, e3)));
    float cap = is_interior ? (2.6 * hi2 + 0.05) : (3.5 * hi2 + 0.25);
    cap = min(cap, is_interior ? (3.5 * hi1 + 0.08) : gs_ext_firefly_cap);
    if (ce > cap) {
        clipped = true;
        return center * (cap / max(ce, 1e-6));
    }
    return center;
}

[RootSignature(RS_EXT)]
[numthreads(8, 8, 1)]
void raise_ext(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi == 0u) {
        gs_rcam = load_cam();
        gs_room_base = room_bounce_base();
        float ramp = fresh > 0.0 ? saturate(cells[CELLS].a / fresh) : 1.0;
        gs_ramp = ramp;
        gs_typical = title_light() * ramp;
        float4 sp = sky_probe_mean();
        gs_ext_firefly_cap = sp.w > 0.0 ? max(8.0 * energy(sp.rgb), 32.0) : 48.0;
    }
    GroupMemoryBarrierWithGroupSync();
    if (at.x >= width || at.y >= height) return;

    float2 size = float2(width, height);
    int2 lim = int2(width - 1u, height - 1u);
    int2 p = int2(at.xy);
    float3 c = seen(p, size);
    if (c.z > 900.0) return;

    bool has_stencil = (extra_u & 1u) != 0u;
    bool has_normal = (extra_u & 2u) != 0u;
    bool has_rough_spec = (extra_u & 4u) != 0u;
    bool is_interior = has_stencil && ((stencil_tex.Load(int3(p, 0)).g & 8u) != 0u);

    // Exact GBuffer world normal -> view space; fallback to depth-derivative.
    float3 n;
    CamFrame cf = gs_rcam;
    if (has_normal && cf.valid) {
        float3 n_ws = decode_gbuf_normal_ws(gbuf_normal.Load(int3(p, 0)).rgb);
        n = world_dir_to_view(cf, n_ws);
        // Keep grazing back-facing foliage/two-sided cards facing the eye.
        if (dot(n, c) > 0.35 * length(c)) n = -n;
    } else {
        n = normal_at(p, size, c);
    }

    float noise = noise_at(p);
    float px = min(radius * size.y / (2.0 * tan_y * c.z), 128.0);
    if (constant > 0.0) {
        float open_c = compute_ao(p, size, c, n, noise, px);
        light[p] = pack(float3(1.0, 0.98, 0.94) * constant * open_c);
        return;
    }

    uint q[4];
    float w[4];
    around(p, size, c.z, noise, q, w);
    float4 sr = 0, sg = 0, sb = 0, so = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        uint at0 = q[k] * 3u;
        sr += w[k] * points[at0];
        sg += w[k] * points[at0 + 1u];
        sb += w[k] * points[at0 + 2u];
        so += w[k] * sky[q[k]];
        sum += w[k];
    }
    float3 all = max(float3(sr.w, sg.w, sb.w) / sum, 0.0);
    float3 dir_est = all + 1.25 * float3(dot(sr.xyz, n), dot(sg.xyz, n), dot(sb.xyz, n)) / sum;
    dir_est = clamp(dir_est, 0.2 * all, 2.5 * all);

    // Blend directional bounce with stable warm/neutral room base & hemisphere
    // tint so turning the camera away from windows never collapses room light.
    float hemi = 0.65 + 0.35 * saturate(n.y * 0.5 + 0.5);
    float3 found_u = lerp(dir_est, gs_room_base * hemi, is_interior ? 0.42 : 0.15);
    if (is_interior) {
        found_u = max(found_u, gs_room_base * (0.65 * hemi));
    }
    found_u *= level;

    float3 raw_was = unpack(light[p]);
    bool is_bad = garbage(raw_was);
    float3 was = is_bad ? float3(0, 0, 0) : raw_was;
    float left = dot(was, LUMA);

    bool ff_clipped = false;
    was = suppress_firefly(p, lim, was, is_interior, ff_clipped);

    float typical = gs_typical;
    float est_u = max(dot(found_u, LUMA), 1e-6);
    float most_r = lerp(1.0, most, gs_ramp);
    bool is_probe = probe != 0u && (at.x & 15u) == 0u && (at.y & 15u) == 0u;

    float3 written = was;
    bool modified = is_bad || ff_clipped;
    float open = 1.0;

    if (is_interior) {
        // Interior pixel: ALWAYS apply crisp GBuffer-normal contact + corner AO
        // and NEVER let outdoor `typical` suppress dark room / corner bounce!
        open = compute_ao(p, size, c, n, noise, px);
        float3 found = found_u * open;
        float estimate = max(dot(found, LUMA), 1e-6);
        float has_e = energy(was);

        // Allow genuine screen-space bounce (e.g. sunlit floor patches, ceiling
        // lamps) up to `most_r * estimate`, while stripping residual sky-blue
        // radiance from missed ScreenProbe rays.
        float near_open = saturate(so.w / sum + 2.0 * dot(so.xyz, n) / sum);
        float window_allow = saturate((near_open - 0.18) * 2.5);
        float sky_cap = max(estimate * max(most_r, 2.5), 0.06);
        bool cool_leak = was.b > 1.08 * was.r && has_e > sky_cap * 0.85 && window_allow < 0.45;
        bool sky_leak = (is_sky_tinted(was) && has_e > estimate * 1.25 && window_allow < 0.5) || cool_leak;
        if (sky_leak) {
            float target_l = min(has_e, sky_cap * 0.75);
            float3 warm = found * (target_l / estimate);
            was = lerp(was * (target_l / max(has_e, 1e-6)), warm, 0.85 * (1.0 - window_allow));
            modified = true;
        } else if (has_e > sky_cap * (1.0 + window_allow)) {
            float cap = sky_cap * (1.0 + window_allow);
            was *= cap / max(has_e, 1e-6);
            modified = true;
        }

        // Lift shadowed walls, ceilings, cabinets, shelves, and character backs
        // smoothly to the directional AO-shaded bounce while preserving brighter
        // real screen-space bounces on top.
        float3 lifted = max(was, found);
        if (any(lifted > was + 1e-5)) {
            written = lifted;
            modified = true;
        } else {
            written = was;
        }
    } else {
        // Exterior pixel: preserve the title's natural daylight/sunset/night
        // sky GI, filling only black BVH occlusion holes (porches, under cars,
        // bridges) with AO-shaded bounce.
        float has = dot(was, LUMA);
        float hole = typical > 0.0 ? 1.0 - smoothstep(0.05, 0.25, has / typical) : 1.0;
        if (is_probe || typical < est_u || hole > 0.0 || typical * most < est_u * most_r) {
            open = compute_ao(p, size, c, n, noise, px);
        }
        float3 found = found_u * open;
        float estimate = max(dot(found, LUMA), 1e-6);
        float top = max(estimate * most_r, typical * most);
        float lack = saturate(1.0 - typical / estimate);
        float lift = max(lack, hole);
        if (has > top) {
            was *= top / max(has, 1e-6);
            modified = true;
        }
        if (lift > 0.0) {
            written = max(was, found * lift);
            modified = true;
        } else {
            written = was;
        }
    }

    if (modified) {
        light[p] = pack(written);
    }

    // Simultaneously clean Rough-Surface Specular GI (`u6`, `(1, 160)`/`(1, 168)`)
    // written by `CS_ScreenProbes_TemporalResolve*`! Eliminates electric sky-
    // blue glow on wooden floors, countertops, tables, and matte/satin indoor
    // materials that smooth `sr_tracing` does not overwrite.
    if (has_rough_spec) {
        float3 raw_sp = unpack(rough_spec[p]);
        bool sp_bad = garbage(raw_sp);
        float3 sp = sp_bad ? float3(0, 0, 0) : raw_sp;
        float sp_e = energy(sp);
        if (is_interior && (sp_bad || sp_e > 1e-4)) {
            float3 r = reflect(normalize(c), n);
            float3 sp_dir = all + 1.5 * float3(dot(sr.xyz, r), dot(sg.xyz, r), dot(sb.xyz, r)) / sum;
            sp_dir = clamp(sp_dir, 0.15 * all, 3.0 * all);
            float3 sp_found = lerp(sp_dir, gs_room_base, 0.40) * level * (0.35 + 0.65 * open);
            float sp_fl = max(dot(sp_found, LUMA), 1e-5);
            float near_open = saturate(so.w / sum + 2.0 * dot(so.xyz, r) / sum);
            float win_open = saturate((near_open - 0.18) * 2.5) * saturate(r.z * 2.0);
            float sp_cap = max(most * 0.85 * sp_fl, 0.025);
            float sp_top = lerp(sp_cap, max(sp_e, sp_cap), win_open * 0.35);
            if (sp_bad || sp_e > sp_top || (is_sky_tinted(sp) && sp_e > sp_fl * 1.15 && win_open < 0.4)) {
                float scale = sp_top / max(sp_e, 1e-6);
                float3 out_sp = sp * min(scale, 1.0);
                float3 room_tint = sp_found * (min(sp_e, sp_top) / sp_fl);
                float tint_w = is_sky_tinted(sp) ? 0.85 : smoothstep(0.5, 0.1, scale);
                out_sp = lerp(out_sp, room_tint, tint_w * (1.0 - win_open * 0.6));
                rough_spec[p] = pack(out_sp);
            }
        } else if (!is_interior && (sp_bad || sp_e > gs_ext_firefly_cap)) {
            rough_spec[p] = sp_bad ? 0u : pack(sp * (gs_ext_firefly_cap / sp_e));
        }
    }

    if (is_probe) {
        uint ignored;
        stats.InterlockedAdd(0u, 1u, ignored);
        stats.InterlockedAdd(4u, uint(min(left, 1000.0) * 256.0), ignored);
        stats.InterlockedAdd(8u, uint(min(dot(found_u * open, LUMA), 1000.0) * 256.0), ignored);
        stats.InterlockedAdd(12u, uint(min(dot(written, LUMA), 1000.0) * 256.0), ignored);
    }
}
#endif

#ifdef RAYMISS
// Post-`CS_RayMiss` half-resolution reflection bound (`1280x720`, R11G11B10F at
// `(1, 104)`) using exact ray direction `(1, 88)` AND exact per-pixel cached
// interior stencil (`extra[EXTRA_DEPTH..]`). Never bypassed indoors by windows!
Texture2D<uint> ray_meta : register(t1);
ByteAddressBuffer view_buf : register(t2);
RWTexture2D<float3> ray_out : register(u0);
groupshared CamFrame gs_rcf;
groupshared float4 gs_rbands[BANDS];
groupshared float gs_rsky_open;
groupshared float gs_rglobal_open;
groupshared float3 gs_rroom_base;
groupshared float gs_rfirefly_cap;

[RootSignature(RS_EXT)]
[numthreads(8, 8, 1)]
void bound_raymiss(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi < BANDS) gs_rbands[gi] = sky[PX * PY + gi];
    if (gi == 0u) {
        gs_rcf = decode_view288(view_buf);
        gs_rroom_base = room_bounce_base();
        float4 sp = sky_probe_mean();
        gs_rfirefly_cap = sp.w > 0.0 ? max(10.0 * energy(sp.rgb), 36.0) : 64.0;
    }
    GroupMemoryBarrierWithGroupSync();
    if (gi == 0u) {
        float clear = 0, counted = 0;
        for (uint band = 0u; band < BANDS; band++) {
            float4 bd = gs_rbands[band];
            clear += max(bd.x, 0.0) * bd.y;
            counted += bd.y;
        }
        gs_rsky_open = smoothstep(0.03, 0.15, clear / max(counted, 1.0));
        float gt = title_light();
        float gl = sky_lit_of(gt);
        gs_rglobal_open = max(gl * gs_rsky_open, gl * outdoors_of(gt));
    }
    GroupMemoryBarrierWithGroupSync();
    if (at.x >= width || at.y >= height) return;

    int2 p = int2(at.xy);
    uint packed = ray_meta.Load(int3(p, 0));
    // (packed >> 30) == 1 marks a screen-space reflection (SSR) hit: keep it!
    if ((packed >> 30u) == 1u) return;

    float2 size = float2(width, height);
    float3 c = seen(p, size);
    if (c.z > 900.0) return;

    float2 uv = (float2(p) + 0.5) / size;
    float interior = cached_interior_at(uv, c.z);

    // Exterior pixel fast-path when no stencil says interior.
    if (interior < 0.25 && probe == 0u && air <= 0.0 && gs_rglobal_open >= 1.0) {
        float3 rw = ray_out[p];
        float re = ok3(rw) ? energy(max(rw, 0.0)) : 0.0;
        if (!ok3(rw) || any(rw < 0.0) || re > gs_rfirefly_cap) {
            ray_out[p] = (!ok3(rw) || any(rw < 0.0)) ? float3(0, 0, 0) : rw * (gs_rfirefly_cap / re);
        }
        return;
    }

    uint q[4];
    float w[4];
    around(p, size, c.z, noise_at(p), q, w);

    float3 world_dir = decode_oct12_ws(packed);
    CamFrame cf = gs_rcf;
    float3 r = cf.valid ? world_dir_to_view(cf, world_dir) : normalize(c);

    float4 sr = 0, sg = 0, sb = 0, so = 0;
    float sum = 0;
    float local_sum = 0, local_w = 0;
    for (int k = 0; k < 4; k++) {
        uint at0 = q[k] * 3u;
        sr += w[k] * points[at0];
        sg += w[k] * points[at0 + 1u];
        sb += w[k] * points[at0 + 2u];
        so += w[k] * sky[q[k]];
        sum += w[k];
        if (probe != 0u) {
            float4 lt = sky[LOCAL_AT + q[k]];
            if (lt.y > 0.0) {
                local_sum += w[k] * lt.x;
                local_w += w[k];
            }
        }
    }
    float3 all = max(float3(sr.w, sg.w, sb.w) / sum, 0.0);
    float3 found = all + 1.5 * float3(dot(sr.xyz, r), dot(sg.xyz, r), dot(sb.xyz, r)) / sum;
    found = clamp(found, 0.1 * all, 3.0 * all);
    found = lerp(found, gs_rroom_base, interior * 0.25) * level;

    float near_open = saturate(so.w / sum + 2.0 * dot(so.xyz, r) / sum);
    float open = 0.0;
    float place_title = 0.0;

    if (interior >= 0.5) {
        // Interior pixel: NEVER let visible patio doors / store windows turn
        // indoor reflections into sky! Only allow sky along rays that actually
        // point forward through a visible window opening.
        open = saturate((near_open - 0.18) * 2.5) * saturate(r.z * 2.5) * 0.65;
        place_title = 0.0;
    } else {
        place_title = local_w > 0.0 ? local_sum / local_w : title_light();
        float lit = sky_lit_of(place_title);
        float view_open = max(lit * gs_rsky_open, lit * outdoors_of(place_title));
        float4 lowest = gs_rbands[0];
        float b = saturate((r.y - lowest.z) / max(lowest.w - lowest.z, 1e-4)) * BANDS - 0.5;
        uint b0 = uint(clamp(floor(b), 0.0, BANDS - 1.0)), b1 = min(b0 + 1u, BANDS - 1u);
        float s0 = gs_rbands[b0].x, s1 = gs_rbands[b1].x;
        s0 = s0 < 0.0 ? max(s1, 0.0) : s0;
        s1 = s1 < 0.0 ? s0 : s1;
        float far_open = lerp(s0, s1, saturate(b - float(b0)));
        float ext_open = max(lerp(far_open, near_open, saturate(r.z * 2.0)), view_open);
        float win_open = saturate((near_open - 0.18) * 2.5) * saturate(r.z * 2.5) * 0.65;
        open = lerp(ext_open, win_open, smoothstep(0.2, 0.5, interior));
    }

    float3 raw_was = ray_out[p];
    bool bad = !ok3(raw_was) || any(raw_was < 0.0);
    float3 was = bad ? float3(0, 0, 0) : raw_was;
    float has = energy(was);
    if (has > gs_rfirefly_cap) {
        was *= gs_rfirefly_cap / has;
        has = gs_rfirefly_cap;
        bad = true;
    }
    if (open >= 1.0 && air <= 0.0) {
        if (bad) ray_out[p] = was;
        return;
    }

    float fl = max(dot(found, LUMA), 1e-5);
    float cap = most * max(fl, place_title);
    if (interior >= 0.5) cap = max(cap, 0.03);
    float top = lerp(cap, max(has, cap), open);
    bool modified = bad;
    if (has > top || (interior >= 0.5 && is_sky_tinted(was) && has > fl * 1.15 && open < 0.35)) {
        float scale = min(top / max(has, 1e-6), 1.0);
        was *= scale;
        float3 room_tint = found * (min(has, top) / fl);
        float tint_w = (interior >= 0.5 && is_sky_tinted(raw_was)) ? 0.90 : smoothstep(0.45, 0.1, scale);
        was = lerp(was, room_tint, tint_w * (1.0 - open * 0.7));
        modified = true;
    }
    if (air > 0.0) {
        float3 floor_v = air * found;
        if (any(floor_v > was)) {
            was = max(was, floor_v);
            modified = true;
        }
    }
    if (modified) {
        ray_out[p] = was;
    }
}
#endif

#ifdef MIRROR_EXT
// Full-res reflection stand-in after `CS_TemporalResolve*` (Opaque, Glass,
// Water) using exact per-pixel cached interior stencil (`extra[EXTRA_DEPTH..]`)
// so indoor floors, counters, coolers, fish tanks, and eyes NEVER reflect sky
// blue even when large windows or patio doors are on screen.
RWTexture2D<uint> light : register(u0);
groupshared float4 gs_mbands[BANDS];
groupshared float gs_msky_open;
groupshared float gs_mglobal_open;
groupshared float3 gs_mroom_base;
groupshared float gs_mfirefly_cap;

[RootSignature(RS_EXT)]
[numthreads(8, 8, 1)]
void mirror_ext(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi < BANDS) gs_mbands[gi] = sky[PX * PY + gi];
    if (gi == 0u) {
        gs_mroom_base = room_bounce_base();
        float4 sp = sky_probe_mean();
        gs_mfirefly_cap = sp.w > 0.0 ? max(10.0 * energy(sp.rgb), 36.0) : 64.0;
    }
    GroupMemoryBarrierWithGroupSync();
    if (gi == 0u) {
        float clear = 0, counted = 0;
        for (uint k = 0u; k < BANDS; k++) {
            float4 band = gs_mbands[k];
            clear += max(band.x, 0.0) * band.y;
            counted += band.y;
        }
        gs_msky_open = smoothstep(0.03, 0.15, clear / max(counted, 1.0));
        float gt = title_light();
        float gl = sky_lit_of(gt);
        float go = 0.0;
        if (constant >= 0.0) go = max(go, gl * gs_msky_open);
        if (constant > -1.5) go = max(go, gl * outdoors_of(gt));
        gs_mglobal_open = go;
    }
    GroupMemoryBarrierWithGroupSync();
    if (at.x >= width || at.y >= height) return;

    float2 size = float2(width, height);
    int2 p = int2(at.xy);
    float3 c = seen(p, size);
    if (c.z > 900.0) return;

    float2 uv = (float2(p) + 0.5) / size;
    float interior = cached_interior_at(uv, c.z);

    // Exterior fast-path: skip SH & neighbor normals when fully outdoors.
    if (interior < 0.2 && probe == 0u && air <= 0.0 && gs_mglobal_open >= 1.0) return;

    uint q[4];
    float w[4];
    around(p, size, c.z, noise_at(p), q, w);

    float local_sum = 0, local_w = 0;
    if (probe != 0u && interior < 0.5) {
        for (int k = 0; k < 4; k++) {
            float4 lt = sky[LOCAL_AT + q[k]];
            if (lt.y > 0.0) {
                local_sum += w[k] * lt.x;
                local_w += w[k];
            }
        }
    }
    float place_title = interior >= 0.5 ? 0.0 : (local_w > 0.0 ? local_sum / local_w : title_light());
    float view_open = 0.0;
    if (interior < 0.5) {
        float lit = sky_lit_of(place_title);
        if (constant >= 0.0) view_open = max(view_open, lit * gs_msky_open);
        if (constant > -1.5) view_open = max(view_open, lit * outdoors_of(place_title));
        if (interior < 0.2 && view_open >= 1.0 && air <= 0.0) return;
    }

    float3 l = seen(p + int2(-1, 0), size), r_nb = seen(p + int2(1, 0), size);
    float3 u = seen(p + int2(0, -1), size), d_nb = seen(p + int2(0, 1), size);
    float3 dx = abs(l.z - c.z) < abs(r_nb.z - c.z) ? c - l : r_nb - c;
    float3 dy = abs(u.z - c.z) < abs(d_nb.z - c.z) ? c - u : d_nb - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n, c) > 0.0) n = -n;
    float3 r = reflect(normalize(c), n);

    float4 sr = 0, sg = 0, sb = 0, so = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        uint at0 = q[k] * 3u;
        sr += w[k] * points[at0];
        sg += w[k] * points[at0 + 1u];
        sb += w[k] * points[at0 + 2u];
        so += w[k] * sky[q[k]];
        sum += w[k];
    }
    float3 all = max(float3(sr.w, sg.w, sb.w) / sum, 0.0);
    float3 found = all + 1.5 * float3(dot(sr.xyz, r), dot(sg.xyz, r), dot(sb.xyz, r)) / sum;
    found = clamp(found, 0.1 * all, 3.0 * all);
    found = lerp(found, gs_mroom_base, interior * 0.25) * level;

    float near_open = saturate(so.w / sum + 2.0 * dot(so.xyz, r) / sum);
    float win_open = saturate((near_open - 0.18) * 2.5) * saturate(r.z * 2.5) * 0.65;
    float open = win_open;
    if (interior < 0.5) {
        float4 lowest = gs_mbands[0];
        float b = saturate((r.y - lowest.z) / max(lowest.w - lowest.z, 1e-4)) * BANDS - 0.5;
        uint b0 = uint(clamp(floor(b), 0.0, BANDS - 1.0)), b1 = min(b0 + 1u, BANDS - 1u);
        float s0 = gs_mbands[b0].x, s1 = gs_mbands[b1].x;
        s0 = s0 < 0.0 ? max(s1, 0.0) : s0;
        s1 = s1 < 0.0 ? s0 : s1;
        float far_open = lerp(s0, s1, saturate(b - float(b0)));
        float ext_open = max(lerp(far_open, near_open, saturate(r.z * 2.0)), view_open);
        open = lerp(ext_open, win_open, smoothstep(0.2, 0.5, interior));
    }
    if (open >= 1.0 && air <= 0.0) return;

    float3 raw_was = unpack(light[p]);
    bool bad = garbage(raw_was);
    float3 was = bad ? float3(0, 0, 0) : raw_was;
    float has = energy(was);
    bool modified = bad;
    if (has > gs_mfirefly_cap) {
        was *= gs_mfirefly_cap / has;
        has = gs_mfirefly_cap;
        modified = true;
    }

    float fl = max(dot(found, LUMA), 1e-5);
    float cap = most * max(fl, place_title);
    if (interior >= 0.5) cap = max(cap, 0.03);
    float top = lerp(cap, max(has, cap), open);
    if (has > top || (interior >= 0.5 && is_sky_tinted(was) && has > fl * 1.15 && open < 0.35)) {
        float scale = min(top / max(has, 1e-6), 1.0);
        was *= scale;
        float3 room_tint = found * (min(has, top) / fl);
        float tint_w = (interior >= 0.5 && is_sky_tinted(raw_was)) ? 0.90 : smoothstep(0.45, 0.1, scale);
        was = lerp(was, room_tint, tint_w * (1.0 - open * 0.7));
        modified = true;
    }
    if (air > 0.0) {
        float3 floor_v = air * found;
        if (any(floor_v > was)) {
            was = max(was, floor_v);
            modified = true;
        }
    }
    if (modified) {
        light[p] = pack(was);
    }
}
#endif

#ifdef ALPHA_EXT
// 3D alpha/glass/fish-tank/haze light froxels (`CS_SpatialFilterAlpha`,
// 32x16x64, R11G11B10F) with exact per-column interior stencil lookup.
RWTexture3D<float3> alpha_light : register(u0);
groupshared float gs_alpha_sky;
groupshared float3 gs_alpha_room;

[RootSignature(RS_EXT)]
[numthreads(8, 4, 2)]
void bound_alpha_ext(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi == 0u) {
        float clear = 0, counted = 0;
        for (uint b = 0u; b < BANDS; b++) {
            float4 band = sky[PX * PY + b];
            clear += max(band.x, 0.0) * band.y;
            counted += band.y;
        }
        gs_alpha_sky = smoothstep(0.03, 0.15, clear / max(counted, 1.0));
        gs_alpha_room = room_bounce_base();
    }
    GroupMemoryBarrierWithGroupSync();
    uint w, h, d;
    alpha_light.GetDimensions(w, h, d);
    if (at.x >= w || at.y >= h || at.z >= d) return;

    float3 c = alpha_light[at];
    if (!ok3(c) || any(c < 0.0)) {
        alpha_light[at] = float3(0, 0, 0);
        return;
    }
    float has = energy(c);
    if (has <= 0.0) return;

    float2 uv = (float2(at.xy) + 0.5) / float2(w, h);
    bool has_st = stencil_cache_ready();
    float col_int = has_st ? cached_col_interior(uv) : 0.0;
    float int_w = has_st ? smoothstep(0.25, 0.65, col_int) : 0.0;
    // When exact interior stencil is cached, leave exterior/underwater/sky
    // froxels 100% untouched so underwater or night scenes never get 32x16
    // blocky dark squares from low sky/diffuse readings.
    if (has_st && int_w <= 0.0) return;

    float2 g = uv * float2(PX, PY) - 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float3 seen_there = 0;
    float local_sky = 0;
    float local_sum = 0, local_w = 0;
    for (int k = 0; k < 4; k++) {
        int2 pt = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float bw = (k & 1 ? f.x : 1.0 - f.x) * (k >> 1 ? f.y : 1.0 - f.y);
        uint q = uint(pt.y * PX + pt.x);
        uint at0 = q * 3u;
        seen_there += bw * max(float3(points[at0].w, points[at0 + 1u].w, points[at0 + 2u].w), 0.0);
        local_sky += bw * saturate(sky[q].w);
        if (!has_st && probe != 0u) {
            float4 lt = sky[LOCAL_AT + q];
            if (lt.y > 0.0) {
                local_sum += bw * lt.x;
                local_w += bw;
            }
        }
    }

    float far = (float(at.z) + 0.5) / float(d);
    float3 est = lerp(gs_alpha_room, seen_there, far * 0.7);
    float est_luma = max(dot(est, LUMA), 1e-5);

    if (has_st) {
        // Interior column: NEVER let visible patio/store windows bypass the
        // clamp! Keeps fish tanks, cooler glass, bottles, and indoor haze
        // matched to room warmth instead of glowing sky-blue, while blending
        // smoothly across doorway/window edges via `int_w`.
        float cap = max(most * est_luma, 0.04);
        float top = lerp(cap, max(has, cap), local_sky * far * 0.5);
        if (has > top || (is_sky_tinted(c) && has > est_luma * 1.15)) {
            float scale = min(top / max(has, 1e-6), 1.0);
            float3 clamped = c * scale;
            float target_luma = min(top, max(dot(clamped, LUMA), 0.0));
            float3 room_tint = est * (target_luma / est_luma);
            float tint_w = is_sky_tinted(c) ? 0.90 : saturate(1.0 - scale);
            float3 out_c = lerp(clamped, room_tint, tint_w);
            alpha_light[at] = lerp(c, out_c, int_w);
        }
        return;
    }

    // Fallback when stencil cache is unavailable: keep sky/cloud/tree froxels untouched.
    float place_title = local_w > 0.0 ? local_sum / local_w : title_light();
    if (local_sky > 0.0 && gs_alpha_sky > 0.0) {
        place_title = max(place_title, title_light() * saturate(local_sky * 2.0) * gs_alpha_sky);
    }
    float lit = sky_lit_of(place_title);
    float view_open = max(lit * gs_alpha_sky, lit * outdoors_of(place_title));
    if (view_open >= 1.0) return;

    float cap = most * max(est_luma, place_title);
    float sky_open = local_sky * max(far, gs_alpha_sky);
    float open = max(view_open, sky_open);
    float top = lerp(cap, max(has, cap), open);
    if (has > top) {
        float scale = top / max(has, 1e-6);
        float3 clamped = c * scale;
        float target_luma = min(top, dot(clamped, LUMA));
        float3 room_tint = est * (target_luma / est_luma);
        alpha_light[at] = lerp(clamped, room_tint, saturate(1.0 - scale));
    }
}
#endif

#ifdef AIR_EXT
// Interior-gated 3D air inscattering clamp (`CS_AccumulateLocalLightInscatteringVolume`):
// prevents sky-colored haze veil inside rooms without touching outdoor godrays.
RWTexture3D<float3> scattered : register(u0);

[RootSignature(RS_EXT)]
[numthreads(8, 8, 2)]
void clear_air_ext(uint3 at : SV_DispatchThreadID) {
    uint w, h, d;
    scattered.GetDimensions(w, h, d);
    if (at.x >= w || at.y >= h || at.z >= d) return;

    float2 uv = (float2(at.xy) + 0.5) / float2(w, h);
    bool has_st = stencil_cache_ready();
    float col_int = has_st ? cached_col_interior(uv) : 0.0;
    float int_w = has_st ? smoothstep(0.25, 0.65, col_int) : 1.0;
    // Only act on interior columns when stencil cache is active, leaving
    // outdoor atmosphere, underwater scattering, and volumetric sunlight rays 100% untouched.
    if (has_st && int_w <= 0.0) return;

    uint2 q = min(uint2(uv * float2(PX, PY)), uint2(PX - 1, PY - 1));
    uint at0 = (q.y * PX + q.x) * 3u;
    float3 seen_there = max(float3(points[at0].w, points[at0 + 1u].w, points[at0 + 2u].w), 0.0);
    float3 room = room_bounce_base();
    float far = (float(at.z) + 0.5) / float(d);
    float3 est = lerp(room, seen_there, far * 0.6);
    float est_luma = max(dot(est, LUMA), 1e-5);
    float cap = air * max(est_luma, has_st ? 0.02 : title_light());

    float3 c = scattered[at];
    if (!ok3(c) || any(c < 0.0)) {
        scattered[at] = float3(0, 0, 0);
        return;
    }
    float has = energy(c);
    if (has > cap || (has_st && is_sky_tinted(c) && has > est_luma * 1.25)) {
        float scale = min(cap / max(has, 1e-6), 1.0);
        float3 clamped = c * scale;
        float target_luma = min(cap, max(dot(clamped, LUMA), 0.0));
        float3 room_tint = est * (target_luma / est_luma);
        float3 out_c = lerp(clamped, room_tint, is_sky_tinted(c) ? 0.85 : saturate(1.0 - scale));
        scattered[at] = lerp(c, out_c, int_w);
    }
}
#endif

#if defined(SECONDARY_U32) || defined(SECONDARY_F32) || defined(SECONDARY_F16)
// Secondary views (`CS_ApplyProbeIrradiance`: pause menu, wardrobe, mirrors).
float3 secondary_shade(int2 p, float3 was) {
    float2 size = float2(width, height);
    float3 c;
    float3 n = normal_at(p, size, c);
    if (c.z > 900.0) return was;
    float open = 1.0;
    float px = min(radius * size.y / (2.0 * tan_y * c.z), 96.0);
    float noise = noise_at(p);
    if (strength > 0.0 && px >= 1.5 && c.z < 400.0) {
        float sum = 0.0;
        const int N = 12;
        for (int i = 0; i < N; i++) {
            float a = i * 2.399963 + noise * 6.2831853;
            float2 o = float2(cos(a), sin(a)) * (sqrt((i + 0.5) / N) * px);
            float3 v = seen(p + int2(round(o)), size) - c;
            float vv = dot(v, v);
            float over = dot(v, n) - 0.004 * c.z - 0.005;
            sum += max(over, 0.0) * rsqrt(vv + 1e-6) * saturate(1.0 - vv / (radius * radius));
        }
        open = saturate(1.0 - strength * 2.0 * sum / N);
    }
    float4 slow = cells[CELLS];
    float3 neutral = float3(0.16, 0.15, 0.14);
    float3 base = slow.a > 0.0 ? lerp(clamp(room_bounce_base(), 0.03, 1.5), neutral, 0.35) : neutral;
    float3 fill = base * level * open;
    if (!ok3(was) || garbage(was)) was = 0.0;
    float has = energy(was);
    float fl = max(dot(fill, LUMA), 1e-5);
    float miss = 1.0 - smoothstep(0.005, 0.04, has);
    was = max(was, fill * miss);
    if (has > 4.0 * fl && is_sky_tinted(was)) {
        float top = 4.0 * fl;
        float scale = top / max(has, 1e-6);
        float3 room_tint = fill * (top / fl);
        was = lerp(was * scale, room_tint, smoothstep(0.4, 0.1, scale));
    }
    return was;
}
#endif

#ifdef SECONDARY_U32
RWTexture2D<uint> light : register(u0);
[RootSignature(RS_EXT)]
[numthreads(8, 8, 1)]
void secondary_u32(uint3 at : SV_DispatchThreadID) {
    if (at.x >= width || at.y >= height) return;
    int2 p = int2(at.xy);
    float3 was = unpack(light[p]);
    light[p] = pack(secondary_shade(p, was));
}
#endif

#ifdef SECONDARY_F32
RWTexture2D<float3> light_f32 : register(u0);
[RootSignature(RS_EXT)]
[numthreads(8, 8, 1)]
void secondary_f32(uint3 at : SV_DispatchThreadID) {
    if (at.x >= width || at.y >= height) return;
    int2 p = int2(at.xy);
    float3 was = max(light_f32[p], 0.0);
    light_f32[p] = secondary_shade(p, was);
}
#endif

#ifdef SECONDARY_F16
RWTexture2D<float4> light_f16 : register(u0);
[RootSignature(RS_EXT)]
[numthreads(8, 8, 1)]
void secondary_f16(uint3 at : SV_DispatchThreadID) {
    if (at.x >= width || at.y >= height) return;
    int2 p = int2(at.xy);
    float4 was = light_f16[p];
    light_f16[p] = float4(secondary_shade(p, max(was.rgb, 0.0)), was.a);
}
#endif

#ifdef LIGHTS
// Extract up to 32 nearby off-screen local lights from the title's uploaded
// 384 x 512 B light list ((0, 88)) + 384 x 16 B color table ((0, 104)),
// preserving `LIGHTFLAG_INTERIOR_ONLY` (bit 20) and `LIGHTFLAG_EXTERIOR_ONLY`
// (bit 21) verified from `TL_PS_PBR_MATERIAL_STANDARD` so outdoor streetlights
// never bleed into rooms and indoor lamps never bleed onto streets.
ByteAddressBuffer light_list : register(t0);
ByteAddressBuffer light_colors : register(t1);
ByteAddressBuffer view_buf : register(t2);
groupshared uint gs_count;
groupshared uint gs_int_mask;
groupshared uint gs_ext_mask;
groupshared CamFrame gs_lcf;
groupshared float4 gs_pos[MAX_LIGHTS];
groupshared float4 gs_col[MAX_LIGHTS];

[RootSignature(RS_EXT)]
[numthreads(64, 1, 1)]
void gather_lights(uint3 gtid : SV_GroupThreadID) {
    uint tid = gtid.x;
    if (tid == 0u) {
        gs_count = 0u;
        gs_int_mask = 0u;
        gs_ext_mask = 0u;
        gs_lcf = decode_view288(view_buf);
    }
    GroupMemoryBarrierWithGroupSync();

    CamFrame cf = gs_lcf;
    if (cf.valid) {
        for (uint idx = tid; idx < 384u; idx += 64u) {
            uint base = idx * 512u;
            uint4 w03 = light_list.Load4(base);
            float3 lpos = asfloat(w03.xyz);
            float inv_r2 = f16tof32(w03.w & 0xffffu);
            float lrad = f16tof32(w03.w >> 16u);
            if (!ok3(lpos) || !ok1(inv_r2) || !ok1(lrad)) continue;
            if (lrad < 0.25 || lrad > 80.0 || inv_r2 < 1e-6 || inv_r2 > 100.0) continue;

            uint4 w47 = light_list.Load4(base + 16u);
            uint cidx = w47.x & 0x1ffu;
            if (cidx >= 384u) continue;
            uint lflags = w47.z;
            uint ltype = lflags >> 30u;

            float3 rel = lpos - cf.pos;
            float dist = length(rel);
            float reach = min(lrad + 10.0, 28.0);
            if (dist < 0.05 || dist > reach) continue;
            float dist_fade = smoothstep(reach, reach * 0.6, dist);

            float3 pos_vs = float3(dot(rel, cf.right), dot(rel, cf.up), dot(rel, cf.forward));
            float offscreen = 1.0;
            if (pos_vs.z > 0.2) {
                float nx = abs(pos_vs.x / (pos_vs.z * cf.tan_x));
                float ny = abs(pos_vs.y / (pos_vs.z * cf.tan_y));
                offscreen = smoothstep(0.98, 1.35, max(nx, ny));
            }
            // Keep indoor lamps contributing steady bounce even when on-screen
            // (e.g. when occluded by the player or furniture) so rooms don't
            // dim whenever a lamp passes behind a character.
            bool is_int_light = (lflags & (1u << 20u)) != 0u
                || ((lflags & (1u << 21u)) == 0u && lrad < 10.0 && dist < 14.0);
            float w_light = (is_int_light ? max(offscreen, 0.45) : offscreen) * dist_fade;
            if (w_light <= 0.02) continue;

            float4 col4 = asfloat(light_colors.Load4(cidx * 16u));
            float3 col = max(col4.rgb, 0.0);
            if (!ok3(col)) continue;
            float luma = dot(col, LUMA);
            if (luma < 0.05) continue;
            float scale = w_light * (ltype == 1u ? 0.5 : 1.0);
            if (luma * scale > 4.0) scale = 4.0 / luma;
            col *= scale;

            uint slot;
            InterlockedAdd(gs_count, 1u, slot);
            if (slot < MAX_LIGHTS) {
                gs_pos[slot] = float4(pos_vs, lrad);
                gs_col[slot] = float4(col, inv_r2);
                uint bit = 1u << slot;
                if ((lflags & (1u << 20u)) != 0u) InterlockedOr(gs_int_mask, bit);
                if ((lflags & (1u << 21u)) != 0u) InterlockedOr(gs_ext_mask, bit);
            }
        }
    }
    GroupMemoryBarrierWithGroupSync();

    uint total = min(gs_count, MAX_LIGHTS);
    if (tid == 0u) {
        extra.Store(76u, total);
        extra.Store(EXTRA_INT_MASK, gs_int_mask);
        extra.Store(EXTRA_EXT_MASK, gs_ext_mask);
    }
    if (tid < total) {
        uint off = EXTRA_LIGHTS + tid * 32u;
        extra.Store4(off, asuint(gs_pos[tid]));
        extra.Store4(off + 16u, asuint(gs_col[tid]));
    }
}
#endif

#ifdef ADD_LIGHTS
// Inject gathered off-screen local lights into the 160x90 SH `points` while
// respecting each light's `LIGHTFLAG_INTERIOR_ONLY` / `LIGHTFLAG_EXTERIOR_ONLY`
// bit against our exact per-point cached interior mask.
groupshared uint gs_nlights;
groupshared uint gs_al_int_mask;
groupshared uint gs_al_ext_mask;
groupshared float4 gs_alp[MAX_LIGHTS];
groupshared float4 gs_alc[MAX_LIGHTS];

[RootSignature(RS_EXT)]
[numthreads(8, 8, 1)]
void add_lights(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi == 0u) {
        gs_nlights = level > 0.0 ? min(extra.Load(76u), MAX_LIGHTS) : 0u;
        gs_al_int_mask = extra.Load(EXTRA_INT_MASK);
        gs_al_ext_mask = extra.Load(EXTRA_EXT_MASK);
    }
    GroupMemoryBarrierWithGroupSync();
    uint n = gs_nlights;
    if (n == 0u) return;
    if (gi < n) {
        uint off = EXTRA_LIGHTS + gi * 32u;
        gs_alp[gi] = asfloat(extra.Load4(off));
        gs_alc[gi] = asfloat(extra.Load4(off + 16u));
    }
    GroupMemoryBarrierWithGroupSync();
    if (at.x >= PX || at.y >= PY) return;

    float2 size = float2(width, height);
    float2 uv = (float2(at.xy) + 0.5) / float2(PX, PY);
    float3 p = seen(int2(uv * size), size);
    if (p.z > 900.0) return;

    float interior = cached_interior_at(uv, p.z);
    bool has_st = stencil_cache_ready();

    float3 add_rgb = 0;
    float3 add_r = 0, add_g = 0, add_b = 0;
    for (uint i = 0u; i < n; i++) {
        uint bit = 1u << i;
        float zone_w = 1.0;
        if (has_st) {
            if ((gs_al_int_mask & bit) != 0u) zone_w *= interior;
            if ((gs_al_ext_mask & bit) != 0u) zone_w *= (1.0 - interior);
            if (zone_w <= 0.01) continue;
        }
        float4 lp = gs_alp[i];
        float4 lc = gs_alc[i];
        float3 d = lp.xyz - p;
        float dd = dot(d, d);
        float fall = saturate(1.0 - dd * lc.w);
        fall *= fall;
        if (fall <= 1e-4) continue;
        float atten = zone_w * fall / (1.0 + dd * 0.5);
        float3 dir = d * rsqrt(dd + 0.25);
        float3 contrib = lc.rgb * atten;
        add_rgb += contrib;
        add_r += contrib.r * dir;
        add_g += contrib.g * dir;
        add_b += contrib.b * dir;
    }
    float gain = level * 0.18;
    add_rgb *= gain;
    add_r *= gain;
    add_g *= gain;
    add_b *= gain;
    float add_luma = dot(add_rgb, LUMA);
    if (add_luma <= 1e-6) return;
    float base_luma = (has_st && interior > 0.5)
        ? max(dot(room_bounce_base(), LUMA), 0.02)
        : max(dot(cells[CELLS].rgb, LUMA), 0.01);
    float cap = 2.0 * base_luma + 0.04;
    if (add_luma > cap) {
        float k = cap / add_luma;
        add_rgb *= k;
        add_r *= k;
        add_g *= k;
        add_b *= k;
    }
    uint at0 = (at.y * PX + at.x) * 3u;
    points[at0] += float4(add_r, add_rgb.r);
    points[at0 + 1u] += float4(add_g, add_rgb.g);
    points[at0 + 2u] += float4(add_b, add_rgb.b);
}
#endif

#ifdef CACHE_DEPTH
// Shared 640x360 depth + exact per-pixel interior stencil cache (`extra`):
// stores `is_interior ? -z : z` so every downstream pass (ProbeRayMiss,
// RayMiss, Reflections, Alpha, Air, Local Lights, Lasers, Particles) gets
// current-frame depth AND exact `DEFERRED_MATERIAL_INTERIOR` in 1 load!
Texture2D<uint2> stencil_tex : register(t1);
ByteAddressBuffer view_buf : register(t2);

[RootSignature(RS_EXT)]
[numthreads(8, 8, 1)]
void cache_depth(uint3 at : SV_DispatchThreadID) {
    if (at.x >= CACHED_W || at.y >= CACHED_H) return;
    bool has_stencil = (extra_u & 1u) != 0u;
    if (at.x == 0u && at.y == 0u) {
        CamFrame cf = decode_view288(view_buf);
        extra.Store4(0u, asuint(float4(cf.pos, cf.near_z)));
        extra.Store4(16u, asuint(float4(cf.right, cf.tan_x)));
        extra.Store4(32u, asuint(float4(cf.up, cf.tan_y)));
        extra.Store4(48u, asuint(float4(cf.forward, cf.far_z)));
        extra.Store3(64u, uint3(CACHED_W, CACHED_H, cf.valid ? 1u : 0u));
        extra.Store(EXTRA_HAS_STENCIL, has_stencil ? 1u : 0u);
    }
    float2 size = float2(width, height);
    int2 p = clamp(int2((float2(at.xy) + 0.5) * size / float2(CACHED_W, CACHED_H)), int2(0, 0), int2(size) - 1);
    float d = depth.Load(int3(p, 0));
    float z = min(near / max(d, 1e-7), 1000.0);
    bool is_int = has_stencil && z < 900.0 && ((stencil_tex.Load(int3(p, 0)).g & 8u) != 0u);
    extra.Store(EXTRA_DEPTH + (at.y * CACHED_W + at.x) * 4u, asuint(is_int ? -z : z));
}
#endif

#ifdef LASER
// Screen-space depth march for `CS_LaserLightShadowRaytracing`.
ByteAddressBuffer laser_list : register(t0);
Buffer<uint> laser_mask : register(t1);
RWByteAddressBuffer laser_out : register(u0);

[RootSignature(RS_EXT)]
[numthreads(32, 1, 1)]
void march_laser(uint3 at : SV_DispatchThreadID) {
    uint idx = at.x;
    if (idx >= 384u) return;
    if (((laser_mask[idx >> 5u] >> (idx & 31u)) & 1u) == 0u) return;

    CamFrame cf = load_cam();
    if (!cf.valid) return;

    uint base = idx * 512u;
    uint4 w03 = laser_list.Load4(base);
    float3 origin = asfloat(w03.xyz);
    float max_dist = f16tof32(w03.w >> 16u);
    if (!ok3(origin) || !ok1(max_dist) || max_dist <= 0.05) return;

    float cur_dist = asfloat(laser_out.Load(idx * 8u));
    if (ok1(cur_dist) && cur_dist < max_dist * 0.99) return;

    uint4 w47 = laser_list.Load4(base + 16u);
    float3 raw_dir = float3(
        f16tof32(w47.y & 0xffffu),
        f16tof32(w47.y >> 16u),
        f16tof32(w47.z & 0xffffu)
    );
    float dl = length(raw_dir);
    if (!ok3(raw_dir) || dl < 1e-4) return;
    float3 dir = raw_dir / dl;

    float limit = min(max_dist, 120.0);
    bool had_front = false;
    float prev_t = 0.05;
    const uint STEPS = 48u;
    for (uint s = 1u; s <= STEPS; s++) {
        float frac_s = float(s) / float(STEPS);
        float t = 0.05 + frac_s * frac_s * (limit - 0.05);
        float3 vp = world_to_view(cf, origin + dir * t);
        if (vp.z <= cf.near_z) {
            had_front = false;
            prev_t = t;
            continue;
        }
        float2 uv = view_to_uv(cf, vp);
        if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) {
            had_front = false;
            prev_t = t;
            continue;
        }
        int2 pix = int2(uv * float2(CACHED_W, CACHED_H));
        float sz = cached_z_at(pix);
        if (sz > 900.0) {
            had_front = true;
            prev_t = t;
            continue;
        }
        float diff = vp.z - sz;
        float thick = max(0.35, 0.08 * sz);
        if (diff > 0.0) {
            if (had_front && diff < thick) {
                float lo = prev_t, hi = t;
                for (uint b = 0u; b < 4u; b++) {
                    float mid = 0.5 * (lo + hi);
                    float3 mp = world_to_view(cf, origin + dir * mid);
                    float2 muv = view_to_uv(cf, mp);
                    float msz = cached_z_at(int2(muv * float2(CACHED_W, CACHED_H)));
                    if (mp.z > msz) hi = mid; else lo = mid;
                }
                laser_out.Store(idx * 8u, asuint(hi + 0.04));
                return;
            }
            had_front = false;
        } else {
            had_front = true;
        }
        prev_t = t;
    }
}
#endif

#ifdef PARTICLE
// Depth-buffer collision stand-in for `CS_CollisionRaytraced`.
Buffer<uint> particle_counts : register(t0);
ByteAddressBuffer particle_emitters : register(t1);
RWByteAddressBuffer particle_state : register(u0);

[RootSignature(RS_EXT)]
[numthreads(64, 1, 1)]
void collide_particles(uint3 at : SV_DispatchThreadID) {
    uint tid = at.x;
    uint emitter_idx = extra_u;
    uint count = particle_counts[emitter_idx];
    if (tid >= count) return;

    CamFrame cf = load_cam();
    if (!cf.valid) return;

    uint base = particle_emitters.Load(emitter_idx * 12u + 8u);
    uint off = (base + tid) * 96u;
    float3 pos = asfloat(particle_state.Load3(off));
    float4 vel4 = asfloat(particle_state.Load4(off + 36u));
    float3 vel_dir = vel4.xyz;
    float speed = vel4.w;
    uint flags = particle_state.Load(off + 76u);

    if (!ok3(pos) || !ok3(vel_dir) || !ok1(speed) || speed <= 1e-4 || (flags & 8u) != 0u) return;

    float3 vp = world_to_view(cf, pos);
    if (vp.z <= cf.near_z || vp.z > 400.0) return;
    float2 uv = view_to_uv(cf, vp);
    if (uv.x <= 0.01 || uv.x >= 0.99 || uv.y <= 0.01 || uv.y >= 0.99) return;

    int2 pix = int2(uv * float2(CACHED_W, CACHED_H));
    float sz = cached_z_at(pix);
    if (sz > 900.0) return;

    float pen = vp.z - sz;
    float thick = clamp(0.15 + speed * 0.04, 0.2, 1.2);
    if (pen <= 0.0 || pen >= thick) return;

    float3 n_ws = cached_normal_ws(cf, pix);
    float vn = dot(vel_dir, n_ws);
    if (vn >= -0.05) return;

    pos += n_ws * (pen + 0.02);
    float3 refl = vel_dir - 2.0 * vn * n_ws;
    float rl = length(refl);
    if (rl > 1e-4) vel_dir = refl / rl;
    speed *= 0.45;
    if (speed < 0.15) {
        speed = 0.0;
        flags |= 6u;
    }
    particle_state.Store3(off, asuint(pos));
    particle_state.Store4(off + 36u, asuint(float4(vel_dir, speed)));
    particle_state.Store(off + 76u, flags);
}
#endif
"#;
