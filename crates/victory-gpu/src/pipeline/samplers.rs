//! Static samplers given to the card's driver in one order in every process
//! under `VICTORY_NVIDIA`.
//!
//! NVIDIA's D3D12 driver stores static samplers in an internal table indexed by
//! the order in which a process first creates each sampler, and bakes those
//! table indices into compiled pipelines stored in `ID3D12PipelineLibrary` and
//! in the driver's disk cache. Because title pipelines are compiled on worker
//! threads in nondeterministic order, two problems occur on NVIDIA without a
//! fixed priming order:
//! 1. Pipelines loaded from `ID3D12PipelineLibrary` in a later process sample
//!    textures/LUTs through the wrong static sampler (wrong filtering,
//!    clamping, border color, or color-grading LUT).
//! 2. Unloaded pipelines miss the driver's disk cache and recompile every
//!    launch.
//!
//! Every distinct static sampler is recorded in [`FILE`] beside the pipeline
//! library and primed in that fixed order immediately after `CreateDevice`
//! ([`prime`]), before FSR/Streamline or any pipeline creates a static sampler.
//! Pipelines whose static samplers are all primed keep the same table indices
//! across processes and can be safely stored in and loaded from the pipeline
//! library keyed by those indices ([`primed_places`]). Samplers first seen
//! mid-run are appended to [`FILE`] so the next launch primes them too.
//!
//! Active only when `VICTORY_NVIDIA` is enabled (`VICTORY_SAMPLER_ORDER=0`
//! disables it). Non-NVIDIA adapters are untouched.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use victory_shader::emit::StaticSampler;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;

/// The list of primed static samplers, beside the pipeline library.
const FILE: &str = "static-samplers.txt";

/// A static sampler descriptor as passed to D3D12: filter, address U/V/W,
/// mip LOD bias bits, max anisotropy, comparison func, border color,
/// min/max LOD bits.
type Words = [u32; 10];

static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Samplers already created in this process, for [`know`]'s fast path.
static SEEN: RwLock<Option<HashSet<Words>>> = RwLock::new(None);

struct Made {
    known: HashSet<Words>,
    /// Kept alive for the lifetime of the process so the driver preserves
    /// each static sampler's internal table index.
    kept: Vec<ID3D12RootSignature>,
}

// SAFETY: D3D12 root signatures are free-threaded; these are only held alive.
unsafe impl Send for Made {}

static MADE: Mutex<Option<Made>> = Mutex::new(None);

/// Samplers primed at device creation and their fixed table indices.
static PRIMED: OnceLock<HashMap<Words, u32>> = OnceLock::new();

/// Cached `AnisoFilterWithPointMipSupported` capability for the active device.
static ANISO_POINT_MIP: OnceLock<bool> = OnceLock::new();

fn enabled_for(nvidia_mode: bool, env: Option<&str>) -> bool {
    nvidia_mode && !matches!(env.map(str::trim), Some("0"))
}

pub(crate) fn on() -> bool {
    enabled_for(
        victory_shader::emit::nvidia_mode(),
        std::env::var("VICTORY_SAMPLER_ORDER").ok().as_deref(),
    )
}

pub(crate) fn aniso_point_mip(device: &ID3D12Device) -> bool {
    *ANISO_POINT_MIP.get_or_init(|| {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS19::default();
        // SAFETY: feature query writes a struct of matching size.
        unsafe {
            device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS19,
                (&raw mut options).cast(),
                size_of_val(&options) as u32,
            )
        }
        .is_ok()
            && options.AnisoFilterWithPointMipSupported.as_bool()
    })
}

/// Sets the folder holding [`FILE`] (the pipeline cache folder).
pub(crate) fn use_folder(dir: PathBuf) {
    let _ = DIR.set(dir);
}

/// Primes every static sampler listed in [`FILE`] in fixed order right after
/// `CreateDevice`, before any other component creates a static sampler.
pub(crate) fn prime(device: &ID3D12Device) {
    if !on() {
        return;
    }
    let _ = aniso_point_mip(device);
    let (made, taken) = sync(device, &[]);
    let places = taken.into_iter().zip(0u32..).collect();
    let _ = PRIMED.set(places);
    tracing::info!(
        samplers = made,
        "NVIDIA static samplers primed in deterministic order (VICTORY_SAMPLER_ORDER)"
    );
}

/// Returns the primed table indices of `samplers` if every sampler in the
/// slice was primed at startup, or `None` if ordering is off, unprimed, or
/// any sampler was first seen mid-run.
pub(crate) fn primed_places(samplers: &[StaticSampler]) -> Option<Vec<u32>> {
    if !on() {
        return None;
    }
    let primed = PRIMED.get()?;
    let host = crate::host::made_host()?;
    let supported = aniso_point_mip(&host.device);
    samplers.iter().map(|s| primed.get(&words(s, supported)).copied()).collect()
}

/// Records `samplers` in [`FILE`] and creates them in deterministic order on
/// the host device if not yet seen in this process.
pub(crate) fn know(samplers: &[StaticSampler]) {
    if samplers.is_empty() || !on() {
        return;
    }
    let Some(host) = crate::host::made_host() else { return };
    let supported = aniso_point_mip(&host.device);
    let list: Vec<Words> = samplers.iter().map(|s| words(s, supported)).collect();
    {
        let seen = SEEN.read().unwrap_or_else(|e| e.into_inner());
        if seen.as_ref().is_some_and(|seen| list.iter().all(|w| seen.contains(w))) {
            return;
        }
    }
    sync(&host.device, &list);
}

/// Records any static samplers embedded in an internal root signature blob
/// (e.g. composer) before creating it so internal samplers also stay ordered.
pub(crate) fn know_own(device: &ID3D12Device, blob: &[u8]) {
    if !on() {
        return;
    }
    // SAFETY: `blob` stays alive through deserialization and reading.
    let list: Vec<Words> = unsafe {
        let mut d: Option<ID3D12VersionedRootSignatureDeserializer> = None;
        let made = D3D12CreateVersionedRootSignatureDeserializer(
            blob.as_ptr().cast(),
            blob.len(),
            &<ID3D12VersionedRootSignatureDeserializer as windows::core::Interface>::IID,
            std::ptr::from_mut(&mut d).cast(),
        );
        let Some(d) = d.filter(|_| made.is_ok()) else {
            return;
        };
        let Ok(desc) = d.GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION_1_1) else {
            return;
        };
        let desc = &(*desc).Anonymous.Desc_1_1;
        if desc.NumStaticSamplers == 0 {
            return;
        }
        std::slice::from_raw_parts(desc.pStaticSamplers, desc.NumStaticSamplers as usize)
            .iter()
            .map(|s| {
                [
                    s.Filter.0 as u32,
                    s.AddressU.0 as u32,
                    s.AddressV.0 as u32,
                    s.AddressW.0 as u32,
                    s.MipLODBias.to_bits(),
                    s.MaxAnisotropy,
                    s.ComparisonFunc.0 as u32,
                    s.BorderColor.0 as u32,
                    s.MinLOD.to_bits(),
                    s.MaxLOD.to_bits(),
                ]
            })
            .collect()
    };
    if !list.is_empty() {
        sync(device, &list);
    }
}

fn words(s: &StaticSampler, aniso_point_mip_supported: bool) -> Words {
    let [u, v, w] = s.address;
    [
        s.filter_for_host(aniso_point_mip_supported),
        u,
        v,
        w,
        s.mip_lod_bias.to_bits(),
        s.max_anisotropy,
        s.comparison,
        s.border,
        s.min_lod.to_bits(),
        s.max_lod.to_bits(),
    ]
}

fn line(w: &Words) -> String {
    w.iter().map(|v| format!("{v:x}")).collect::<Vec<_>>().join(" ")
}

fn parse(line: &str) -> Option<Words> {
    let mut words = [0u32; 10];
    let mut given = line.split_ascii_whitespace();
    for w in &mut words {
        *w = u32::from_str_radix(given.next()?, 16).ok()?;
    }
    given.next().is_none().then_some(words)
}

fn open_alone() -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = DIR.get()?;
    let _ = std::fs::create_dir_all(dir);
    let began = Instant::now();
    loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(dir.join(FILE))
        {
            Ok(file) => return Some(file),
            Err(_) if began.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                tracing::warn!(error = %e, "static sampler list could not be opened");
                return None;
            }
        }
    }
}

fn sync(device: &ID3D12Device, mine: &[Words]) -> (usize, Vec<Words>) {
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    let made = made.get_or_insert_with(|| Made { known: HashSet::new(), kept: Vec::new() });
    let mut file = open_alone();
    let mut listed = String::new();
    if let Some(file) = &mut file {
        let _ = file.read_to_string(&mut listed);
    }
    let mut new = Vec::new();
    for w in listed.lines().filter_map(parse) {
        if made.known.insert(w) {
            new.push(w);
        }
    }
    let mut added = String::new();
    for w in mine {
        if made.known.insert(*w) {
            new.push(*w);
            added.push_str(&line(w));
            added.push('\n');
        }
    }
    let mut taken = Vec::with_capacity(new.len());
    for w in &new {
        match root_with(device, w) {
            Ok(root) => {
                made.kept.push(root);
                taken.push(*w);
            }
            Err(e) => tracing::warn!(error = %e, sampler = line(w), "primed static sampler refused"),
        }
    }
    if let Some(file) = &mut file
        && !added.is_empty()
    {
        if !listed.is_empty() && !listed.ends_with('\n') {
            added.insert(0, '\n');
        }
        if let Err(e) = file.seek(SeekFrom::End(0)).and_then(|_| file.write_all(added.as_bytes())) {
            tracing::warn!(error = %e, "static sampler list was not written");
        }
    }
    drop(file);
    let mut seen = SEEN.write().unwrap_or_else(|e| e.into_inner());
    seen.get_or_insert_default().extend(new);
    (made.known.len(), taken)
}

fn root_with(device: &ID3D12Device, w: &Words) -> windows::core::Result<ID3D12RootSignature> {
    let sampler = D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER(w[0] as i32),
        AddressU: D3D12_TEXTURE_ADDRESS_MODE(w[1] as i32),
        AddressV: D3D12_TEXTURE_ADDRESS_MODE(w[2] as i32),
        AddressW: D3D12_TEXTURE_ADDRESS_MODE(w[3] as i32),
        MipLODBias: f32::from_bits(w[4]),
        MaxAnisotropy: w[5],
        ComparisonFunc: D3D12_COMPARISON_FUNC(w[6] as i32),
        BorderColor: D3D12_STATIC_BORDER_COLOR(w[7] as i32),
        MinLOD: f32::from_bits(w[8]),
        MaxLOD: f32::from_bits(w[9]),
        ShaderRegister: 0,
        RegisterSpace: 0,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumStaticSamplers: 1,
                pStaticSamplers: &sampler,
                ..Default::default()
            },
        },
    };
    // SAFETY: `desc` points at `sampler` for the call duration; serialized
    // bytes are read before `blob` drops.
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        D3D12SerializeVersionedRootSignature(&desc, &mut blob, None)?;
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampler_line_round_trips() {
        let w: Words = [0x15, 3, 3, 3, 0, 1, 1, 0, 0, 0x4140_0000];
        assert_eq!(parse(&line(&w)), Some(w));
        assert_eq!(parse("15 3 3"), None);
        assert_eq!(parse("15 3 3 3 0 1 1 0 0 41400000 7"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn sampler_ordering_is_gated_by_nvidia_mode() {
        assert!(!enabled_for(false, None));
        assert!(!enabled_for(false, Some("1")));
        assert!(enabled_for(true, None));
        assert!(enabled_for(true, Some("1")));
        assert!(!enabled_for(true, Some("0")));
    }
}
