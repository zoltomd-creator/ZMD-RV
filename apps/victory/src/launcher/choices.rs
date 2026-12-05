//! What the launcher's window chooses, and the settings a run gets for it:
//! those of `scripts/play.ps1` (a test holds the two to each other).

use std::collections::BTreeMap;

use victory_shader::emit::host::GpuVendor;

pub(super) type Set = &'static [(&'static str, &'static str)];

const BASE: Set = &[
    ("VICTORY_TEXTURE_NO_WAIT", "1"),
    ("VICTORY_RELAY", "2"),
    ("VICTORY_RELAY_COPY", "1"),
    ("VICTORY_CARD_STEPS", "2"),
    ("VICTORY_INDIRECT_BATCH", "2"),
    ("VICTORY_MAP_THREADS", "1"),
    ("VICTORY_TITLE_PRIORITIES", "0"),
    ("VICTORY_CARD_AWAKE", "1"),
    ("VICTORY_AMBIENT", "0.8"),
    ("VICTORY_TABLE_TEMPLATES", "0"),
    ("VICTORY_FRAME_INTERVAL_MS", "33.333"),
];
const SAFE: Set = &[("VICTORY_UNDER_WIDE", "0"), ("VICTORY_LAND_ECHO", "0")];
const NOT_SAFE: Set = &[("VICTORY_THIN", "1"), ("VICTORY_JOIN_PARTS", "8"), ("VICTORY_UPLOAD_AHEAD", "1")];
const RAY_TRACING: Set = &[("VICTORY_BVH_BUILDER", "1")];
const BORDERLESS: Set = &[("VICTORY_BORDERLESS", "1")];
const SKIP_INTRO: Set = &[("VICTORY_SKIP_BINK", "intro")];
const FRAMEGEN: Set = &[("VICTORY_FSR_FRAMEGEN", "1")];
const DLSS: Set = &[("VICTORY_DLSS", "1")];
const NO_DLSS: Set = &[("VICTORY_DLSS", "0")];
const DLSS_FRAMEGEN: Set = &[("VICTORY_DLSS_FRAMEGEN", "1"), ("VICTORY_FSR_FRAMEGEN", "0")];
const NO_DLSS_FRAMEGEN: Set = &[("VICTORY_DLSS_FRAMEGEN", "0")];
const FAST: Set = &[
    ("VICTORY_PORT_GUARD", "1"),
    ("VICTORY_PORT_JOURNAL", "1"),
    ("VICTORY_PORT_DESCRIPTORS", "1"),
    ("VICTORY_PORT_CONSTANTS", "1"),
    ("VICTORY_CARD_BUFFERS_MIN_MB", "1"),
    ("VICTORY_UP_QUEUE", "1"),
    ("VICTORY_JOIN_BARRIERS", "1"),
    ("VICTORY_WIDE_SPIN", "200"),
    ("VICTORY_THIN_THREADS", "12"),
    ("VICTORY_PLACED_ORDER", "1"),
    ("VICTORY_GPU_ONLY", "1"),
    ("VICTORY_ASYNC_ALIAS", "1"),
    ("VICTORY_PIPELINE_WAIT_MS", "50"),
    ("VICTORY_PIPELINE_BOOK", "1"),
    ("VICTORY_DSTORAGE_PRIORITY", "below"),
    ("VICTORY_PICKED_WRITES", "2"),
    ("VICTORY_PRECISE_BARRIERS", "1"),
    ("VICTORY_TITLE_CBV_ALIGN", "256"),
    ("VICTORY_TITLE_RING_PAGES", "64"),
    ("VICTORY_TITLE_PUMP_RETIRE", "1"),
    ("VICTORY_TITLE_PUMP_POLL", "1"),
    ("VICTORY_TITLE_PUMP_WAIT_US", "1500"),
    ("VICTORY_TITLE_POLL_MID", "1"),
    ("VICTORY_SEND_STAGE", "1"),
    ("VICTORY_TITLE_SUBMIT_MERGE", "1"),
];
const GPU_OPT: Set = &[
    ("VICTORY_JOIN_BARRIERS_MORE", "1"),
    ("VICTORY_JOIN_CLAMP_BARRIERS", "1"),
    ("VICTORY_TARGET_BARRIERS", "1"),
    ("VICTORY_CARD_BUFFERS_MIN_KB", "256"),
    ("VICTORY_LEGACY_MUL", "data"),
    ("VICTORY_SUBMIT_PREP", "full"),
    ("VICTORY_PORT_CBV", "1"),
    ("VICTORY_WINDOWS_BAR_MB", "1024"),
    ("VICTORY_SHADER_OPT", "255"),
    ("VICTORY_FAST_MATH", "1"),
    ("VICTORY_NATIVE_FP16", "1"),
    ("VICTORY_MESH_SPLIT", "0"),
    ("VICTORY_JOIN_BORROW", "1"),
    ("VICTORY_POOL_BLOCK_MB", "16"),
    ("VICTORY_RIPE_BLOCKS", "4"),
    ("VICTORY_CARD_AWAKE", "0"),
    ("VICTORY_RECOMP", "2"),
];
const GPU_OPT_NO_RT: Set = &[("VICTORY_RT_PRESET", "nort")];
/// NVIDIA compatibility overrides (`VICTORY_NVIDIA=1`, auto-enabled on NVIDIA
/// GPUs): keeps D3D12-compliant mesh splitting, uses 256-byte `cbv_direct`
/// with full constant-ring alignment (`VICTORY_TITLE_CBV_ALIGN=all`, 96 pages)
/// instead of raw twins on 1M-capped descriptor heaps, disables PCIe-L0
/// `VICTORY_PORT_CONSTANTS` so large buffers (`>= 64 KiB`, up to 1536 MiB)
/// stay in VRAM without two-sided window copies (`VICTORY_CARD_WINDOWS_MB=0`,
/// ReBAR handles hot windows), fetches card readbacks in order on the direct
/// queue (`VICTORY_RELAY_COPY=0`) so async copy-queue fetches never tear live
/// culling/indirect pools, leaves large write-combined and non-coherent shader
/// outputs on the card (`VICTORY_WC_NO_BACK=1`, `MIN_KB=1024`,
/// `VICTORY_NONCOHERENT_NO_BACK=1`), disables pre-allocated empty texture
/// blocks (`VICTORY_RIPE_BLOCKS=0`), enables finer heap sync
/// (`VICTORY_SYNC_FINE=1`), and selects FSR 3.1 frame generation.
const NVIDIA: Set = &[
    ("VICTORY_NVIDIA", "1"),
    ("VICTORY_MESH_SPLIT", "1"),
    ("VICTORY_PORT_CBV", "0"),
    ("VICTORY_PORT_CONSTANTS", "0"),
    ("VICTORY_SUBMIT_PREP", "0"),
    ("VICTORY_RELAY_COPY", "0"),
    ("VICTORY_TITLE_CBV_ALIGN", "all"),
    ("VICTORY_TITLE_RING_PAGES", "96"),
    ("VICTORY_CARD_BUFFERS_MIN_KB", "64"),
    ("VICTORY_CARD_BUFFERS_MB", "1536"),
    ("VICTORY_CARD_WINDOWS_MB", "0"),
    ("VICTORY_RIPE_BLOCKS", "0"),
    ("VICTORY_SYNC_FINE", "1"),
    ("VICTORY_WC_NO_BACK", "1"),
    ("VICTORY_WC_NO_BACK_MIN_KB", "1024"),
    ("VICTORY_NONCOHERENT_NO_BACK", "1"),
    ("VICTORY_LEAVE_OUT", "02384a60fda6f2d0,731a39171b568298"),
    ("VICTORY_FRAMEGEN_VERSION", "3"),
];
const NO_NVIDIA: Set = &[("VICTORY_NVIDIA", "0")];
const PC_QUALITY: Set = &[
    (
        "VICTORY_TITLE_QUALITY",
        "directionalShadowQuality=1,localShadowQuality=1,volumetricsQuality=2,volumetricsRaymarchQuality=0,waterQuality=2,decalQuality=1,computeScratchQuality=1",
    ),
    ("VICTORY_SMALL_CULL", "1.35"),
    ("VICTORY_LOD_SCALE", "0.85"),
];
const FAST_SOFT: Set =
    &[("VICTORY_INDIRECT_BATCH_WIDE", "1"), ("VICTORY_CLAMP_SCAN", "1"), ("VICTORY_JOIN_SEND", "1")];
/// The script's `-Cbv` and `-Memory`, which the launcher does not offer.
#[cfg(test)]
const CBV: Set = &[("VICTORY_PORT_CBV", "1")];
const STREAM: Set = &[("VICTORY_TITLE_STREAM_RING", "32"), ("VICTORY_TITLE_TEX_JOB_CAPS", "2")];
const SOFT: Set =
    &[("VICTORY_SOFT_PAGES", "1"), ("VICTORY_SOFT_TITLE_MAPS", "2"), ("VICTORY_SOFT_WRITE_PAGES", "1")];
#[cfg(test)]
const MEMORY: Set = &[("VICTORY_POOL_BLOCK_MB", "32"), ("VICTORY_POOL_EVACUATE", "1")];
/// Of a diagnostics build, with and without the fast set.
const DRED: &str = "VICTORY_D3D12_DRED";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Choices {
    pub exe: String,
    /// An index of [`PROFILES`].
    pub fsr: usize,
    pub fsr4: bool,
    /// Use NVIDIA DLSS Super Resolution (via Streamline) in place of AMD FSR.
    pub dlss: bool,
    pub framegen: bool,
    /// Frame generation by FSR 3.1 where FSR 4's is offered too.
    pub framegen_3: bool,
    /// NVIDIA DLSS Frame Generation multiplier: `0` = AMD FSR FG, `2`/`3`/`4` = DLSS FG 2x/3x/4x.
    pub dlss_fg: u8,
    /// Milliseconds, as `VICTORY_FRAME_INTERVAL_MS` takes them.
    pub cap: String,
    /// Output resolution (`""` = stock 4K, `"native"` = primary monitor, or `"WxH"`).
    pub output: String,
    /// Enable the Hor+ ultrawide aspect-ratio patch (`VICTORY_ULTRAWIDE=1`).
    pub ultrawide: bool,
    pub series_s: bool,
    pub borderless: bool,
    pub ray_tracing: bool,
    /// Native DXR ray-tracing quality preset (`0` = balanced, `1` = performance, `2` = stock).
    pub rt_preset: u8,
    pub pc_quality: bool,
    pub fast: bool,
    pub stream: bool,
    pub soft: bool,
    pub gpu_opt: bool,
    /// `VICTORY_NVIDIA`: NVIDIA compatibility mode (auto-enabled on NVIDIA GPUs).
    pub nvidia: bool,
    /// Explicit DXGI adapter name for multi-GPU PCs (`VICTORY_D3D12_ADAPTER`);
    /// empty lets DXGI pick the preferred high-VRAM adapter automatically.
    pub adapter: String,
    /// `VICTORY_INPLACE`: 0 = off, 1 = windows, 2 = windows + title buffers.
    pub inplace: u8,
    /// Index of [`THREAD_PROFILES`] (`VICTORY_THIN_THREADS` / `VICTORY_WIDE_THREADS`).
    pub threads: usize,
    pub log: bool,
    /// Skip only the game's 4K startup intro movie (leaves in-game cutscenes intact).
    pub skip_intro: bool,
    /// Shaders translated and used pipelines warmed before each start.
    pub prepare: bool,
    /// Active save profile name (`""` = built-in `"Default"` profile backed by
    /// the existing `<data>/<TitleId>/saves` folder).
    pub save_profile: String,
    /// `NAME=value` settings with `;` between them, over all others.
    pub extra: String,
}

pub(super) const PROFILES: [(&str, &str); 5] = [
    ("off", "Game's own upscaler"),
    ("quality", "Quality (1440p to 4K)"),
    ("balanced", "Balanced (1270p to 4K)"),
    ("performance", "Performance (1080p to 4K)"),
    ("ultra-performance", "Ultra Performance (720p to 4K)"),
];
pub(super) const CAPS: [(&str, &str); 4] =
    [("33.333", "30 fps"), ("25.000", "40 fps"), ("16.667", "60 fps"), ("0.000", "Uncapped")];
/// Output resolution presets offered in the Graphics tab (`key`, `label`).
/// Empty key (`""`) leaves the title at stock 4K (`3840x2160`) without patching
/// `VICTORY_OUTPUT`; `"native"` resolves the primary monitor's exact size.
pub(super) const OUTPUT_RESOLUTIONS: [(&str, &str); 13] = [
    ("", "3840\u{00d7}2160 (4K \u{00b7} Default)"),
    ("native", "Native (Monitor)"),
    ("1280x720", "1280\u{00d7}720 (720p \u{00b7} 16:9)"),
    ("1920x1080", "1920\u{00d7}1080 (1080p \u{00b7} 16:9)"),
    ("2560x1440", "2560\u{00d7}1440 (1440p \u{00b7} 16:9)"),
    ("1920x1200", "1920\u{00d7}1200 (16:10)"),
    ("2560x1600", "2560\u{00d7}1600 (16:10)"),
    ("2560x1080", "2560\u{00d7}1080 (21:9 Ultrawide)"),
    ("3440x1440", "3440\u{00d7}1440 (21:9 Ultrawide)"),
    ("3840x1600", "3840\u{00d7}1600 (21:9 Ultrawide)"),
    ("3840x1080", "3840\u{00d7}1080 (32:9 Super UW)"),
    ("5120x1440", "5120\u{00d7}1440 (32:9 Super UW)"),
    ("5120x2160", "5120\u{00d7}2160 (21:9 5K2K)"),
];
pub(super) const INPLACE_MODES: [&str; 3] = ["Off", "Windows (1)", "Windows + Buffers (2)"];
pub(super) const RT_PRESETS: [(&str, &str); 3] = [
    ("balanced", "Balanced (Half-Res Native DXR)"),
    ("performance", "Performance (Quarter-Res Native DXR)"),
    ("stock", "Stock Series X (Full Native DXR)"),
];
/// Saved keys and display labels for the CPU-scaled worker thread stepper.
pub(super) const THREAD_PROFILES: [(&str, &str); 5] = [
    ("auto", "Auto"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("max", "Max"),
];

/// Logical CPU count used to auto-scale worker threads.
pub(super) fn logical_cpus() -> usize {
    std::thread::available_parallelism().map_or(16, usize::from)
}

/// CPU-scaled `(thin, wide)` worker thread counts for profile `idx` on `logical` CPUs.
pub(super) fn threads_for(idx: usize, logical: usize) -> (usize, usize) {
    let n = logical.max(2);
    match idx {
        1 => ((n * 3 / 8).clamp(2, 8), (n / 5).clamp(1, 4)),        // Low
        2 => ((n / 2).clamp(3, 12), (n / 4).clamp(2, 6)),           // Medium
        3 => ((n * 3 / 4).clamp(4, 16), (n * 3 / 8).clamp(2, 10)),  // High
        4 => (n.clamp(4, 20), (n / 2).clamp(2, 12)),                // Max
        _ => ((n * 3 / 4).clamp(4, 16), (n / 3).clamp(2, 10)),      // Auto
    }
}

/// Effective `(thin, wide)` worker thread counts for profile index `idx` on this PC.
pub(super) fn thread_counts(idx: usize) -> (usize, usize) {
    threads_for(idx, logical_cpus())
}

impl Default for Choices {
    fn default() -> Self {
        Choices {
            exe: String::new(),
            fsr: 0,
            fsr4: true,
            dlss: false,
            framegen: false,
            framegen_3: false,
            dlss_fg: 0,
            cap: CAPS[0].0.into(),
            output: String::new(),
            ultrawide: false,
            series_s: false,
            borderless: false,
            ray_tracing: false,
            rt_preset: 0,
            pc_quality: true,
            fast: true,
            stream: true,
            soft: true,
            gpu_opt: true,
            nvidia: false,
            adapter: String::new(),
            inplace: 1,
            threads: 0,
            log: true,
            skip_intro: false,
            prepare: false,
            save_profile: String::new(),
            extra: String::new(),
        }
    }
}

impl Choices {
    /// Resolved `(width, height)` output resolution for display & render-size estimates.
    /// (Series S mode: the console's own 1920x1080 if none smaller is chosen.)
    pub(super) fn effective_output(&self) -> (u32, u32) {
        let (w, h) = self.chosen_output();
        if self.series_s && (self.output.trim().is_empty() || w > 1920 || h > 1080) {
            return (1920, 1080);
        }
        (w, h)
    }

    /// What the output preset `key` (of [`OUTPUT_RESOLUTIONS`]) is called in
    /// Series S mode where it is not what a start gets there: the stock
    /// entry, the monitor's own size and every size above 1920x1080 give
    /// the console's own 1920x1080 ([`Self::effective_output`]). `None`:
    /// the preset's usual name stands (always, outside Series S mode).
    pub(super) fn series_s_output_label(&self, key: &str) -> Option<String> {
        if !self.series_s {
            return None;
        }
        let held = "1920\u{00d7}1080 on Series S";
        let key = key.trim();
        if key.is_empty() {
            return Some("1920\u{00d7}1080 (Series S \u{00b7} Default)".to_owned());
        }
        if key.eq_ignore_ascii_case("native") {
            let (w, h) = victory_loader::resolution::primary_monitor_size()?;
            return (w > 1920 || h > 1080).then(|| format!("Native ({held})"));
        }
        let (w, h) = victory_loader::resolution::parse_output(key)?;
        (w > 1920 || h > 1080).then(|| format!("{w}\u{00d7}{h} ({held})"))
    }

    /// The output resolution chosen, whatever the console mode.
    fn chosen_output(&self) -> (u32, u32) {
        let trimmed = self.output.trim();
        if trimmed.eq_ignore_ascii_case("native") {
            return victory_loader::resolution::primary_monitor_size().unwrap_or((3840, 2160));
        }
        victory_loader::resolution::parse_output(trimmed).unwrap_or((3840, 2160))
    }

    /// Recommended defaults tailored to the detected GPU vendor: on NVIDIA
    /// adapters, NVIDIA compatibility mode is enabled by default alongside
    /// NVIDIA DLSS + DLSS Frame Generation (2x) and safe in-place settings.
    pub(super) fn default_for(vendor: Option<GpuVendor>) -> Self {
        let mut c = Self::default();
        if let Some(v) = vendor {
            c.apply_vendor_defaults(v);
        }
        c
    }

    /// Applies vendor-recommended settings (used both on initial auto-detect
    /// and when switching between GPUs in a multi-GPU system).
    pub(super) fn apply_vendor_defaults(&mut self, vendor: GpuVendor) {
        if vendor.is_nvidia() {
            self.nvidia = true;
            self.fsr4 = false;
            self.dlss = true;
            self.framegen_3 = true;
            self.dlss_fg = 2;
            self.inplace = 0;
        } else {
            self.nvidia = false;
            self.fsr4 = true;
            self.dlss = false;
            self.framegen_3 = false;
            self.dlss_fg = 0;
            self.inplace = 1;
        }
    }
}

/// `key=value` lines.
pub(super) fn lines(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect()
}

/// `text` with `key` set to `value`, its other lines as they are.
pub(super) fn with_line(text: &str, key: &str, value: &str) -> String {
    let mut out: Vec<&str> =
        text.lines().filter(|l| l.split_once('=').is_none_or(|(k, _)| k.trim() != key)).collect();
    let line = format!("{key}={value}");
    out.push(&line);
    out.join("\n") + "\n"
}

impl Choices {
    /// From the launcher's own file and the in-game menu's (`overlay.txt`),
    /// which holds what both can change.
    #[cfg(test)]
    pub(super) fn read(own: &str, menu: &str) -> Choices {
        Self::read_for(own, menu, None)
    }

    /// As [`Self::read`], starting from the detected GPU vendor's defaults
    /// (`Choices::default_for`) and automatically setting `nvidia` from the
    /// detected/selected GPU vendor whenever one is known.
    pub(super) fn read_for(own: &str, menu: &str, vendor: Option<GpuVendor>) -> Choices {
        let (own, menu) = (lines(own), lines(menu));
        let mut c = Choices::default_for(vendor);
        let on = |key: &str, unset: bool| own.get(key).map_or(unset, |v| v == "1");
        c.exe = own.get("exe").cloned().unwrap_or_default();
        c.extra = own.get("extra").cloned().unwrap_or_default();
        c.dlss = on("dlss", c.dlss);
        c.framegen_3 = on("framegen_3", c.framegen_3);
        if let Some(v) = own.get("dlss_fg").and_then(|v| v.parse::<u8>().ok()) {
            c.dlss_fg = match v {
                2..=4 => v,
                _ => 0,
            };
        }
        c.output = own.get("output").cloned().unwrap_or_default();
        c.ultrawide = on("ultrawide", c.ultrawide);
        c.series_s = on("series_s", c.series_s);
        c.borderless = on("borderless", c.borderless);
        c.ray_tracing = on("ray_tracing", c.ray_tracing);
        if let Some(v) = own.get("rt_preset").and_then(|v| v.parse::<u8>().ok()) {
            c.rt_preset = v.min((RT_PRESETS.len() - 1) as u8);
        }
        c.pc_quality = on("pc_quality", c.pc_quality);
        c.fast = on("fast", c.fast);
        c.stream = on("stream", c.stream);
        c.soft = on("soft", c.soft);
        c.gpu_opt = on("gpu_opt", c.gpu_opt);
        c.nvidia = match vendor {
            Some(v) => v.is_nvidia(),
            None => on("nvidia", c.nvidia),
        };
        if !c.nvidia {
            c.dlss = false;
            c.dlss_fg = 0;
        }
        c.adapter = own.get("adapter").cloned().unwrap_or_default();
        if let Some(v) = own.get("inplace").and_then(|v| v.parse::<u8>().ok()) {
            c.inplace = v.min(2);
        }
        if let Some(key) = own.get("threads")
            && let Some(pos) = THREAD_PROFILES.iter().position(|(k, _)| k == key)
        {
            c.threads = pos;
        }
        c.log = on("log", c.log);
        c.skip_intro = on("skip_intro", c.skip_intro);
        c.prepare = on("prepare", c.prepare);
        c.save_profile = own.get("save_profile").cloned().unwrap_or_default();
        if let Some(profile) = menu.get("fsr_profile") {
            c.fsr = PROFILES.iter().position(|(k, _)| k == profile).unwrap_or(0);
        }
        c.fsr4 = menu.get("fsr_version").map_or(c.fsr4, |v| v == "4");
        c.framegen = menu.get("fsr_framegen").map_or(c.framegen, |v| v == "1");
        if let Some(cap) = menu.get("frame_interval_ms").filter(|v| v.parse::<f64>().is_ok()) {
            c.cap = cap.clone();
        }
        c
    }

    /// The launcher's own file.
    pub(super) fn own(&self) -> String {
        let bit = |b: bool| if b { "1" } else { "0" };
        let inplace = self.inplace.min(2).to_string();
        let rt_preset = self.rt_preset.min((RT_PRESETS.len() - 1) as u8).to_string();
        let dlss_fg = match self.dlss_fg {
            2..=4 => self.dlss_fg.to_string(),
            _ => "0".to_owned(),
        };
        let threads = THREAD_PROFILES.get(self.threads).map_or("auto", |(k, _)| *k);
        let all = [
            ("exe", self.exe.as_str()),
            ("dlss", bit(self.dlss)),
            ("framegen_3", bit(self.framegen_3)),
            ("dlss_fg", dlss_fg.as_str()),
            ("output", self.output.as_str()),
            ("ultrawide", bit(self.ultrawide)),
            ("series_s", bit(self.series_s)),
            ("borderless", bit(self.borderless)),
            ("ray_tracing", bit(self.ray_tracing)),
            ("rt_preset", rt_preset.as_str()),
            ("pc_quality", bit(self.pc_quality)),
            ("fast", bit(self.fast)),
            ("stream", bit(self.stream)),
            ("soft", bit(self.soft)),
            ("gpu_opt", bit(self.gpu_opt)),
            ("nvidia", bit(self.nvidia)),
            ("adapter", self.adapter.as_str()),
            ("inplace", inplace.as_str()),
            ("threads", threads),
            ("log", bit(self.log)),
            ("skip_intro", bit(self.skip_intro)),
            ("prepare", bit(self.prepare)),
            ("save_profile", self.save_profile.as_str()),
            ("extra", self.extra.as_str()),
        ];
        all.iter().map(|(k, v)| format!("{k}={}\n", v.replace(['\r', '\n'], " "))).collect()
    }

    /// The menu's file with what both can change.
    pub(super) fn menu(&self, old: &str) -> String {
        let mut text = with_line(old, "fsr_profile", PROFILES[self.fsr].0);
        text = with_line(&text, "fsr_version", if self.fsr4 { "4" } else { "3" });
        text = with_line(&text, "fsr_framegen", if self.framegen { "1" } else { "0" });
        with_line(&text, "frame_interval_ms", &self.cap)
    }

    /// The settings of a run (as `play.ps1` sets them for the same choices).
    pub(super) fn settings(&self, diagnostics: bool) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let mut put = |set: Set| out.extend(set.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())));
        put(BASE);
        // (The safe mode of play.ps1 is all three of these off.)
        put(if self.safe() { SAFE } else { NOT_SAFE });
        if self.ray_tracing {
            put(RAY_TRACING);
        }
        if self.pc_quality {
            put(PC_QUALITY);
        }
        if self.borderless {
            put(BORDERLESS);
        }
        if self.skip_intro {
            put(SKIP_INTRO);
        }
        if self.fast {
            put(FAST);
            if self.soft {
                put(FAST_SOFT);
            }
        }
        if self.stream {
            put(STREAM);
        }
        if self.soft {
            put(SOFT);
        }
        if self.gpu_opt {
            put(GPU_OPT);
            if !self.ray_tracing {
                put(GPU_OPT_NO_RT);
            }
        }
        put(if self.nvidia { NVIDIA } else { NO_NVIDIA });
        if self.ray_tracing {
            put(&[
                ("VICTORY_NATIVE_DXR", "1"),
                ("VICTORY_RAYQUERY_ALLOW", "*"),
                ("VICTORY_NATIVE_DXR_COMPACT", "1"),
                ("VICTORY_NATIVE_DXR_BORN_RELEASE", "1"),
                ("VICTORY_NATIVE_DXR_FACE_POOL", "1"),
                ("VICTORY_RAYQUERY_FACE_POOL", "1"),
                ("VICTORY_NATIVE_DXR_SKIP_XBOX_BUILDER", "1"),
                ("VICTORY_TWINS_NOT_RESIDENT", "1"),
                ("VICTORY_PIPELINE_WAIT_MS", "8"),
                ("VICTORY_COMPUTE_WAIT_MS", "500"),
                ("VICTORY_STREAM_BUDGET_MB", "4096"),
            ]);
            match self.rt_preset {
                0 => put(&[("VICTORY_RT_PRESET", "balanced")]),
                1 => put(&[("VICTORY_RT_PRESET", "performance")]),
                _ => {}
            }
        }
        let fsr_on = self.fsr != 0;
        let dlss_fg_on = self.nvidia && self.framegen && fsr_on && self.dlss_fg >= 2;
        let dlss_on = self.nvidia && fsr_on && (self.dlss || dlss_fg_on);
        let fsr_fg_on = self.framegen && fsr_on && !dlss_fg_on;
        put(if dlss_on { DLSS } else { NO_DLSS });
        if dlss_fg_on {
            put(DLSS_FRAMEGEN);
        } else {
            put(NO_DLSS_FRAMEGEN);
        }
        if fsr_fg_on {
            put(FRAMEGEN);
        }
        if self.gpu_opt {
            out.remove("VICTORY_CARD_BUFFERS_MIN_MB");
        }
        let mut set = |k: &str, v: &str| out.insert(k.to_owned(), v.to_owned());
        if self.fast {
            let (thin, wide) = thread_counts(self.threads);
            set("VICTORY_THIN_THREADS", &thin.to_string());
            set("VICTORY_WIDE_THREADS", &wide.to_string());
        }
        if self.inplace > 0 {
            set("VICTORY_INPLACE", &self.inplace.min(2).to_string());
        }
        if diagnostics {
            set(DRED, if self.fast { "faults" } else { "light" });
        }
        // (Named always, so what the menu saved for a next start does not
        // go before what is chosen here.)
        set("VICTORY_FSR_4K", if fsr_on { PROFILES[self.fsr].0 } else { "0" });
        set("VICTORY_FSR_VERSION", if self.fsr4 { "4" } else { "3" });
        if !fsr_fg_on {
            set("VICTORY_FSR_FRAMEGEN", "0");
        }
        if dlss_fg_on {
            set("VICTORY_DLSS_FG_MULT", &self.dlss_fg.clamp(2, 4).to_string());
        }
        if self.framegen_3 {
            set("VICTORY_FRAMEGEN_VERSION", "3");
        }
        if !self.adapter.trim().is_empty() {
            set("VICTORY_D3D12_ADAPTER", self.adapter.trim());
        }
        if !victory_hle::profiles::is_default_name(&self.save_profile) {
            set("VICTORY_SAVE_PROFILE", self.save_profile.trim());
        }
        let out_res = self.output.trim();
        if !out_res.is_empty() && !out_res.eq_ignore_ascii_case("3840x2160") {
            set("VICTORY_OUTPUT", out_res);
        }
        let (eff_w, eff_h) = self.effective_output();
        if self.ultrawide || victory_loader::resolution::is_non_16_9(eff_w, eff_h) {
            set("VICTORY_ULTRAWIDE", "1");
        }
        set("VICTORY_FRAME_INTERVAL_MS", &self.cap);
        // Series S mode at the console's own output size, whatever the
        // settings a Series X run saved: larger ones do not start there.
        if self.series_s && (eff_w, eff_h) != self.chosen_output() {
            set("VICTORY_OUTPUT", "1920x1080");
        }
        out.extend(extra(&self.extra));
        out
    }

    pub(super) fn safe(&self) -> bool {
        !self.fast && !self.stream && !self.soft && !self.gpu_opt
    }
}

/// The settings typed in: `VICTORY_` names only, the rest is left out.
pub(super) fn extra(text: &str) -> BTreeMap<String, String> {
    text.split([';', '\n'])
        .filter_map(|part| part.split_once('='))
        .map(|(k, v)| (k.trim().to_uppercase(), v.trim().to_owned()))
        .filter(|(k, _)| k.strip_prefix("VICTORY_").is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `VICTORY_NAME = 'value'` of play.ps1's code.
    fn script() -> std::collections::BTreeSet<(String, String)> {
        let text = include_str!("../../../../scripts/play.ps1");
        let code: String = text.lines().filter(|l| !l.trim_start().starts_with('#')).map(|l| format!("{l}\n")).collect();
        let mut out = std::collections::BTreeSet::new();
        for part in code.split("VICTORY_").skip(1) {
            let name: String = part.chars().take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_').collect();
            let rest = part[name.len()..].trim_start();
            if let Some(value) = rest.strip_prefix('=').map(str::trim_start).and_then(|r| r.strip_prefix('\'')) {
                let value = value.split('\'').next().unwrap_or("");
                out.insert((format!("VICTORY_{name}"), value.to_owned()));
            }
        }
        out
    }

    #[test]
    fn the_settings_are_those_of_the_script() {
        let mut ours: std::collections::BTreeSet<(String, String)> = [
            BASE, SAFE, NOT_SAFE, RAY_TRACING, PC_QUALITY, BORDERLESS, SKIP_INTRO, FRAMEGEN, DLSS, NO_DLSS, DLSS_FRAMEGEN, NO_DLSS_FRAMEGEN, FAST, FAST_SOFT, GPU_OPT, GPU_OPT_NO_RT, NVIDIA, NO_NVIDIA, CBV, STREAM, SOFT, MEMORY,
        ]
        .iter()
        .flat_map(|set| set.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())))
        .collect();
        ours.insert((DRED.into(), "light".into()));
        ours.insert((DRED.into(), "faults".into()));
        assert_eq!(ours, script());
    }

    #[test]
    fn what_is_chosen_is_kept() {
        let c = Choices {
            exe: r"C:\a b\game.exe".into(),
            fsr: 2,
            fsr4: false,
            dlss: true,
            framegen: true,
            framegen_3: true,
            dlss_fg: 3,
            cap: "16.667".into(),
            output: "3440x1440".into(),
            ultrawide: true,
            series_s: true,
            borderless: true,
            ray_tracing: true,
            rt_preset: 1,
            pc_quality: false,
            fast: false,
            stream: false,
            soft: false,
            gpu_opt: true,
            nvidia: true,
            adapter: "NVIDIA GeForce RTX 4070 SUPER".into(),
            inplace: 2,
            threads: 4,
            log: false,
            skip_intro: true,
            prepare: true,
            save_profile: "Testing".into(),
            extra: "VICTORY_A=1; VICTORY_B=2=3".into(),
        };
        let menu = c.menu("cheats=1\nfsr_profile=quality\n");
        assert!(menu.contains("cheats=1\n"), "the menu's other settings stay: {menu}");
        assert_eq!(Choices::read(&c.own(), &menu), c);
        assert_eq!(Choices::read("", ""), Choices::default());
        // Auto-detect enables NVIDIA mode, DLSS, DLSS FG (2x), and safe in-place on NVIDIA GPUs.
        let nv = Choices::read_for("", "", Some(GpuVendor::Nvidia));
        assert!(nv.nvidia && !nv.fsr4 && nv.dlss && nv.dlss_fg == 2 && nv.framegen_3 && nv.inplace == 0);
        let nv_env = nv.settings(false);
        assert_eq!(nv_env["VICTORY_NVIDIA"], "1");
        assert_eq!(nv_env["VICTORY_MESH_SPLIT"], "1");
        assert_eq!(nv_env["VICTORY_PORT_CBV"], "0");
        assert_eq!(nv_env["VICTORY_PORT_CONSTANTS"], "0");
        assert_eq!(nv_env["VICTORY_SUBMIT_PREP"], "0");
        assert_eq!(nv_env["VICTORY_RELAY_COPY"], "0");
        assert_eq!(nv_env["VICTORY_TITLE_CBV_ALIGN"], "all");
        assert_eq!(nv_env["VICTORY_TITLE_RING_PAGES"], "96");
        assert!(!nv_env.contains_key("VICTORY_CARD_ALL"));
        assert_eq!(nv_env["VICTORY_CARD_BUFFERS_MIN_KB"], "64");
        assert_eq!(nv_env["VICTORY_CARD_BUFFERS_MB"], "1536");
        assert_eq!(nv_env["VICTORY_CARD_WINDOWS_MB"], "0");
        assert_eq!(nv_env["VICTORY_RIPE_BLOCKS"], "0");
        assert_eq!(nv_env["VICTORY_SYNC_FINE"], "1");
        assert_eq!(nv_env["VICTORY_WC_NO_BACK"], "1");
        assert_eq!(nv_env["VICTORY_WC_NO_BACK_MIN_KB"], "1024");
        assert_eq!(nv_env["VICTORY_NONCOHERENT_NO_BACK"], "1");
        assert_eq!(nv_env["VICTORY_LEAVE_OUT"], "02384a60fda6f2d0,731a39171b568298");
        assert!(!nv_env.contains_key("VICTORY_INDIRECT_CLAMP"));
        assert_eq!(nv_env["VICTORY_FRAMEGEN_VERSION"], "3");
        assert_eq!(nv_env["VICTORY_FSR_VERSION"], "3");
        assert_eq!(nv_env["VICTORY_DLSS"], "0"); // upscaler profile is Off until chosen
        assert_eq!(nv_env["VICTORY_DLSS_FRAMEGEN"], "0");
        assert!(!nv_env.contains_key("VICTORY_INPLACE"));
        // With a 4K upscaling profile and frame generation enabled on NVIDIA, DLSS + DLSS FG activate.
        let nv_dlss = Choices { fsr: 1, framegen: true, dlss_fg: 4, ..nv };
        let nv_dlss_env = nv_dlss.settings(false);
        assert_eq!(nv_dlss_env["VICTORY_FSR_4K"], "quality");
        assert_eq!(nv_dlss_env["VICTORY_DLSS"], "1");
        assert_eq!(nv_dlss_env["VICTORY_DLSS_FRAMEGEN"], "1");
        assert_eq!(nv_dlss_env["VICTORY_DLSS_FG_MULT"], "4");
        assert_eq!(nv_dlss_env["VICTORY_FSR_FRAMEGEN"], "0");
        // Detected GPU vendor always controls NVIDIA mode (saved `nvidia=` cannot override it).
        let nv_saved_off = Choices::read_for("nvidia=0\n", "", Some(GpuVendor::Nvidia));
        assert!(nv_saved_off.nvidia);
        assert_eq!(nv_saved_off.settings(false)["VICTORY_NVIDIA"], "1");
        let amd_saved_on = Choices::read_for("nvidia=1\n", "", Some(GpuVendor::Amd));
        assert!(!amd_saved_on.nvidia);
        assert_eq!(amd_saved_on.settings(false)["VICTORY_NVIDIA"], "0");
        // AMD defaults keep NVIDIA mode and DLSS off, and saved DLSS flags are cleared on AMD.
        let amd = Choices::read_for("dlss=1\ndlss_fg=4\n", "fsr_profile=ultra-performance\n", Some(GpuVendor::Amd));
        assert!(!amd.nvidia && amd.fsr4 && !amd.dlss && amd.dlss_fg == 0 && !amd.framegen_3 && amd.inplace == 1);
        assert_eq!(amd.fsr, 4);
        assert_eq!(amd.settings(false)["VICTORY_FSR_4K"], "ultra-performance");
        assert_eq!(amd.settings(false)["VICTORY_NVIDIA"], "0");
        assert_eq!(amd.settings(false)["VICTORY_DLSS"], "0");
        assert_eq!(amd.settings(false)["VICTORY_DLSS_FRAMEGEN"], "0");
    }

    #[test]
    fn what_a_run_gets() {
        let c = Choices { fsr: 1, framegen: true, gpu_opt: false, inplace: 0, ..Choices::default() };
        let s = c.settings(false);
        assert_eq!(s["VICTORY_FSR_4K"], "quality");
        assert_eq!(s["VICTORY_FSR_VERSION"], "4");
        assert_eq!(s["VICTORY_FSR_FRAMEGEN"], "1");
        assert_eq!(s["VICTORY_JOIN_SEND"], "1");
        assert_eq!(s["VICTORY_CARD_BUFFERS_MIN_MB"], "1");
        assert!(!s.contains_key("VICTORY_CARD_BUFFERS_MIN_KB"));
        assert!(!s.contains_key("VICTORY_LEGACY_MUL"));
        assert!(!s.contains_key("VICTORY_TARGET_BARRIERS"));
        assert!(!s.contains_key("VICTORY_JOIN_BARRIERS_MORE"));
        assert!(!s.contains_key("VICTORY_JOIN_CLAMP_BARRIERS"));
        assert!(!s.contains_key(DRED));
        // Defaults have Extra GPU optimizations and In-place Windows (1) enabled.
        let opt = Choices::default().settings(false);
        assert_eq!(opt["VICTORY_JOIN_BARRIERS_MORE"], "1");
        assert_eq!(opt["VICTORY_JOIN_CLAMP_BARRIERS"], "1");
        assert_eq!(opt["VICTORY_TARGET_BARRIERS"], "1");
        assert_eq!(opt["VICTORY_CARD_BUFFERS_MIN_KB"], "256");
        assert_eq!(opt["VICTORY_LEGACY_MUL"], "data");
        assert_eq!(opt["VICTORY_SUBMIT_PREP"], "full");
        assert_eq!(opt["VICTORY_PORT_CBV"], "1");
        assert_eq!(opt["VICTORY_SHADER_OPT"], "255");
        assert_eq!(opt["VICTORY_FAST_MATH"], "1");
        assert_eq!(opt["VICTORY_NATIVE_FP16"], "1");
        assert_eq!(opt["VICTORY_MESH_SPLIT"], "0");
        assert!(!opt.contains_key("VICTORY_INDIRECT_CLAMP"));
        assert_eq!(opt["VICTORY_CARD_AWAKE"], "0");
        assert_eq!(opt["VICTORY_RECOMP"], "2");
        assert_eq!(opt["VICTORY_RT_PRESET"], "nort");
        assert_eq!(opt["VICTORY_INPLACE"], "1");
        assert_eq!(opt["VICTORY_SMALL_CULL"], "1.35");
        assert_eq!(opt["VICTORY_LOD_SCALE"], "0.85");
        assert!(opt["VICTORY_TITLE_QUALITY"].contains("volumetricsRaymarchQuality=0"));
        assert!(!opt.contains_key("VICTORY_CARD_BUFFERS_MIN_MB"));
        let stock_q = Choices { pc_quality: false, ..Choices::default() }.settings(false);
        assert!(!stock_q.contains_key("VICTORY_TITLE_QUALITY"));
        assert!(!stock_q.contains_key("VICTORY_SMALL_CULL"));
        assert!(!stock_q.contains_key("VICTORY_LOD_SCALE"));
        let opt_rt = Choices { ray_tracing: true, ..Choices::default() }.settings(false);
        assert_eq!(opt_rt["VICTORY_NATIVE_DXR"], "1");
        assert_eq!(opt_rt["VICTORY_NATIVE_DXR_FACE_POOL"], "1");
        assert_eq!(opt_rt["VICTORY_RT_PRESET"], "balanced");
        let opt_rt_stock = Choices { ray_tracing: true, rt_preset: 2, ..Choices::default() }.settings(false);
        assert!(!opt_rt_stock.contains_key("VICTORY_RT_PRESET"));
        // In-place memory & CPU-scaled worker thread profiles.
        assert!(!s.contains_key("VICTORY_INPLACE"));
        let ip = Choices { inplace: 1, threads: 4, ..Choices::default() }.settings(false);
        assert_eq!(ip["VICTORY_INPLACE"], "1");
        let (max_thin, max_wide) = thread_counts(4);
        assert_eq!(ip["VICTORY_THIN_THREADS"], max_thin.to_string());
        assert_eq!(ip["VICTORY_WIDE_THREADS"], max_wide.to_string());
        // Scaling across smaller and larger CPUs for every preset.
        assert_eq!(threads_for(0, 8), (6, 2));
        assert_eq!(threads_for(1, 8), (3, 1));
        assert_eq!(threads_for(4, 8), (8, 4));
        assert_eq!(threads_for(0, 16), (12, 5));
        assert_eq!(threads_for(2, 16), (8, 4));
        assert_eq!(threads_for(4, 16), (16, 8));
        assert_eq!(threads_for(0, 32), (16, 10));
        assert_eq!(threads_for(4, 32), (20, 12));
        // Skip intro sets VICTORY_SKIP_BINK=intro (and stays unset when off).
        assert!(!s.contains_key("VICTORY_SKIP_BINK"));
        let skipped = Choices { skip_intro: true, ..Choices::default() }.settings(false);
        assert_eq!(skipped["VICTORY_SKIP_BINK"], "intro");
        // Series S mode keeps the PC upscaler and frame generation, at the console's own output size.
        let ss = Choices { series_s: true, fsr: 1, framegen: true, ..Choices::default() }.settings(false);
        assert_eq!((ss["VICTORY_FSR_4K"].as_str(), ss["VICTORY_FSR_FRAMEGEN"].as_str()), ("quality", "1"));
        assert_eq!(ss["VICTORY_OUTPUT"], "1920x1080");
        // (And the output list says so for the entries that do not stand there.)
        let s_mode = Choices { series_s: true, ..Choices::default() };
        assert_eq!(s_mode.series_s_output_label("").as_deref(), Some("1920\u{00d7}1080 (Series S \u{00b7} Default)"));
        assert_eq!(s_mode.series_s_output_label("2560x1440").as_deref(), Some("2560\u{00d7}1440 (1920\u{00d7}1080 on Series S)"));
        assert_eq!(s_mode.series_s_output_label("1280x720"), None);
        assert_eq!(s_mode.series_s_output_label("1920x1080"), None);
        assert_eq!(Choices::default().series_s_output_label("2560x1440"), None);
        assert!(!Choices::default().settings(false).contains_key("VICTORY_OUTPUT"));
        // Frame generation needs the upscaler.
        let s = Choices { framegen: true, ..Choices::default() }.settings(true);
        assert_eq!((s["VICTORY_FSR_4K"].as_str(), s["VICTORY_FSR_FRAMEGEN"].as_str()), ("0", "0"));
        assert_eq!(s[DRED], "faults");
        let safe = Choices { fast: false, stream: false, soft: false, gpu_opt: false, ..Choices::default() }.settings(false);
        assert_eq!(safe["VICTORY_LAND_ECHO"], "0");
        assert!(!safe.contains_key("VICTORY_THIN"));
        // What is typed in goes over the rest; only our settings.
        let typed = Choices { extra: "victory_relay = 1; PATH=x; VICTORY_=2; VICTORY_A B=1".into(), ..Choices::default() };
        let s = typed.settings(false);
        assert_eq!(s["VICTORY_RELAY"], "1");
        assert!(s.keys().all(|k| k.starts_with("VICTORY_")));
        assert_eq!(extra(&typed.extra).len(), 1);
    }
}
