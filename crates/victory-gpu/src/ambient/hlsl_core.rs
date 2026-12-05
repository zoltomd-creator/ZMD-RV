//! Core HLSL compute shaders sharing root signature `RS` (compatible with both
//! live runs and the offline frame replayer's `ambient_pipelines` and
//! `reflect_pipelines`).

pub(super) const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=15, b0), DescriptorTable(SRV(t0)), DescriptorTable(UAV(u0)), UAV(u1), UAV(u2), UAV(u3), UAV(u4), DescriptorTable(SRV(t1)), StaticSampler(s0, filter = FILTER_MIN_MAG_MIP_LINEAR)"
#define CX 64
#define CY 36
#define CELLS (CX * CY)
#define PX 160
#define PY 90
#define BANDS 8
// Per-point local title diffuse light in `sky` after the 8 elevation bands:
// LOCAL_RAW (written by `tally` / `tally_raw`):
//   float4(local_luma, valid_count, center_z, interior_frac)
// LOCAL_AT  (written by `sky_local` / `sky_share`, depth-aware spatial filter):
//   float4(smoothed_luma, valid, interior_frac, 0)
#define LOCAL_RAW (PX * PY + BANDS)
#define LOCAL_AT  (LOCAL_RAW + PX * PY)
// Where in `stats` the title's own light is tallied, in how many octaves,
// and where its median is.
#define TALLY 64
#define BINS 32
#define TITLE_AT 192
// Where in `stats` the scale of the cells as they are now to the slow mean
// is (`mean`, `gather`), plus the interior-only scale (`INT_SCALE_AT`).
#define SCALE_AT 200
#define INT_SCALE_AT 204
// The title's own light against the screen's from which on it is out of doors.
#define OUT_FROM 0.1
#define OUT_TO 0.25
// Where in `stats` the light of the title's sky probe is (`sample_probe` /
// `sky_share`: robust mean RGB, and 1 when read), and the sky-lit thresholds.
#define PROBE_AT 208
#define PROBE_N 256
#define LIT_FROM 0.02
#define LIT_TO 0.06
// Stats slot storing the room's bright-bounce floor (90th-percentile cell RGB
// capped conservatively so sunlit floor patches / lamps feed indoor bounce).
#define BOUNCE_AT 224
// Stats slot storing the interior-only temporal mean RGB + slowly decaying
// window/daylight portal memory (`w`) so camera rotation never darkens rooms.
#define INT_MEAN_AT 240

cbuffer Set : register(b0) {
    float level; float constant; float strength; float radius;
    float near; float tan_y; uint width; uint height;
    float follow; float most; float air; uint probe;
    float jump; float fresh; float dt;
};
Texture2D<float> depth : register(t0);
RWStructuredBuffer<float4> cells : register(u1);
RWStructuredBuffer<float4> points : register(u2);
RWByteAddressBuffer stats : register(u3);
RWStructuredBuffer<float4> sky : register(u4);
static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);

float energy(float3 c) {
    return max(dot(c, LUMA), 0.65 * max(c.r, max(c.g, c.b)));
}

float title_light() {
    return asfloat(stats.Load(TITLE_AT));
}

float outdoors_of(float t) {
    float shown = max(dot(cells[CELLS].rgb, LUMA), 1e-6);
    return smoothstep(OUT_FROM, OUT_TO, t / shown);
}
float outdoors() {
    return outdoors_of(title_light());
}

float sky_lit_of(float t) {
    float4 sky_probe = asfloat(stats.Load4(PROBE_AT));
    if (sky_probe.w <= 0.0) return 1.0;
    return smoothstep(LIT_FROM, LIT_TO, t / max(energy(sky_probe.rgb), 1e-6));
}
float sky_lit() {
    return sky_lit_of(title_light());
}

#ifndef AMBIENT_FILTER
#define AMBIENT_FILTER 2
#endif
bool garbage(float3 c) {
#if AMBIENT_FILTER == 0
    return false;
#else
    if (any(isnan(c)) || any(isinf(c)) || any(c < 0.0)) return true;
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

uint octave(float l) {
    return l < exp2(-16.0) ? 0u : uint(clamp(floor(log2(l)) + 17.0, 1.0, BINS - 1.0));
}

float quantile(uint bins[BINS], float share) {
    uint all = 0u;
    for (uint i = 0u; i < BINS; i++) all += bins[i];
    float middle = float(all) * share, before = 0.0;
    for (uint j = 0u; j < BINS; j++) {
        float n = float(bins[j]);
        if (n > 0.0 && before + n >= middle) {
            return j == 0u ? 0.0 : exp2(float(j) - 17.0 + saturate((middle - before) / n));
        }
        before += n;
    }
    return 0.0;
}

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

float noise_at(int2 p) {
    return frac(52.9829189 * frac(dot(float2(p), float2(0.06711056, 0.00583715))));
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

#ifdef KEEP
RWTexture2D<float3> radiance : register(u0);
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void keep(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    radiance.GetDimensions(w, h);
    float3 sum = 0;
    for (uint y = 0u; y < 5u; y++) for (uint x = 0u; x < 5u; x++) {
        uint2 p = uint2((float2(at.xy) + (float2(x, y) + 0.5) / 5.0) * float2(w, h) / float2(CX, CY));
        float3 c = max(radiance[p], 0.0);
        c = any(isnan(c)) || any(isinf(c)) ? 0.0 : c;
        // Softly compress ultra-bright sun/lamp glints so one pixel cannot
        // dominate an entire cell while preserving sunlit floor bounce.
        sum += c / max(1.0, dot(c, LUMA) / 16.0);
    }
    float3 cell = sum / 25.0;
    if (constant < 0.0 && at.x >= 40u && at.x < 46u && at.y >= 14u && at.y < 18u) cell += -constant;
    cells[at.y * CX + at.x] = float4(cell, 1.0);
}

groupshared uint gs_mbins[BINS];
groupshared uint gs_ibins[BINS];
groupshared float gs_mcap;
groupshared float gs_mmed;
groupshared float gs_int_cap;
groupshared float4 gs_msum[64];
groupshared float4 gs_mbsum[64];
groupshared float4 gs_isum[64];
groupshared uint4 gs_icnt[64];

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void mean(uint3 gtid : SV_GroupThreadID) {
    uint tid = gtid.x;
    bool robust = strength >= 0.0;
    if (tid < BINS) {
        gs_mbins[tid] = 0u;
        gs_ibins[tid] = 0u;
    }
    GroupMemoryBarrierWithGroupSync();
    for (uint i = tid; i < CELLS; i += 64u) {
        uint oct = octave(energy(cells[i].rgb));
        uint ig;
        InterlockedAdd(gs_mbins[oct], 1u, ig);
        float4 prev_p = cells[CELLS + 1 + i];
        if (robust && prev_p.w < 0.0 && prev_p.z <= 900.0) {
            InterlockedAdd(gs_ibins[oct], 1u, ig);
        }
    }
    GroupMemoryBarrierWithGroupSync();
    if (tid == 0u) {
        uint bins[BINS];
        uint ibins[BINS];
        for (uint o = 0u; o < BINS; o++) {
            bins[o] = gs_mbins[o];
            ibins[o] = gs_ibins[o];
        }
        float med = quantile(bins, 0.5);
        float p90 = quantile(bins, 0.9);
        gs_mmed = med;
        gs_mcap = robust ? max(max(p90, 4.0 * med), 1e-6) : 3.4e38;
        float imed = quantile(ibins, 0.5);
        float ip90 = quantile(ibins, 0.9);
        gs_int_cap = max(max(ip90, 3.0 * imed), 0.04);
    }
    GroupMemoryBarrierWithGroupSync();
    float cap = gs_mcap;
    float int_cap = gs_int_cap;
    float3 sum = 0;
    float wsum = 0;
    float3 bsum = 0;
    float bwsum = 0;
    float3 isum = 0;
    float iwsum = 0;
    uint3 cnts = uint3(0u, 0u, 0u);
    for (uint j = tid; j < CELLS; j += 64u) {
        float3 c = cells[j].rgb;
        float l = energy(c);
        float4 prev_p = cells[CELLS + 1 + j];
        float z_prev = prev_p.z;
        bool is_sky = robust && z_prev > 900.0;
        bool is_int = robust && prev_p.w < 0.0 && !is_sky;
        float cell_cap = is_int ? int_cap : cap;
        float k = l > cell_cap ? cell_cap / l : 1.0;
        cells[j] = float4(c * k, 1.0 / k);
        // Down-weight sky cells strongly so a bright blue window never tints
        // the room mean.
        float w = is_sky ? 0.05 : 1.0;
        sum += c * k * w;
        wsum += w;
        if (is_int) {
            isum += c * k;
            iwsum += 1.0;
            cnts.x += 1u;
        } else if (is_sky) {
            cnts.z += 1u;
        } else if (z_prev > 0.05) {
            cnts.y += 1u;
        }
        // Track a warm/neutral multi-bounce estimate from non-sky surfaces.
        if (!is_sky && z_prev > 0.05) {
            float3 bc = c * min(1.0, (cell_cap * 2.5) / max(l, 1e-6));
            bsum += bc;
            bwsum += 1.0;
        }
    }
    gs_msum[tid] = float4(sum, wsum);
    gs_mbsum[tid] = float4(bsum, bwsum);
    gs_isum[tid] = float4(isum, iwsum);
    gs_icnt[tid] = uint4(cnts, 0u);
    GroupMemoryBarrierWithGroupSync();
    for (uint stride = 32u; stride > 0u; stride >>= 1u) {
        if (tid < stride) {
            gs_msum[tid] += gs_msum[tid + stride];
            gs_mbsum[tid] += gs_mbsum[tid + stride];
            gs_isum[tid] += gs_isum[tid + stride];
            gs_icnt[tid] += gs_icnt[tid + stride];
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (tid != 0u) return;
    float4 tot = gs_msum[0];
    float4 was = cells[CELLS];
    float3 now = tot.rgb / max(tot.a, 1.0);
    uint int_cnt = gs_icnt[0].x;
    uint ext_cnt = gs_icnt[0].y;
    uint sky_cnt = gs_icnt[0].z;
    bool in_room = robust && int_cnt >= (CELLS / 8u);
    float a = max(dot(now, LUMA), 1e-5), b = max(dot(was.rgb, LUMA), 1e-5);
    float eff_jump = in_room && jump > 0.0 ? max(jump, 12.0) : jump;
    bool jumped = eff_jump > 0.0 && max(a / b, b / a) > eff_jump;
    float share = robust && a > b ? 1.0 - pow(1.0 - follow, 0.25) : follow;
    float age = was.a > 0.0 && !jumped ? was.a + dt : 0.001;
    float3 slow = was.a > 0.0 ? lerp(was.rgb, now, jumped ? 1.0 : share) : now;
    cells[CELLS] = float4(slow, age);
    float gscale = robust ? min(1.0, max(dot(slow, LUMA), 1e-9) / a) : 1.0;
    if (in_room) gscale = max(gscale, 0.35);
    stats.Store(SCALE_AT, asuint(gscale));

    // Separate interior-only temporal mean (`INT_MEAN_AT`) + slowly decaying
    // window/portal visibility memory (`w`) so turning toward or away from a
    // sunlit window never swings indoor room brightness.
    float4 prev_im = asfloat(stats.Load4(INT_MEAN_AT));
    float prev_il = dot(prev_im.rgb, LUMA);
    float step_dt = clamp(dt > 0.0 ? dt : 0.016, 0.001, 0.1);
    float frame_portal = saturate(float(ext_cnt + sky_cnt) / (0.08 * float(CELLS)));
    float3 slow_int = prev_im.rgb;
    float wmem = prev_im.a;
    float int_scale = 1.0;
    if (int_cnt >= 64u) {
        float3 now_int = gs_isum[0].rgb / max(gs_isum[0].a, 1.0);
        float ai = max(dot(now_int, LUMA), 1e-5);
        float bi = max(prev_il, 1e-5);
        bool init_int = prev_il <= 1e-6;
        bool cut_int = !init_int && max(ai / bi, bi / ai) > 16.0;
        float tau = ai > bi ? 0.45 : 2.0;
        float alpha_i = (init_int || cut_int) ? 1.0 : saturate(1.0 - exp(-step_dt / tau));
        slow_int = lerp(prev_im.rgb, now_int, alpha_i);
        float wtau = frame_portal > prev_im.a ? 0.35 : 12.0;
        wmem = init_int ? frame_portal : lerp(prev_im.a, frame_portal, saturate(1.0 - exp(-step_dt / wtau)));
        int_scale = clamp(max(dot(slow_int, LUMA), 1e-5) / ai, 0.55, 1.45);
    } else {
        float3 seed = min(now, 0.35);
        float alpha_o = prev_il <= 1e-6 ? 1.0 : saturate(1.0 - exp(-step_dt / 1.5));
        slow_int = lerp(prev_im.rgb, seed, alpha_o);
        wmem = lerp(prev_im.a, 1.0, saturate(1.0 - exp(-step_dt / 0.5)));
        int_scale = 1.0;
    }
    stats.Store4(INT_MEAN_AT, asuint(float4(slow_int, wmem)));
    stats.Store(INT_SCALE_AT, asuint(int_scale));

    float3 bounce = (int_cnt >= 64u)
        ? slow_int
        : (gs_mbsum[0].a > 1.0 ? (gs_mbsum[0].rgb / gs_mbsum[0].a) : slow);
    float4 prev_b = asfloat(stats.Load4(BOUNCE_AT));
    float3 smooth_b = prev_b.a > 0.0 ? lerp(prev_b.rgb, bounce, jumped ? 1.0 : share) : bounce;
    stats.Store4(BOUNCE_AT, asuint(float4(smooth_b, 1.0)));
}
#endif

#ifdef PLACE
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void place(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float3 p = seen(int2((float2(at.xy) + 0.5) * size / float2(CX, CY)), size);
    cells[CELLS + 1 + at.y * CX + at.x] = float4(p, p.z * p.z);
}
#endif

#ifdef GATHER
groupshared float4 gs_gpos[64];
groupshared float4 gs_gcol[64];
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void gather(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    bool valid = at.x < PX && at.y < PY;
    float2 size = float2(width, height);
    float3 p = valid ? seen(int2((float2(at.xy) + 0.5) * size / float2(PX, PY)), size) : float3(0, 0, 1);
    float r2 = 0.25 + 0.0025 * p.z * p.z;
    float whole = 0;
    float3 toward = 0, light = 0, red = 0, green = 0, blue = 0;
    float sky_whole = 0, sky_share_acc = 0;
    float3 sky_toward = 0, sky_open = 0;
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
                float3 L = cell.rgb * (1.0 + min(max(cell.a - 1.0, 0.0), 4.0) * (r2 * inv_dr));
                float w_raw = abs(c.w) * inv_dr;
                // Strongly suppress distant sky cells in the room bounce SH so
                // a bright doorway/window never turns indoor walls sky-blue.
                float w = is_sky ? (w_raw * 0.04) : w_raw;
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
    float scale = asfloat(stats.Load(SCALE_AT));
    scale = scale > 0.0 && scale <= 1.0 ? scale : 1.0;
    whole = max(whole, 1e-6);
    toward /= whole;
    whole /= scale;
    light /= whole;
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

#ifdef TITLE
RWTexture2D<uint> light : register(u0);
groupshared uint gs_tbins[BINS];
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void tally(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi < BINS) gs_tbins[gi] = 0u;
    GroupMemoryBarrierWithGroupSync();
    if (at.x < PX && at.y < PY) {
        float2 size = float2(width, height);
        float2 cell = size / float2(PX, PY);
        float lsum = 0.0, lmax = 0.0, zsum = 0.0;
        uint valid = 0u;
        for (uint k = 0u; k < 4u; k++) {
            int2 p = int2((float2(at.xy) + float2(k & 1u, k >> 1u) * 0.5 + 0.25) * cell);
            float z = seen(p, size).z;
            if (z > 900.0) continue;
            float3 c = unpack(light[p]);
            if (garbage(c)) continue;
            float l = dot(c, LUMA);
            lsum += l;
            lmax = max(lmax, l);
            zsum += z;
            valid += 1u;
            uint ignored;
            InterlockedAdd(gs_tbins[octave(l)], 1u, ignored);
        }
        float local_l = valid >= 3u ? (lsum - lmax) / float(valid - 1u) : (valid > 0u ? lsum / float(valid) : 0.0);
        float local_z = valid > 0u ? zsum / float(valid) : 1000.0;
        sky[LOCAL_RAW + at.y * PX + at.x] = float4(local_l, float(valid), local_z, 0.0);
    }
    GroupMemoryBarrierWithGroupSync();
    if (gi < BINS) {
        uint cnt = gs_tbins[gi];
        if (cnt > 0u) {
            uint ignored;
            stats.InterlockedAdd(TALLY + 4u * gi, cnt, ignored);
        }
    }
}
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void typical() {
    uint bins[BINS];
    uint all = 0u;
    for (uint i = 0u; i < BINS; i++) {
        bins[i] = stats.Load(TALLY + 4u * i);
        all += bins[i];
    }
    float t = all >= 64u ? quantile(bins, 0.5) : 0.0;
    stats.Store2(TITLE_AT, uint2(asuint(t), all));
    for (uint k = 0u; k < BINS; k++) stats.Store(TALLY + 4u * k, 0u);
}
#endif

#ifdef AIR
RWTexture3D<float3> scattered : register(u0);
[RootSignature(RS)]
[numthreads(8, 8, 2)]
void clear_air(uint3 at : SV_DispatchThreadID) {
    uint w, h, d;
    scattered.GetDimensions(w, h, d);
    if (at.x >= w || at.y >= h || at.z >= d) return;
    uint2 q = min(uint2((float2(at.xy) + 0.5) / float2(w, h) * float2(PX, PY)), uint2(PX - 1, PY - 1));
    uint at0 = (q.y * PX + q.x) * 3u;
    float3 seen_there = float3(points[at0].w, points[at0 + 1u].w, points[at0 + 2u].w);
    float far = float(at.z) / float(d);
    float cap = air * max(lerp(dot(cells[CELLS].rgb, LUMA), dot(seen_there, LUMA), far), title_light());
    float3 c = scattered[at];
    float has = energy(c);
    if (has > cap) scattered[at] = c * (cap / has);
}
#endif

#ifdef ALPHA
RWTexture3D<float3> alpha_light : register(u0);
groupshared float gs_alpha_sky;
[RootSignature(RS)]
[numthreads(8, 4, 2)]
void bound_alpha(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi == 0u) {
        float clear = 0, counted = 0;
        for (uint b = 0u; b < BANDS; b++) {
            float4 band = sky[PX * PY + b];
            clear += max(band.x, 0.0) * band.y;
            counted += band.y;
        }
        gs_alpha_sky = smoothstep(0.03, 0.15, clear / max(counted, 1.0));
    }
    GroupMemoryBarrierWithGroupSync();
    uint w, h, d;
    alpha_light.GetDimensions(w, h, d);
    if (at.x >= w || at.y >= h || at.z >= d) return;
    float3 c = alpha_light[at];
    float has = energy(c);
    if (has <= 0.0) return;

    float2 g = (float2(at.xy) + 0.5) / float2(w, h) * float2(PX, PY) - 0.5;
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
        seen_there += bw * float3(points[at0].w, points[at0 + 1u].w, points[at0 + 2u].w);
        local_sky += bw * saturate(sky[q].w);
        if (probe != 0u) {
            float4 lt = sky[LOCAL_AT + q];
            if (lt.y > 0.0) {
                local_sum += bw * lt.x;
                local_w += bw;
            }
        }
    }
    float place_title = local_w > 0.0 ? local_sum / local_w : title_light();
    if (local_sky > 0.0 && gs_alpha_sky > 0.0) {
        place_title = max(place_title, title_light() * saturate(local_sky * 2.0) * gs_alpha_sky);
    }
    float lit = sky_lit_of(place_title);
    float view_open = max(lit * gs_alpha_sky, lit * outdoors_of(place_title));
    if (view_open >= 1.0) return;

    float far = (float(at.z) + 0.5) / float(d);
    float3 est = lerp(cells[CELLS].rgb, seen_there, far);
    float est_luma = dot(est, LUMA);
    float cap = most * max(est_luma, place_title);
    float sky_open = local_sky * max(far, gs_alpha_sky);
    float open = max(view_open, sky_open);
    float top = lerp(cap, max(has, cap), open);
    if (has > top) {
        float scale = top / max(has, 1e-6);
        float3 clamped = c * scale;
        if (est_luma > 1e-5) {
            float target_luma = min(top, dot(clamped, LUMA));
            float3 room_tint = est * (target_luma / est_luma);
            clamped = lerp(clamped, room_tint, saturate(1.0 - scale));
        }
        alpha_light[at] = clamped;
    }
}
#endif

#ifdef RAISE
RWTexture2D<uint> light : register(u0);
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void raise(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    if (at.x >= width || at.y >= height) return;
    int2 p = int2(at.xy);
    float3 c;
    float3 n = normal_at(p, size, c);
    if (c.z > 900.0) return;
    float noise = noise_at(p);
    float px = min(radius * size.y / (2.0 * tan_y * c.z), 128.0);
    if (constant > 0.0) {
        float open = 1.0;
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
        light[p] = pack(float3(1.0, 0.98, 0.94) * constant * open);
        return;
    }
    uint q[4];
    float w[4];
    around(p, size, c.z, noise, q, w);
    float4 sr = 0, sg = 0, sb = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        uint at0 = q[k] * 3u;
        sr += w[k] * points[at0];
        sg += w[k] * points[at0 + 1u];
        sb += w[k] * points[at0 + 2u];
        sum += w[k];
    }
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    float3 found_u = all + 1.2 * float3(dot(sr.xyz, n), dot(sg.xyz, n), dot(sb.xyz, n)) / sum;
    found_u = clamp(found_u, 0.2 * all, 2.5 * all);
    found_u = lerp(found_u, cells[CELLS].rgb, 0.2) * level;

    float3 was = unpack(light[p]);
    bool is_bad = garbage(was);
    if (is_bad) was = 0.0;
    float left = dot(was, LUMA);
    float has = left;
    float ramp = fresh > 0.0 ? saturate(cells[CELLS].a / fresh) : 1.0;
    float typical = title_light() * ramp;
    float hole = typical > 0.0 ? 1.0 - smoothstep(0.05, 0.25, has / typical) : 1.0;
    float est_u = max(dot(found_u, LUMA), 1e-6);
    float most_r = lerp(1.0, most, ramp);
    bool is_probe = probe != 0u && (at.x & 15u) == 0u && (at.y & 15u) == 0u;

    float open = 1.0;
    if (strength > 0.0 && px >= 1.5 && c.z < 400.0
        && (is_probe || typical < est_u || hole > 0.0 || typical * most < est_u * most_r))
    {
        float ao_sum = 0.0;
        const int N = 12;
        float inv_r2 = rcp(radius * radius);
        for (int i = 0; i < N; i++) {
            float a = i * 2.399963 + noise * 6.2831853;
            float2 o = float2(cos(a), sin(a)) * (sqrt((i + 0.5) / N) * px);
            float3 v = seen(p + int2(round(o)), size) - c;
            float vv = dot(v, v);
            float over = dot(v, n) - 0.004 * c.z - 0.005;
            ao_sum += max(over, 0.0) * rsqrt(vv + 1e-6) * saturate(1.0 - vv * inv_r2);
        }
        open = saturate(1.0 - strength * 2.0 * ao_sum / N);
    }
    float3 found = found_u * open;
    float estimate = max(dot(found, LUMA), 1e-6);
    float top = max(estimate * most_r, typical * most);
    float lack = saturate(1.0 - typical / estimate);
    float lift = max(lack, hole);
    bool clamped = has > top;
    if (clamped) {
        was *= top / max(has, 1e-6);
    }
    float3 written = lift > 0.0 ? max(was, found * lift) : was;
    if (is_bad || clamped || lift > 0.0) {
        light[p] = pack(written);
    }
    if (is_probe) {
        uint ignored;
        stats.InterlockedAdd(0u, 1u, ignored);
        stats.InterlockedAdd(4u, uint(min(left, 1000.0) * 256.0), ignored);
        stats.InterlockedAdd(8u, uint(min(dot(found, LUMA), 1000.0) * 256.0), ignored);
        stats.InterlockedAdd(12u, uint(min(dot(written, LUMA), 1000.0) * 256.0), ignored);
    }
}
#endif

#ifdef SKY
TextureCube<float3> sky_probe : register(t1);
SamplerState smooth : register(s0);

float3 probe_dir(uint i) {
    float z = 1.0 - (float(i) + 0.5) * (2.0 / PROBE_N);
    float r = sqrt(saturate(1.0 - z * z));
    float a = float(i) * 2.399963;
    return float3(r * cos(a), z, r * sin(a));
}
float3 probe_at(uint i) {
    float3 c = max(sky_probe.SampleLevel(smooth, probe_dir(i), 0.0), 0.0);
    return any(isnan(c)) || any(isinf(c)) ? 0.0 : c;
}

groupshared float4 gs_spos[64];
groupshared float gs_lo[64];
groupshared float gs_hi[64];
groupshared uint gs_bcnt[BANDS];
groupshared uint gs_bclr[BANDS];
groupshared uint gs_pbins[BINS];
groupshared float gs_ptop;
groupshared float3 gs_psum[64];

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void sky_bands(uint3 gtid : SV_GroupThreadID) {
    uint tid = gtid.x;
    float lo = 1.0, hi = -1.0;
    for (uint i = tid; i < CELLS; i += 64u) {
        float y = normalize(cells[CELLS + 1 + i].xyz + float3(0, 0, 1e-6)).y;
        lo = min(lo, y);
        hi = max(hi, y);
    }
    gs_lo[tid] = lo;
    gs_hi[tid] = hi;
    if (tid < BANDS) {
        gs_bcnt[tid] = 0u;
        gs_bclr[tid] = 0u;
    }
    GroupMemoryBarrierWithGroupSync();
    for (uint s = 32u; s > 0u; s >>= 1u) {
        if (tid < s) {
            gs_lo[tid] = min(gs_lo[tid], gs_lo[tid + s]);
            gs_hi[tid] = max(gs_hi[tid], gs_hi[tid + s]);
        }
        GroupMemoryBarrierWithGroupSync();
    }
    float low = gs_lo[0], high = gs_hi[0];
    float tall = max(high - low, 1e-4) / BANDS;
    for (uint j = tid; j < CELLS; j += 64u) {
        float4 c = cells[CELLS + 1 + j];
        float y = normalize(c.xyz + float3(0, 0, 1e-6)).y;
        uint b = min(uint((y - low) / tall), BANDS - 1u);
        uint ig;
        InterlockedAdd(gs_bcnt[b], 1u, ig);
        if (c.z > 900.0) InterlockedAdd(gs_bclr[b], 1u, ig);
    }
    GroupMemoryBarrierWithGroupSync();
    if (tid < BANDS) {
        float counted = float(gs_bcnt[tid]);
        float clear = float(gs_bclr[tid]);
        sky[PX * PY + tid] = float4(counted > 0.0 ? clear / counted : -1.0, counted, low, high);
    }
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void sky_local(uint3 at : SV_DispatchThreadID) {
    if (at.x >= PX || at.y >= PY) return;
    float2 size = float2(width, height);
    float4 raw_here = sky[LOCAL_RAW + at.y * PX + at.x];
    float ref_z = raw_here.y > 0.0 ? raw_here.z : seen(int2((float2(at.xy) + 0.5) * size / float2(PX, PY)), size).z;
    if (raw_here.y <= 0.0 && ref_z > 900.0) {
        sky[LOCAL_AT + at.y * PX + at.x] = float4(0.0, 0.0, 0.0, 0.0);
        return;
    }
    float local_sum = 0.0, local_int = 0.0, local_w = 0.0;
    for (int dy = -4; dy <= 4; dy += 2) {
        for (int dx = -4; dx <= 4; dx += 2) {
            int2 nb = clamp(int2(at.xy) + int2(dx, dy), int2(0, 0), int2(PX, PY) - 1);
            float4 s = sky[LOCAL_RAW + uint(nb.y * PX + nb.x)];
            if (s.y <= 0.0) continue;
            float dz = abs(s.z - ref_z) / max(ref_z, 0.1);
            float w = s.y / (0.15 + dz);
            local_sum += w * s.x;
            local_int += w * s.w;
            local_w += w;
        }
    }
    sky[LOCAL_AT + at.y * PX + at.x] = local_w > 0.0
        ? float4(local_sum / local_w, 1.0, local_int / local_w, 0.0)
        : float4(0.0, 0.0, 0.0, 0.0);
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void sky_share(uint3 at : SV_DispatchThreadID, uint3 gid : SV_GroupID, uint gi : SV_GroupIndex) {
    bool valid = at.x < PX && at.y < PY;
    float2 size = float2(width, height);
    float3 p = valid ? seen(int2((float2(at.xy) + 0.5) * size / float2(PX, PY)), size) : float3(0, 0, 1);
    float r2 = 0.25 + 0.0025 * p.z * p.z;
    float whole = 0, share = 0;
    float3 toward = 0, open = 0;
    for (uint base = 0u; base < CELLS; base += 64u) {
        gs_spos[gi] = cells[CELLS + 1 + base + gi];
        GroupMemoryBarrierWithGroupSync();
        if (valid) {
            for (uint k = 0u; k < 64u; k++) {
                float4 c = gs_spos[k];
                float3 d = c.xyz - p;
                float dd = dot(d, d);
                float w = c.w * rcp(dd + r2);
                float3 dir = d * rsqrt(dd + 0.25 * r2);
                whole += w;
                toward += w * dir;
                if (c.z > 900.0) {
                    share += w;
                    open += w * dir;
                }
            }
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (valid) {
        whole = max(whole, 1e-6);
        share /= whole;
        sky[at.y * PX + at.x] = float4(open / whole - share * (toward / whole), share);
        float4 raw_here = sky[LOCAL_RAW + at.y * PX + at.x];
        float ref_z = raw_here.y > 0.0 ? raw_here.z : p.z;
        if (raw_here.y <= 0.0 && ref_z > 900.0) {
            sky[LOCAL_AT + at.y * PX + at.x] = float4(0.0, 0.0, 0.0, 0.0);
        } else {
            float local_sum = 0.0, local_int = 0.0, local_w = 0.0;
            for (int dy = -4; dy <= 4; dy += 2) {
                for (int dx = -4; dx <= 4; dx += 2) {
                    int2 nb = clamp(int2(at.xy) + int2(dx, dy), int2(0, 0), int2(PX, PY) - 1);
                    float4 s = sky[LOCAL_RAW + uint(nb.y * PX + nb.x)];
                    if (s.y <= 0.0) continue;
                    float dz = abs(s.z - ref_z) / max(ref_z, 0.1);
                    float w = s.y / (0.15 + dz);
                    local_sum += w * s.x;
                    local_int += w * s.w;
                    local_w += w;
                }
            }
            sky[LOCAL_AT + at.y * PX + at.x] = local_w > 0.0
                ? float4(local_sum / local_w, 1.0, local_int / local_w, 0.0)
                : float4(0.0, 0.0, 0.0, 0.0);
        }
    }
    if (gid.x == 0u && gid.y == 0u) {
        float lo = 1.0, hi = -1.0;
        for (uint i = gi; i < CELLS; i += 64u) {
            float y = normalize(cells[CELLS + 1 + i].xyz + float3(0, 0, 1e-6)).y;
            lo = min(lo, y);
            hi = max(hi, y);
        }
        gs_lo[gi] = lo;
        gs_hi[gi] = hi;
        if (gi < BANDS) {
            gs_bcnt[gi] = 0u;
            gs_bclr[gi] = 0u;
        }
        GroupMemoryBarrierWithGroupSync();
        for (uint s = 32u; s > 0u; s >>= 1u) {
            if (gi < s) {
                gs_lo[gi] = min(gs_lo[gi], gs_lo[gi + s]);
                gs_hi[gi] = max(gs_hi[gi], gs_hi[gi + s]);
            }
            GroupMemoryBarrierWithGroupSync();
        }
        float low = gs_lo[0], high = gs_hi[0];
        float tall = max(high - low, 1e-4) / BANDS;
        for (uint j = gi; j < CELLS; j += 64u) {
            float4 c = cells[CELLS + 1 + j];
            float y = normalize(c.xyz + float3(0, 0, 1e-6)).y;
            uint b = min(uint((y - low) / tall), BANDS - 1u);
            uint ig;
            InterlockedAdd(gs_bcnt[b], 1u, ig);
            if (c.z > 900.0) InterlockedAdd(gs_bclr[b], 1u, ig);
        }
        GroupMemoryBarrierWithGroupSync();
        if (gi < BANDS) {
            float counted = float(gs_bcnt[gi]);
            float clear = float(gs_bclr[gi]);
            sky[PX * PY + gi] = float4(counted > 0.0 ? clear / counted : -1.0, counted, low, high);
        }
        if (fresh > 0.0) {
            if (gi < BINS) gs_pbins[gi] = 0u;
            GroupMemoryBarrierWithGroupSync();
            float3 samples[4];
            for (uint k = 0u; k < 4u; k++) {
                float3 sc = probe_at(gi + k * 64u);
                samples[k] = sc;
                uint ig;
                InterlockedAdd(gs_pbins[octave(dot(sc, LUMA))], 1u, ig);
            }
            GroupMemoryBarrierWithGroupSync();
            if (gi == 0u) {
                uint bins[BINS];
                for (uint o = 0u; o < BINS; o++) bins[o] = gs_pbins[o];
                gs_ptop = 8.0 * max(quantile(bins, 0.5), 1e-6);
            }
            GroupMemoryBarrierWithGroupSync();
            float top = gs_ptop;
            float3 psum = 0;
            for (uint k = 0u; k < 4u; k++) {
                float3 sc = samples[k];
                float l = dot(sc, LUMA);
                psum += l > top ? sc * (top / l) : sc;
            }
            gs_psum[gi] = psum;
            GroupMemoryBarrierWithGroupSync();
            for (uint s = 32u; s > 0u; s >>= 1u) {
                if (gi < s) gs_psum[gi] += gs_psum[gi + s];
                GroupMemoryBarrierWithGroupSync();
            }
            if (gi == 0u) {
                stats.Store4(PROBE_AT, asuint(float4(gs_psum[0] / PROBE_N, 1.0)));
            }
        }
    }
}

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void sample_probe(uint3 gtid : SV_GroupThreadID) {
    uint tid = gtid.x;
    if (fresh <= 0.0) {
        if (tid == 0u) stats.Store4(PROBE_AT, asuint(float4(0, 0, 0, 0)));
        return;
    }
    if (tid < BINS) gs_pbins[tid] = 0u;
    GroupMemoryBarrierWithGroupSync();
    float3 samples[4];
    for (uint k = 0u; k < 4u; k++) {
        float3 sc = probe_at(tid + k * 64u);
        samples[k] = sc;
        uint ig;
        InterlockedAdd(gs_pbins[octave(dot(sc, LUMA))], 1u, ig);
    }
    GroupMemoryBarrierWithGroupSync();
    if (tid == 0u) {
        uint bins[BINS];
        for (uint o = 0u; o < BINS; o++) bins[o] = gs_pbins[o];
        gs_ptop = 8.0 * max(quantile(bins, 0.5), 1e-6);
    }
    GroupMemoryBarrierWithGroupSync();
    float top = gs_ptop;
    float3 psum = 0;
    for (uint k = 0u; k < 4u; k++) {
        float3 sc = samples[k];
        float l = dot(sc, LUMA);
        psum += l > top ? sc * (top / l) : sc;
    }
    gs_psum[tid] = psum;
    GroupMemoryBarrierWithGroupSync();
    for (uint s = 32u; s > 0u; s >>= 1u) {
        if (tid < s) gs_psum[tid] += gs_psum[tid + s];
        GroupMemoryBarrierWithGroupSync();
    }
    if (tid == 0u) {
        stats.Store4(PROBE_AT, asuint(float4(gs_psum[0] / PROBE_N, 1.0)));
    }
}
#endif

#ifdef MIRROR
RWTexture2D<uint> light : register(u0);
groupshared float4 gs_mbands[BANDS];
groupshared float gs_msky_open;
groupshared float gs_mglobal_open;
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void mirror(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi < BANDS) gs_mbands[gi] = sky[PX * PY + gi];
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
    if (probe == 0u && air <= 0.0 && gs_mglobal_open >= 1.0) return;
    if (at.x >= width || at.y >= height) return;
    float2 size = float2(width, height);
    int2 p = int2(at.xy);
    float3 c = seen(p, size);
    if (c.z > 900.0) return;

    uint q[4];
    float w[4];
    around(p, size, c.z, noise_at(p), q, w);
    float local_sum = 0, local_w = 0;
    if (probe != 0u) {
        for (int k = 0; k < 4; k++) {
            float4 lt = sky[LOCAL_AT + q[k]];
            if (lt.y > 0.0) {
                local_sum += w[k] * lt.x;
                local_w += w[k];
            }
        }
    }
    float place_title = local_w > 0.0 ? local_sum / local_w : title_light();
    float lit = sky_lit_of(place_title);
    float view_open = 0.0;
    if (constant >= 0.0) view_open = max(view_open, lit * gs_msky_open);
    if (constant > -1.5) view_open = max(view_open, lit * outdoors_of(place_title));
    if (view_open >= 1.0 && air <= 0.0) return;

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
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    float3 found = all + 1.5 * float3(dot(sr.xyz, r), dot(sg.xyz, r), dot(sb.xyz, r)) / sum;
    found = clamp(found, 0.1 * all, 3.0 * all) * level;
    float near_open = saturate(so.w / sum + 2.0 * dot(so.xyz, r) / sum);
    float4 lowest = gs_mbands[0];
    float b = saturate((r.y - lowest.z) / max(lowest.w - lowest.z, 1e-4)) * BANDS - 0.5;
    uint b0 = uint(clamp(floor(b), 0.0, BANDS - 1.0)), b1 = min(b0 + 1u, BANDS - 1u);
    float s0 = gs_mbands[b0].x, s1 = gs_mbands[b1].x;
    s0 = s0 < 0.0 ? max(s1, 0.0) : s0;
    s1 = s1 < 0.0 ? s0 : s1;
    float far_open = lerp(s0, s1, saturate(b - float(b0)));
    float open = max(lerp(far_open, near_open, saturate(r.z * 2.0)), view_open);
    if (open >= 1.0 && air <= 0.0) return;

    float3 was = unpack(light[p]);
    float has = energy(was);
    float cap = most * max(dot(found, LUMA), place_title);
    float top = lerp(cap, max(has, cap), open);
    bool modified = false;
    if (has > top) {
        float scale = top / max(has, 1e-6);
        was *= scale;
        float fl = dot(found, LUMA);
        if (fl > 1e-5) {
            float3 room_tint = found * (top / fl);
            was = lerp(was, room_tint, smoothstep(0.45, 0.1, scale));
        }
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
"#;
