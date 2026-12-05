//! NVIDIA DLSS Super Resolution & DLSS Frame Generation (DLSS-G + Reflex)
//! via the NVIDIA Streamline SDK v2.x C ABI (`sl.interposer.dll`).
//!
//! No NVIDIA binaries are stored in the repository (see `docs/asset-policy.md`).
//! At runtime `sl.interposer.dll` (and its sibling Streamline / NGX plugins:
//! `sl.common.dll`, `sl.dlss.dll`, `nvngx_dlss.dll`, plus `sl.dlss_g.dll`,
//! `sl.reflex.dll`, `sl.pcl.dll`, `nvngx_dlssg.dll` for Frame Generation) are
//! loaded dynamically from:
//!   1. `VICTORY_STREAMLINE_DIR` / `[paths].streamline_dir` in `victory.toml`,
//!   2. a `streamline` folder beside `victory.exe`, or
//!   3. `%LOCALAPPDATA%\revictory\streamline`.
//!
//! Integration uses Streamline's **manual hooking** mode
//! (`PreferenceFlags::eUseManualHooking | eDisableCLStateTracking |
//! eUseFrameBasedResourceTagging`):
//! - `init_for_device()` calls `slInit` -> `slSetD3DDevice(native)` ->
//!   upgrades a temporary `ID3D12Device` pointer via `slUpgradeInterface` to
//!   create the presenting `ID3D12CommandQueue` (only when DLSS-G is active).
//! - `create_swap_chain()` upgrades `IDXGIFactory2` via `slUpgradeInterface`,
//!   creates the swap chain through the proxy factory so Streamline intercepts
//!   `Present` / `ResizeBuffers` / `GetCurrentBackBufferIndex`, and activates
//!   NVIDIA Reflex (`ReflexMode::eLowLatency`), which DLSS-G requires.
//! - `evaluate_dlss()` sets Streamline per-frame constants, DLSS options,
//!   frame-based resource tags, and evaluates `kFeatureDLSS` on the title's
//!   command list.
//! - `DlssSwap` tags HUD-less color and overlay UI textures before `Present`,
//!   toggles `DLSSGMode::eOn` / `eOff` live with the F1 menu (`live::FRAMEGEN`),
//!   and reports presented vs real frame rates to the F3 HUD.
//!
//! The FFI definitions below are written by hand from the public MIT-licensed
//! NVIDIA Streamline SDK v2 headers (`sl_struct.h`, `sl_core_types.h`,
//! `sl_consts.h`, `sl_dlss.h`, `sl_dlss_g.h`, `sl_reflex.h`, `sl_pcl.h`).

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

/// The Streamline interposer DLL loaded dynamically at runtime.
pub const INTERPOSER_DLL: &str = "sl.interposer.dll";
/// Where users obtain the NVIDIA Streamline SDK redistributable DLLs.
pub const SDK_HINT: &str = "NVIDIA Streamline SDK (github.com/NVIDIA-RTX/Streamline, bin/x64): sl.interposer.dll, sl.common.dll, sl.dlss.dll, nvngx_dlss.dll (plus sl.dlss_g.dll, sl.reflex.dll, sl.pcl.dll, nvngx_dlssg.dll for Frame Generation)";

/// Exact NVIDIA Streamline SDK v2 C ABI definitions.
#[allow(dead_code)]
pub(crate) mod ffi {
    use std::ffi::{c_char, c_void};

    pub const SDK_VERSION_MAGIC: u64 = 0xfedc;
    /// Streamline SDK 2.14.1 ABI token (`major=2, minor=14, patch=1`).
    pub const SDK_VERSION: u64 = (2u64 << 48) | (14u64 << 32) | (1u64 << 16) | SDK_VERSION_MAGIC;

    pub const RESULT_OK: i32 = 0;
    pub const RESULT_WARN_OUT_OF_VRAM: i32 = 39;

    pub const FEATURE_DLSS: u32 = 0;
    pub const FEATURE_REFLEX: u32 = 3;
    pub const FEATURE_PCL: u32 = 4;
    pub const FEATURE_DLSS_G: u32 = 1000;

    pub const BUFFER_DEPTH: u32 = 0;
    pub const BUFFER_MOTION_VECTORS: u32 = 1;
    pub const BUFFER_HUDLESS_COLOR: u32 = 2;
    pub const BUFFER_SCALING_INPUT_COLOR: u32 = 3;
    pub const BUFFER_SCALING_OUTPUT_COLOR: u32 = 4;
    pub const BUFFER_EXPOSURE: u32 = 13;
    pub const BUFFER_UI_COLOR_AND_ALPHA: u32 = 23;
    pub const BUFFER_REACTIVE_MASK_HINT: u32 = 36;
    pub const BUFFER_TRANSPARENCY_MASK_HINT: u32 = 37;
    pub const BUFFER_BACKBUFFER: u32 = 53;

    pub const RES_TYPE_TEX2D: i8 = 0;

    pub const LIFECYCLE_ONLY_VALID_NOW: u32 = 0;
    pub const LIFECYCLE_VALID_UNTIL_PRESENT: u32 = 1;
    pub const LIFECYCLE_VALID_UNTIL_EVALUATE: u32 = 2;

    pub const BOOL_FALSE: i8 = 0;
    pub const BOOL_TRUE: i8 = 1;
    pub const BOOL_INVALID: i8 = 2;

    pub const LOG_LEVEL_OFF: u32 = 0;
    pub const LOG_LEVEL_DEFAULT: u32 = 1;
    pub const LOG_LEVEL_VERBOSE: u32 = 2;

    pub const LOG_TYPE_INFO: u32 = 0;
    pub const LOG_TYPE_WARN: u32 = 1;
    pub const LOG_TYPE_ERROR: u32 = 2;

    pub const PREF_DISABLE_CL_STATE_TRACKING: u64 = 1 << 0;
    pub const PREF_DISABLE_DEBUG_TEXT: u64 = 1 << 1;
    pub const PREF_USE_MANUAL_HOOKING: u64 = 1 << 2;
    pub const PREF_ALLOW_OTA: u64 = 1 << 3;
    pub const PREF_LOAD_DOWNLOADED_PLUGINS: u64 = 1 << 6;
    pub const PREF_USE_FRAME_BASED_RESOURCE_TAGGING: u64 = 1 << 7;

    pub const ENGINE_CUSTOM: u32 = 0;
    pub const RENDER_API_D3D12: u32 = 1;

    pub const DLSS_MODE_OFF: u32 = 0;
    pub const DLSS_MODE_MAX_PERFORMANCE: u32 = 1;
    pub const DLSS_MODE_BALANCED: u32 = 2;
    pub const DLSS_MODE_MAX_QUALITY: u32 = 3;
    pub const DLSS_MODE_ULTRA_PERFORMANCE: u32 = 4;
    pub const DLSS_MODE_ULTRA_QUALITY: u32 = 5;
    pub const DLSS_MODE_DLAA: u32 = 6;

    pub const DLSS_PRESET_DEFAULT: u32 = 0;
    pub const DLSS_PRESET_E: u32 = 5;
    pub const DLSS_PRESET_J: u32 = 10;
    pub const DLSS_PRESET_K: u32 = 11;
    pub const DLSS_PRESET_L: u32 = 12;
    pub const DLSS_PRESET_M: u32 = 13;

    pub const DLSSG_MODE_OFF: u32 = 0;
    pub const DLSSG_MODE_ON: u32 = 1;
    pub const DLSSG_MODE_AUTO: u32 = 2;

    pub const DLSSG_FLAG_RETAIN_RESOURCES_WHEN_OFF: u32 = 1 << 3;

    pub const DLSSG_STATUS_OK: u32 = 0;
    pub const DLSSG_STATUS_FAIL_RES_TOO_LOW: u32 = 1 << 0;
    pub const DLSSG_STATUS_FAIL_NO_REFLEX: u32 = 1 << 1;
    pub const DLSSG_STATUS_FAIL_HDR_FORMAT: u32 = 1 << 2;
    pub const DLSSG_STATUS_FAIL_CONSTANTS_INVALID: u32 = 1 << 3;
    pub const DLSSG_STATUS_FAIL_BACKBUFFER_IDX: u32 = 1 << 4;

    pub const REFLEX_MODE_OFF: u32 = 0;
    pub const REFLEX_MODE_LOW_LATENCY: u32 = 1;
    pub const REFLEX_MODE_LOW_LATENCY_BOOST: u32 = 2;

    pub const PCL_MARKER_SIMULATION_START: u32 = 0;
    pub const PCL_MARKER_SIMULATION_END: u32 = 1;
    pub const PCL_MARKER_RENDER_SUBMIT_START: u32 = 2;
    pub const PCL_MARKER_RENDER_SUBMIT_END: u32 = 3;
    pub const PCL_MARKER_PRESENT_START: u32 = 4;
    pub const PCL_MARKER_PRESENT_END: u32 = 5;

    pub const INVALID_FLOAT: f32 = 3.40282346638528859811704183484516925440e38_f32;
    pub const INVALID_UINT: u32 = u32::MAX;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct StructType {
        pub data1: u32,
        pub data2: u16,
        pub data3: u16,
        pub data4: [u8; 8],
    }

    pub const GUID_PREFERENCES: StructType = StructType {
        data1: 0x1ca1_0965,
        data2: 0xbf8e,
        data3: 0x432b,
        data4: [0x8d, 0xa1, 0x67, 0x16, 0xd8, 0x79, 0xfb, 0x14],
    };
    pub const GUID_ADAPTER_INFO: StructType = StructType {
        data1: 0x0677_315f,
        data2: 0xa746,
        data3: 0x4492,
        data4: [0x9f, 0x42, 0xcb, 0x61, 0x42, 0xc9, 0xc3, 0xd4],
    };
    pub const GUID_VIEWPORT_HANDLE: StructType = StructType {
        data1: 0x171b_6435,
        data2: 0x9b3c,
        data3: 0x4fc8,
        data4: [0x99, 0x94, 0xfb, 0xe5, 0x25, 0x69, 0xaa, 0xa4],
    };
    pub const GUID_RESOURCE: StructType = StructType {
        data1: 0x3a9d_70cf,
        data2: 0x2418,
        data3: 0x4b72,
        data4: [0x83, 0x91, 0x13, 0xf8, 0x72, 0x1c, 0x72, 0x61],
    };
    pub const GUID_RESOURCE_TAG: StructType = StructType {
        data1: 0x4c6a_5aad,
        data2: 0xb445,
        data3: 0x496c,
        data4: [0x87, 0xff, 0x1a, 0xf3, 0x84, 0x5b, 0xe6, 0x53],
    };
    pub const GUID_CONSTANTS: StructType = StructType {
        data1: 0xdcd3_5ad7,
        data2: 0x4e4a,
        data3: 0x4bad,
        data4: [0xa9, 0x0c, 0xe0, 0xc4, 0x9e, 0xb2, 0x3a, 0xfe],
    };
    pub const GUID_DLSS_OPTIONS: StructType = StructType {
        data1: 0x6ac8_26e4,
        data2: 0x4c61,
        data3: 0x4101,
        data4: [0xa9, 0x2d, 0x63, 0x8d, 0x42, 0x10, 0x57, 0xb8],
    };
    pub const GUID_DLSS_STATE: StructType = StructType {
        data1: 0x9366_b056,
        data2: 0x8c01,
        data3: 0x463c,
        data4: [0xbb, 0x91, 0xe6, 0x87, 0x82, 0x63, 0x6c, 0xe9],
    };
    pub const GUID_DLSSG_OPTIONS: StructType = StructType {
        data1: 0xfac5_f1cb,
        data2: 0x2dfd,
        data3: 0x4f36,
        data4: [0xa1, 0xe6, 0x3a, 0x9e, 0x86, 0x52, 0x56, 0xc5],
    };
    pub const GUID_DLSSG_STATE: StructType = StructType {
        data1: 0xcc8a_c8e1,
        data2: 0xa179,
        data3: 0x44f5,
        data4: [0x97, 0xfa, 0xe7, 0x41, 0x12, 0xf9, 0xbc, 0x61],
    };
    pub const GUID_REFLEX_OPTIONS: StructType = StructType {
        data1: 0xf03a_f81a,
        data2: 0x6d0b,
        data3: 0x4902,
        data4: [0xa6, 0x51, 0xc4, 0x96, 0x5e, 0x21, 0x54, 0x34],
    };
    pub const GUID_FEATURE_VERSION: StructType = StructType {
        data1: 0x6d5b_51f0,
        data2: 0x076b,
        data3: 0x486d,
        data4: [0x99, 0x95, 0x5a, 0x56, 0x10, 0x43, 0xf5, 0xc1],
    };

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct BaseStructure {
        pub next: *mut BaseStructure,
        pub struct_type: StructType,
        pub struct_version: usize,
    }

    impl BaseStructure {
        pub const fn new(struct_type: StructType, struct_version: usize) -> Self {
            Self {
                next: std::ptr::null_mut(),
                struct_type,
                struct_version,
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct Version {
        pub major: u32,
        pub minor: u32,
        pub build: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct FeatureVersion {
        pub base: BaseStructure,
        pub version_sl: Version,
        pub version_ngx: Version,
    }

    pub type LogMessageCallback = unsafe extern "C" fn(log_type: u32, msg: *const c_char);

    #[repr(C)]
    pub struct Preferences {
        pub base: BaseStructure,
        pub show_console: bool,
        pub log_level: u32,
        pub paths_to_plugins: *const *const u16,
        pub num_paths_to_plugins: u32,
        pub path_to_logs_and_data: *const u16,
        pub allocate_callback: *const c_void,
        pub release_callback: *const c_void,
        pub log_message_callback: Option<LogMessageCallback>,
        pub flags: u64,
        pub features_to_load: *const u32,
        pub num_features_to_load: u32,
        pub application_id: u32,
        pub engine: u32,
        pub engine_version: *const c_char,
        pub project_id: *const c_char,
        pub render_api: u32,
    }

    #[repr(C)]
    pub struct AdapterInfo {
        pub base: BaseStructure,
        pub device_luid: *mut u8,
        pub device_luid_size_in_bytes: u32,
        pub vk_physical_device: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct ViewportHandle {
        pub base: BaseStructure,
        pub value: u32,
    }

    impl ViewportHandle {
        pub const fn new(value: u32) -> Self {
            Self {
                base: BaseStructure::new(GUID_VIEWPORT_HANDLE, 1),
                value,
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
    pub struct Extent {
        pub top: u32,
        pub left: u32,
        pub width: u32,
        pub height: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Resource {
        pub base: BaseStructure,
        pub res_type: i8,
        pub native: *mut c_void,
        pub memory: *mut c_void,
        pub view: *mut c_void,
        pub state: u32,
        pub width: u32,
        pub height: u32,
        pub native_format: u32,
        pub mip_levels: u32,
        pub array_layers: u32,
        pub gpu_virtual_address: u64,
        pub flags: u32,
        pub usage: u32,
        pub internal_flags: u16,
        pub reserved: u16,
    }

    impl Resource {
        pub fn tex2d(native: *mut c_void, state: u32) -> Self {
            Self {
                base: BaseStructure::new(GUID_RESOURCE, 1),
                res_type: RES_TYPE_TEX2D,
                native,
                memory: std::ptr::null_mut(),
                view: std::ptr::null_mut(),
                state,
                width: 0,
                height: 0,
                native_format: 0,
                mip_levels: 0,
                array_layers: 0,
                gpu_virtual_address: 0,
                flags: 0,
                usage: 0,
                internal_flags: 0,
                reserved: 0,
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct ResourceTag {
        pub base: BaseStructure,
        pub resource: *mut Resource,
        pub buffer_type: u32,
        pub lifecycle: u32,
        pub extent: Extent,
    }

    impl ResourceTag {
        pub fn new(resource: *mut Resource, buffer_type: u32, lifecycle: u32, extent: Extent) -> Self {
            Self {
                base: BaseStructure::new(GUID_RESOURCE_TAG, 1),
                resource,
                buffer_type,
                lifecycle,
                extent,
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Constants {
        pub base: BaseStructure,
        pub camera_view_to_clip: [[f32; 4]; 4],
        pub clip_to_camera_view: [[f32; 4]; 4],
        pub clip_to_lens_clip: [[f32; 4]; 4],
        pub clip_to_prev_clip: [[f32; 4]; 4],
        pub prev_clip_to_clip: [[f32; 4]; 4],
        pub jitter_offset: [f32; 2],
        pub mvec_scale: [f32; 2],
        pub camera_pinhole_offset: [f32; 2],
        pub camera_pos: [f32; 3],
        pub camera_up: [f32; 3],
        pub camera_right: [f32; 3],
        pub camera_fwd: [f32; 3],
        pub camera_near: f32,
        pub camera_far: f32,
        pub camera_fov: f32,
        pub camera_aspect_ratio: f32,
        pub motion_vectors_invalid_value: f32,
        pub depth_inverted: i8,
        pub camera_motion_included: i8,
        pub motion_vectors_3d: i8,
        pub reset: i8,
        pub orthographic_projection: i8,
        pub motion_vectors_dilated: i8,
        pub motion_vectors_jittered: i8,
        pub min_relative_linear_depth_object_separation: f32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq)]
    pub struct DlssOptions {
        pub base: BaseStructure,
        pub mode: u32,
        pub output_width: u32,
        pub output_height: u32,
        pub sharpness: f32,
        pub pre_exposure: f32,
        pub exposure_scale: f32,
        pub color_buffers_hdr: i8,
        pub indicator_invert_axis_x: i8,
        pub indicator_invert_axis_y: i8,
        pub dlaa_preset: u32,
        pub quality_preset: u32,
        pub balanced_preset: u32,
        pub performance_preset: u32,
        pub ultra_performance_preset: u32,
        pub ultra_quality_preset: u32,
        pub use_auto_exposure: i8,
        pub alpha_upscaling_enabled: i8,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DlssState {
        pub base: BaseStructure,
        pub estimated_vram_usage_in_bytes: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DlssGOptions {
        pub base: BaseStructure,
        pub mode: u32,
        pub num_frames_to_generate: u32,
        pub flags: u32,
        pub dynamic_res_width: u32,
        pub dynamic_res_height: u32,
        pub num_back_buffers: u32,
        pub mvec_depth_width: u32,
        pub mvec_depth_height: u32,
        pub color_width: u32,
        pub color_height: u32,
        pub color_buffer_format: u32,
        pub mvec_buffer_format: u32,
        pub depth_buffer_format: u32,
        pub hudless_buffer_format: u32,
        pub ui_buffer_format: u32,
        pub on_error_callback: *const c_void,
        pub b_reserved15: i8,
        pub queue_parallelism_mode: u32,
        pub enable_user_interface_recomposition: i8,
        pub dynamic_target_frame_rate: f32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DlssGState {
        pub base: BaseStructure,
        pub estimated_vram_usage_in_bytes: u64,
        pub status: u32,
        pub min_width_or_height: u32,
        pub num_frames_actually_presented: u32,
        pub num_frames_to_generate_max: u32,
        pub b_reserved4: i8,
        pub b_is_vsync_support_available: i8,
        pub inputs_processing_completion_fence: *mut c_void,
        pub last_present_inputs_processing_completion_fence_value: u64,
        pub b_is_dynamic_mfg_supported: i8,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct ReflexOptions {
        pub base: BaseStructure,
        pub mode: u32,
        pub frame_limit_us: u32,
        pub use_markers_to_optimize: bool,
        pub virtual_key: u16,
        pub id_thread: u32,
    }

    // Compile-time ABI layout verification against Streamline SDK v2.14.16 (x86-64 MSVC).
    const _: () = assert!(size_of::<StructType>() == 16);
    const _: () = assert!(size_of::<BaseStructure>() == 32);
    const _: () = assert!(size_of::<Preferences>() == 144);
    const _: () = assert!(size_of::<AdapterInfo>() == 56);
    const _: () = assert!(size_of::<ViewportHandle>() == 40);
    const _: () = assert!(size_of::<Extent>() == 16);
    const _: () = assert!(size_of::<Resource>() == 112);
    const _: () = assert!(size_of::<ResourceTag>() == 64);
    const _: () = assert!(size_of::<Constants>() == 456);
    const _: () = assert!(size_of::<DlssOptions>() == 88);
    const _: () = assert!(size_of::<DlssState>() == 40);
    const _: () = assert!(size_of::<DlssGOptions>() == 120);
    const _: () = assert!(size_of::<DlssGState>() == 88);
    const _: () = assert!(size_of::<ReflexOptions>() == 48);

    pub type SlInit = unsafe extern "C" fn(*const Preferences, u64) -> i32;
    pub type SlShutdown = unsafe extern "C" fn() -> i32;
    pub type SlIsFeatureSupported = unsafe extern "C" fn(u32, *const AdapterInfo) -> i32;
    pub type SlEvaluateFeature = unsafe extern "C" fn(u32, *const c_void, *const *const BaseStructure, u32, *mut c_void) -> i32;
    pub type SlSetTagForFrame = unsafe extern "C" fn(*const c_void, *const ViewportHandle, *const ResourceTag, u32, *mut c_void) -> i32;
    pub type SlSetTag = unsafe extern "C" fn(*const ViewportHandle, *const ResourceTag, u32, *mut c_void) -> i32;
    pub type SlSetConstants = unsafe extern "C" fn(*const Constants, *const c_void, *const ViewportHandle) -> i32;
    pub type SlGetFeatureVersion = unsafe extern "C" fn(u32, *mut FeatureVersion) -> i32;
    pub type SlUpgradeInterface = unsafe extern "C" fn(*mut *mut c_void) -> i32;
    pub type SlGetNativeInterface = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32;
    pub type SlGetFeatureFunction = unsafe extern "C" fn(u32, *const c_char, *mut *mut c_void) -> i32;
    pub type SlGetNewFrameToken = unsafe extern "C" fn(*mut *mut c_void, *const u32) -> i32;
    pub type SlSetD3DDevice = unsafe extern "C" fn(*mut c_void) -> i32;

    pub type SlDlssSetOptions = unsafe extern "C" fn(*const ViewportHandle, *const DlssOptions) -> i32;
    pub type SlDlssGetState = unsafe extern "C" fn(*const ViewportHandle, *mut DlssState) -> i32;
    pub type SlDlssGSetOptions = unsafe extern "C" fn(*const ViewportHandle, *const DlssGOptions) -> i32;
    pub type SlDlssGGetState = unsafe extern "C" fn(*const ViewportHandle, *mut DlssGState, *const DlssGOptions) -> i32;
    pub type SlReflexSetOptions = unsafe extern "C" fn(*const ReflexOptions) -> i32;
    pub type SlReflexSleep = unsafe extern "C" fn(*const c_void) -> i32;
    pub type SlPclSetMarker = unsafe extern "C" fn(u32, *const c_void) -> i32;
}

/// Resource passed into [`evaluate_dlss`].
#[derive(Clone, Copy)]
pub struct DlssResource {
    pub resource: *mut c_void,
    pub state: D3D12_RESOURCE_STATES,
    pub format: DXGI_FORMAT,
    pub width: u32,
    pub height: u32,
}

impl DlssResource {
    pub const EMPTY: Self = Self {
        resource: null_mut(),
        state: D3D12_RESOURCE_STATE_COMMON,
        format: DXGI_FORMAT_UNKNOWN,
        width: 0,
        height: 0,
    };
}

/// Inputs for one DLSS Super Resolution evaluation (converted from the title's
/// temporal upscaler dispatch).
pub struct DlssDispatch {
    pub color_in: DlssResource,
    pub depth: DlssResource,
    pub motion: DlssResource,
    pub exposure: DlssResource,
    pub reactive: DlssResource,
    pub transparency: DlssResource,
    pub color_out: DlssResource,
    pub render_size: [u32; 2],
    pub output_size: [u32; 2],
    pub jitter: [f32; 2],
    /// Pixel-space motion-vector scale from FFX (`dispatch.motion_scale`).
    pub motion_scale: [f32; 2],
    pub pre_exposure: f32,
    pub sharpness: f32,
    pub reset: bool,
    pub near: f32,
    pub far: f32,
    pub fov: f32,
    /// FFX creation flags (bit 0 = HDR, bit 1 = display-res MV, bit 2 = jitter
    /// cancellation, bit 3 = depth inverted, bit 4 = depth infinite, bit 5 = auto exposure).
    pub ffx_flags: u32,
    /// Quality mode (1 = Quality, 2 = Balanced, 3 = Performance, 0 = DLAA).
    pub quality_mode: u8,
}

/// Streamline API function pointers resolved from `sl.interposer.dll` + plugins.
#[allow(dead_code)]
struct Api {
    _module: usize,
    _init: ffi::SlInit,
    shutdown: ffi::SlShutdown,
    is_supported: ffi::SlIsFeatureSupported,
    evaluate: ffi::SlEvaluateFeature,
    set_tag_for_frame: Option<ffi::SlSetTagForFrame>,
    set_tag: Option<ffi::SlSetTag>,
    set_constants: ffi::SlSetConstants,
    get_feature_version: Option<ffi::SlGetFeatureVersion>,
    upgrade_interface: ffi::SlUpgradeInterface,
    get_native_interface: Option<ffi::SlGetNativeInterface>,
    get_feature_function: ffi::SlGetFeatureFunction,
    get_new_frame_token: ffi::SlGetNewFrameToken,
    set_d3d_device: ffi::SlSetD3DDevice,
    dlss_set_options: Option<ffi::SlDlssSetOptions>,
    dlss_get_state: Option<ffi::SlDlssGetState>,
    dlssg_set_options: Option<ffi::SlDlssGSetOptions>,
    dlssg_get_state: Option<ffi::SlDlssGGetState>,
    reflex_set_options: Option<ffi::SlReflexSetOptions>,
    reflex_sleep: Option<ffi::SlReflexSleep>,
    pcl_set_marker: Option<ffi::SlPclSetMarker>,
    dlss_supported: bool,
    dlssg_supported: bool,
    dlss_version: String,
    dlssg_version: String,
}

// SAFETY: Streamline C entry points are process-wide symbols synchronized via `STATE`.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

static STREAMLINE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static API: OnceLock<Option<Api>> = OnceLock::new();
static INITIALIZED: AtomicBool = AtomicBool::new(false);
static FRAME_COUNTER: AtomicU32 = AtomicU32::new(1);
static LAST_FG_STATUS: AtomicU32 = AtomicU32::new(0);
static FG_STATUS_TEXT: Mutex<Option<String>> = Mutex::new(None);

/// Holds Streamline COM proxy interfaces alive for the lifetime of the device.
///
/// `sl.interposer.dll`'s `D3D12CommandQueue` stores a raw non-owning pointer to
/// its parent `sl::interposer::D3D12Device` (`m_device`), which `DXGIFactory`'s
/// `CreateSwapChainForHwnd` dereferences (`proxyQueue->m_device->m_base`).
/// Dropping `proxy_device` right after `CreateCommandQueue` leaves `m_device`
/// dangling and crashes `CreateSwapChainForHwnd` with `0xC0000005`!
struct ProxyInterfaces {
    device: Option<ID3D12Device>,
    queue: Option<ID3D12CommandQueue>,
    factory: Option<IDXGIFactory2>,
}

// SAFETY: D3D12Device, D3D12CommandQueue, and DXGIFactory2 COM interfaces are free-threaded.
unsafe impl Send for ProxyInterfaces {}

static PROXIES: Mutex<ProxyInterfaces> = Mutex::new(ProxyInterfaces {
    device: None,
    queue: None,
    factory: None,
});

#[derive(Default)]
struct RuntimeState {
    /// Most recent Streamline FrameToken pointer created by `evaluate_dlss`.
    last_token: usize,
    last_frame_index: u32,
    dispatched_this_frame: bool,
    mvec_depth_size: [u32; 2],
    mvec_format: u32,
    depth_format: u32,
    last_dlss_opts: Option<ffi::DlssOptions>,
    dlssg_active: bool,
    dlssg_applied_gen: u32,
    dlssg_max_gen: u32,
    reflex_enabled: bool,
    logged_dlssg_error: bool,
}

// SAFETY: `last_dlss_opts` always carries `base.next == null_mut()` and plain scalar fields.
unsafe impl Send for RuntimeState {}

static RUNTIME: Mutex<RuntimeState> = Mutex::new(RuntimeState {
    last_token: 0,
    last_frame_index: 0,
    dispatched_this_frame: false,
    mvec_depth_size: [0, 0],
    mvec_format: 0,
    depth_format: 0,
    last_dlss_opts: None,
    dlssg_active: false,
    dlssg_applied_gen: 0,
    dlssg_max_gen: 1,
    reflex_enabled: false,
    logged_dlssg_error: false,
});

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

/// Whether NVIDIA DLSS Super Resolution is requested (`VICTORY_DLSS=1`).
pub fn dlss_requested() -> bool {
    std::env::var_os("VICTORY_DLSS").is_some_and(|v| v == "1")
}

/// Whether NVIDIA DLSS Frame Generation is requested (`VICTORY_DLSS_FRAMEGEN=1`).
pub fn fg_requested() -> bool {
    std::env::var_os("VICTORY_DLSS_FRAMEGEN").is_some_and(|v| v == "1")
}

/// Requested DLSS Frame Generation multiplier (`VICTORY_DLSS_FG_MULT`: 2, 3, or 4; default 2).
pub fn fg_multiplier() -> u32 {
    parse_fg_multiplier(std::env::var("VICTORY_DLSS_FG_MULT").ok().as_deref())
}

pub fn parse_fg_multiplier(val: Option<&str>) -> u32 {
    match val.map(str::trim) {
        Some("3") | Some("3x") | Some("3X") => 3,
        Some("4") | Some("4x") | Some("4X") => 4,
        _ => 2,
    }
}

/// Parses `VICTORY_DLSS_PRESET` into a Streamline `DLSSPreset` discriminant.
pub fn parse_dlss_preset(val: Option<&str>) -> u32 {
    match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("e") => ffi::DLSS_PRESET_E,
        Some("j") => ffi::DLSS_PRESET_J,
        Some("k") => ffi::DLSS_PRESET_K,
        Some("l") => ffi::DLSS_PRESET_L,
        Some("m") => ffi::DLSS_PRESET_M,
        _ => ffi::DLSS_PRESET_DEFAULT,
    }
}

/// Converts FFX quality mode (0 = DLAA, 1 = Quality, 2 = Balanced,
/// 3 = Performance, 4 = Ultra Performance) into Streamline's `DLSSMode`.
pub fn dlss_mode_for(quality_mode: u8) -> u32 {
    match quality_mode {
        0 => ffi::DLSS_MODE_DLAA,
        1 => ffi::DLSS_MODE_MAX_QUALITY,
        2 => ffi::DLSS_MODE_BALANCED,
        3 => ffi::DLSS_MODE_MAX_PERFORMANCE,
        4 => ffi::DLSS_MODE_ULTRA_PERFORMANCE,
        _ => ffi::DLSS_MODE_MAX_QUALITY,
    }
}

/// Records the configured Streamline SDK directory before device creation.
pub fn configure_dir(dir: Option<&Path>) {
    let mut guard = STREAMLINE_DIR.lock().unwrap_or_else(|e| e.into_inner());
    *guard = dir.map(Path::to_path_buf);
}

/// Resolves the Streamline SDK DLL directory if `sl.interposer.dll` exists in any
/// configured or standard location.
pub fn find_streamline_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let candidates = [
        explicit.map(Path::to_path_buf),
        STREAMLINE_DIR.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        std::env::var_os("VICTORY_STREAMLINE_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        exe_dir.as_ref().map(|d| d.join("streamline")),
        Some(PathBuf::from("bin").join("streamline")),
        exe_dir
            .as_ref()
            .and_then(|d| d.parent().and_then(|p| p.parent()))
            .map(|root| root.join("bin").join("streamline")),
        std::env::var_os("LOCALAPPDATA")
            .map(|l| PathBuf::from(l).join("revictory").join("streamline")),
    ];
    candidates.into_iter().flatten().find(|dir| dir.join(INTERPOSER_DLL).is_file())
}

/// Whether NVIDIA Streamline DLSS Super Resolution initialized and is supported.
pub fn dlss_ready() -> bool {
    API.get().and_then(Option::as_ref).is_some_and(|a| a.dlss_supported && a.dlss_set_options.is_some())
}

/// Whether NVIDIA Streamline DLSS Frame Generation initialized and is supported.
pub fn fg_ready() -> bool {
    API.get().and_then(Option::as_ref).is_some_and(|a| a.dlssg_supported && a.dlssg_set_options.is_some())
}

/// Human-readable DLSS version string (e.g. `"3.7.20"` or `"Streamline"`).
pub fn dlss_version_label() -> String {
    API.get()
        .and_then(Option::as_ref)
        .map(|a| a.dlss_version.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Streamline".to_owned())
}

/// Status text for the F1 in-game menu when DLSS Frame Generation is active/configured.
pub fn fg_status_line() -> Option<(String, bool)> {
    if !fg_requested() {
        return None;
    }
    let text = FG_STATUS_TEXT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if fg_ready() {
        let state = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
        let mult = fg_multiplier().min(state.dlssg_max_gen.saturating_add(1).max(2));
        let msg = if let Some(t) = text {
            t
        } else if state.dlssg_active {
            format!("NVIDIA DLSS Frame Generation ({mult}x + Reflex)")
        } else {
            format!("NVIDIA DLSS Frame Generation ({mult}x, standby)")
        };
        Some((msg, true))
    } else {
        Some((
            text.unwrap_or_else(|| "NVIDIA DLSS Frame Generation unavailable (missing Streamline DLLs or unsupported GPU)".to_owned()),
            false,
        ))
    }
}

fn set_fg_status(text: impl Into<String>) {
    *FG_STATUS_TEXT.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.into());
}

unsafe extern "C" fn sl_log_callback(log_type: u32, msg: *const c_char) {
    if msg.is_null() {
        return;
    }
    // SAFETY: NUL-terminated UTF-8/ASCII string from Streamline.
    let text = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    match log_type {
        ffi::LOG_TYPE_ERROR => tracing::warn!(streamline = trimmed, "NVIDIA Streamline error"),
        ffi::LOG_TYPE_WARN => tracing::debug!(streamline = trimmed, "NVIDIA Streamline warning"),
        _ => tracing::trace!(streamline = trimmed, "NVIDIA Streamline"),
    }
}

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain([0]).collect()
}

unsafe fn proc_addr<T>(module: windows_sys::Win32::Foundation::HMODULE, name: &[u8]) -> Option<T> {
    // SAFETY: `module` is a live loaded DLL handle and `name` is NUL-terminated.
    let p = unsafe { windows_sys::Win32::System::LibraryLoader::GetProcAddress(module, name.as_ptr()) }?;
    Some(unsafe { std::mem::transmute_copy(&p) })
}

unsafe fn feature_fn<T>(get_fn: ffi::SlGetFeatureFunction, feature: u32, name: &[u8]) -> Option<T> {
    let mut ptr: *mut c_void = null_mut();
    let res = unsafe { get_fn(feature, name.as_ptr().cast(), &mut ptr) };
    if res == ffi::RESULT_OK && !ptr.is_null() {
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    } else {
        None
    }
}

/// Initializes NVIDIA Streamline for `device` when `VICTORY_DLSS=1` or
/// `VICTORY_DLSS_FRAMEGEN=1`. When DLSS-G is supported, creates the presenting
/// `ID3D12CommandQueue` through Streamline's proxy `ID3D12Device` (per Manual
/// Hooking guide), keeps the device & queue proxies alive in `PROXIES` for
/// `CreateSwapChainForHwnd`, and returns the underlying native queue for normal
/// host work (avoiding proxy overhead on non-present submits).
pub(crate) fn init_for_device(device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    if !dlss_requested() && !fg_requested() {
        return None;
    }
    let api = API
        .get_or_init(|| init_api(device))
        .as_ref()?;
    if !api.dlssg_supported {
        return None;
    }
    // Per Streamline Manual Hooking guide (section 4.1): upgrade a device
    // interface pointer solely to call `CreateCommandQueue` for the presenting
    // queue so DLSS-G sees it, while keeping the native `ID3D12Device` everywhere else.
    //
    // IMPORTANT: Keep `proxy_dev` AND `proxy_queue` alive in `PROXIES`!
    // Streamline's `D3D12CommandQueue` holds a raw non-owning pointer to its
    // parent `D3D12Device` proxy (`m_device`) and dereferences `m_device->m_base`
    // during `CreateSwapChainForHwnd`. Dropping `proxy_dev` early crashes with 0xC0000005.
    //
    // SAFETY: `device` is a live COM `ID3D12Device`. `slUpgradeInterface`
    // creates a new proxy (refcount 1, internally AddRef'ing `device`) and
    // writes it back into `raw` on `RESULT_OK`.
    unsafe {
        let mut raw: *mut c_void = device.as_raw();
        let res = (api.upgrade_interface)(&mut raw);
        if res != ffi::RESULT_OK || raw.is_null() || raw == device.as_raw() {
            tracing::warn!(res, "Streamline: slUpgradeInterface(ID3D12Device) failed; falling back to native queue");
            return None;
        }
        let proxy_dev = ID3D12Device::from_raw(raw);
        let proxy_queue: ID3D12CommandQueue = match proxy_dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        }) {
            Ok(queue) => queue,
            Err(e) => {
                tracing::warn!(error = %e, "Streamline: proxy CreateCommandQueue failed; falling back to native queue");
                return None;
            }
        };
        // Unwrap the underlying native queue for regular host execution so only
        // `CreateSwapChainForHwnd` uses `proxy_queue` (zero proxy overhead on submits).
        let native_queue = if let Some(get_native) = api.get_native_interface {
            let mut native_raw: *mut c_void = null_mut();
            let nres = get_native(proxy_queue.as_raw(), &mut native_raw);
            if nres == ffi::RESULT_OK && !native_raw.is_null() {
                ID3D12CommandQueue::from_raw(native_raw)
            } else {
                tracing::warn!(nres, "Streamline: slGetNativeInterface(queue) failed; using proxy queue directly");
                proxy_queue.clone()
            }
        } else {
            proxy_queue.clone()
        };
        tracing::info!("Streamline: presenting command queue created via proxy device for DLSS-G");
        let mut proxies = PROXIES.lock().unwrap_or_else(|e| e.into_inner());
        proxies.device = Some(proxy_dev);
        proxies.queue = Some(proxy_queue);
        Some(native_queue)
    }
}

fn init_api(device: &ID3D12Device) -> Option<Api> {
    if !victory_shader::emit::host::is_nvidia(device) {
        tracing::warn!("NVIDIA DLSS / DLSS Frame Generation requested, but the active GPU is not an NVIDIA adapter");
        set_fg_status("DLSS Frame Generation requires an NVIDIA RTX GPU");
        return None;
    }
    let Some(dir) = find_streamline_dir(None) else {
        tracing::warn!(
            dll = INTERPOSER_DLL,
            hint = SDK_HINT,
            "NVIDIA DLSS requested, but sl.interposer.dll was not found (set VICTORY_STREAMLINE_DIR, [paths].streamline_dir, or place DLLs in a streamline/ folder next to victory.exe)"
        );
        set_fg_status("Missing sl.interposer.dll — copy NVIDIA Streamline SDK DLLs to streamline/");
        return None;
    };
    let dll_path = dir.join(INTERPOSER_DLL);
    let dll_w = wide(dll_path.as_os_str());
    let dir_w = wide(dir.as_os_str());
    // SAFETY: LoadLibraryExW with LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR resolves
    // sibling sl.*.dll plugins inside `dir` cleanly.
    let module = unsafe {
        use windows_sys::Win32::System::LibraryLoader::{
            LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LoadLibraryExW,
        };
        LoadLibraryExW(
            dll_w.as_ptr(),
            null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
    };
    if module.is_null() {
        let err = std::io::Error::last_os_error();
        tracing::warn!(path = %dll_path.display(), error = %err, "could not load sl.interposer.dll");
        set_fg_status(format!("Failed to load sl.interposer.dll: {err}"));
        return None;
    }

    // SAFETY: resolving documented C exports from `sl.interposer.dll`.
    let (
        init,
        shutdown,
        is_supported,
        evaluate,
        set_tag_for_frame,
        set_tag,
        set_constants,
        get_feature_version,
        upgrade_interface,
        get_native_interface,
        get_feature_function,
        get_new_frame_token,
        set_d3d_device,
    ) = unsafe {
        let Some(init) = proc_addr::<ffi::SlInit>(module, b"slInit\0") else {
            tracing::warn!("sl.interposer.dll is missing slInit");
            return None;
        };
        let shutdown = proc_addr::<ffi::SlShutdown>(module, b"slShutdown\0")?;
        let is_supported = proc_addr::<ffi::SlIsFeatureSupported>(module, b"slIsFeatureSupported\0")?;
        let evaluate = proc_addr::<ffi::SlEvaluateFeature>(module, b"slEvaluateFeature\0")?;
        let set_tag_for_frame = proc_addr::<ffi::SlSetTagForFrame>(module, b"slSetTagForFrame\0");
        let set_tag = proc_addr::<ffi::SlSetTag>(module, b"slSetTag\0");
        if set_tag_for_frame.is_none() && set_tag.is_none() {
            tracing::warn!("sl.interposer.dll has neither slSetTagForFrame nor slSetTag");
            return None;
        }
        let set_constants = proc_addr::<ffi::SlSetConstants>(module, b"slSetConstants\0")?;
        let get_feature_version = proc_addr::<ffi::SlGetFeatureVersion>(module, b"slGetFeatureVersion\0");
        let upgrade_interface = proc_addr::<ffi::SlUpgradeInterface>(module, b"slUpgradeInterface\0")?;
        let get_native_interface = proc_addr::<ffi::SlGetNativeInterface>(module, b"slGetNativeInterface\0");
        let get_feature_function = proc_addr::<ffi::SlGetFeatureFunction>(module, b"slGetFeatureFunction\0")?;
        let get_new_frame_token = proc_addr::<ffi::SlGetNewFrameToken>(module, b"slGetNewFrameToken\0")?;
        let set_d3d_device = proc_addr::<ffi::SlSetD3DDevice>(module, b"slSetD3DDevice\0")?;
        (
            init,
            shutdown,
            is_supported,
            evaluate,
            set_tag_for_frame,
            set_tag,
            set_constants,
            get_feature_version,
            upgrade_interface,
            get_native_interface,
            get_feature_function,
            get_new_frame_token,
            set_d3d_device,
        )
    };

    let want_fg = fg_requested();
    let mut features = Vec::with_capacity(4);
    if dlss_requested() {
        features.push(ffi::FEATURE_DLSS);
    }
    if want_fg {
        features.push(ffi::FEATURE_PCL);
        features.push(ffi::FEATURE_REFLEX);
        features.push(ffi::FEATURE_DLSS_G);
    }
    let path_ptrs = [dir_w.as_ptr()];
    let mut flags = ffi::PREF_DISABLE_CL_STATE_TRACKING
        | ffi::PREF_DISABLE_DEBUG_TEXT
        | ffi::PREF_USE_MANUAL_HOOKING
        | ffi::PREF_LOAD_DOWNLOADED_PLUGINS;
    // Skip NGX online OTA when local `nvngx_dlss.dll` is already present in
    // `dir` (avoids a ~3s startup stall and benign 0xbad00002 OTA error on
    // unregistered app IDs).
    if !dir.join("nvngx_dlss.dll").is_file() {
        flags |= ffi::PREF_ALLOW_OTA;
    }
    if set_tag_for_frame.is_some() {
        flags |= ffi::PREF_USE_FRAME_BASED_RESOURCE_TAGGING;
    }
    let engine_ver = b"1.0\0";
    let project_id = b"8f4c1a72-5e3b-4d9a-a201-7e5c3b19d640\0";
    let prefs = ffi::Preferences {
        base: ffi::BaseStructure::new(ffi::GUID_PREFERENCES, 1),
        show_console: false,
        log_level: ffi::LOG_LEVEL_DEFAULT,
        paths_to_plugins: path_ptrs.as_ptr(),
        num_paths_to_plugins: path_ptrs.len() as u32,
        path_to_logs_and_data: null(),
        allocate_callback: null(),
        release_callback: null(),
        log_message_callback: Some(sl_log_callback),
        flags,
        features_to_load: features.as_ptr(),
        num_features_to_load: features.len() as u32,
        application_id: 231_313_132,
        engine: ffi::ENGINE_CUSTOM,
        engine_version: engine_ver.as_ptr().cast(),
        project_id: project_id.as_ptr().cast(),
        render_api: ffi::RENDER_API_D3D12,
    };

    // SAFETY: `prefs` and its pointed-to slices outlive `slInit` (Streamline copies preferences).
    let res = unsafe { init(&prefs, ffi::SDK_VERSION) };
    if res != ffi::RESULT_OK {
        tracing::warn!(res, dir = %dir.display(), "Streamline slInit failed");
        set_fg_status(format!("Streamline slInit failed (code {res})"));
        return None;
    }
    INITIALIZED.store(true, Relaxed);

    // Query feature support against this exact adapter's LUID.
    let mut luid = unsafe { device.GetAdapterLuid() };
    let adapter_info = ffi::AdapterInfo {
        base: ffi::BaseStructure::new(ffi::GUID_ADAPTER_INFO, 1),
        device_luid: (&raw mut luid).cast::<u8>(),
        device_luid_size_in_bytes: size_of_val(&luid) as u32,
        vk_physical_device: null_mut(),
    };

    let dlss_res = if dlss_requested() {
        unsafe { is_supported(ffi::FEATURE_DLSS, &adapter_info) }
    } else {
        -1
    };
    let dlss_supported = dlss_res == ffi::RESULT_OK;

    let dlssg_res = if want_fg {
        unsafe { is_supported(ffi::FEATURE_DLSS_G, &adapter_info) }
    } else {
        -1
    };
    let dlssg_supported = dlssg_res == ffi::RESULT_OK;
    if want_fg && !dlssg_supported {
        let reason = match dlssg_res {
            2 => "NVIDIA driver out of date for DLSS Frame Generation",
            3 => "Windows 10 2004+ / Windows 11 required for DLSS Frame Generation",
            4 => "Enable Hardware-Accelerated GPU Scheduling (HAGS) in Windows Graphics Settings for DLSS Frame Generation",
            6 | 7 => "GPU does not support DLSS Frame Generation (requires RTX 40/50 series)",
            15 => "NVIDIA NGX DLSS-G model unavailable (ensure nvngx_dlssg.dll is in streamline/ or NVIDIA App OTA is active)",
            31 | 32 | 34 => "DLSS Frame Generation plugin missing or failed to load",
            _ => "DLSS Frame Generation plugin unavailable or unsupported",
        };
        tracing::warn!(code = dlssg_res, reason, "NVIDIA DLSS-G unsupported on this system");
        set_fg_status(reason);
    }

    if !dlss_supported && !dlssg_supported {
        tracing::warn!(dlss_res, dlssg_res, "Streamline initialized, but neither DLSS nor DLSS-G is supported on this adapter");
        return None;
    }

    // Bind native D3D12 device to Streamline before fetching feature functions.
    let dev_res = unsafe { set_d3d_device(device.as_raw()) };
    if dev_res != ffi::RESULT_OK {
        tracing::warn!(dev_res, "Streamline slSetD3DDevice failed");
        set_fg_status(format!("Streamline slSetD3DDevice failed (code {dev_res})"));
        return None;
    }

    // Resolve feature-specific functions from loaded plugins.
    let (
        dlss_set_options,
        dlss_get_state,
        dlssg_set_options,
        dlssg_get_state,
        reflex_set_options,
        reflex_sleep,
        pcl_set_marker,
    ) = unsafe {
        (
            dlss_supported
                .then(|| feature_fn::<ffi::SlDlssSetOptions>(get_feature_function, ffi::FEATURE_DLSS, b"slDLSSSetOptions\0"))
                .flatten(),
            dlss_supported
                .then(|| feature_fn::<ffi::SlDlssGetState>(get_feature_function, ffi::FEATURE_DLSS, b"slDLSSGetState\0"))
                .flatten(),
            dlssg_supported
                .then(|| feature_fn::<ffi::SlDlssGSetOptions>(get_feature_function, ffi::FEATURE_DLSS_G, b"slDLSSGSetOptions\0"))
                .flatten(),
            dlssg_supported
                .then(|| feature_fn::<ffi::SlDlssGGetState>(get_feature_function, ffi::FEATURE_DLSS_G, b"slDLSSGGetState\0"))
                .flatten(),
            dlssg_supported
                .then(|| feature_fn::<ffi::SlReflexSetOptions>(get_feature_function, ffi::FEATURE_REFLEX, b"slReflexSetOptions\0"))
                .flatten(),
            dlssg_supported
                .then(|| feature_fn::<ffi::SlReflexSleep>(get_feature_function, ffi::FEATURE_REFLEX, b"slReflexSleep\0"))
                .flatten(),
            dlssg_supported
                .then(|| feature_fn::<ffi::SlPclSetMarker>(get_feature_function, ffi::FEATURE_PCL, b"slPCLSetMarker\0"))
                .flatten(),
        )
    };

    let query_ver = |feature: u32| -> String {
        let Some(f) = get_feature_version else {
            return String::new();
        };
        let mut ver = ffi::FeatureVersion {
            base: ffi::BaseStructure::new(ffi::GUID_FEATURE_VERSION, 1),
            version_sl: ffi::Version::default(),
            version_ngx: ffi::Version::default(),
        };
        if unsafe { f(feature, &mut ver) } == ffi::RESULT_OK {
            if ver.version_ngx.major > 0 {
                format!("{}.{}.{}", ver.version_ngx.major, ver.version_ngx.minor, ver.version_ngx.build)
            } else if ver.version_sl.major > 0 {
                format!("{}.{}.{}", ver.version_sl.major, ver.version_sl.minor, ver.version_sl.build)
            } else {
                String::new()
            }
        } else {
            String::new()
        }
    };

    let dlss_version = if dlss_supported { query_ver(ffi::FEATURE_DLSS) } else { String::new() };
    let dlssg_version = if dlssg_supported { query_ver(ffi::FEATURE_DLSS_G) } else { String::new() };

    tracing::info!(
        dir = %dir.display(),
        dlss = dlss_supported,
        dlss_version,
        dlss_g = dlssg_supported,
        dlssg_version,
        reflex = reflex_set_options.is_some(),
        "NVIDIA Streamline ready"
    );

    Some(Api {
        _module: module as usize,
        _init: init,
        shutdown,
        is_supported,
        evaluate,
        set_tag_for_frame,
        set_tag,
        set_constants,
        get_feature_version,
        upgrade_interface,
        get_native_interface,
        get_feature_function,
        get_new_frame_token,
        set_d3d_device,
        dlss_set_options,
        dlss_get_state,
        dlssg_set_options,
        dlssg_get_state,
        reflex_set_options,
        reflex_sleep,
        pcl_set_marker,
        dlss_supported,
        dlssg_supported,
        dlss_version,
        dlssg_version,
    })
}

const IDENTITY_4X4: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// Builds a row-major perspective projection matrix (`cameraViewToClip`) and
/// its inverse (`clipToCameraView`) from FOV (radians), aspect ratio, near, far,
/// and depth inversion flag for Streamline's `sl::Constants`.
pub(crate) fn perspective_matrices(
    fov_y: f32,
    aspect: f32,
    near: f32,
    far: f32,
    depth_inverted: bool,
) -> ([[f32; 4]; 4], [[f32; 4]; 4]) {
    let fov = if fov_y.is_finite() && fov_y > 0.05 && fov_y < 3.0 { fov_y } else { std::f32::consts::FRAC_PI_3 };
    let asp = if aspect.is_finite() && aspect > 0.1 { aspect } else { 16.0 / 9.0 };
    let n = if near.is_finite() && near > 1e-4 { near } else { 0.1 };
    let f = if far.is_finite() && far > n + 1e-3 { far } else { 10_000.0 };

    let fy = 1.0 / (0.5 * fov).tan();
    let fx = fy / asp;
    let (a, b) = if depth_inverted {
        // Reversed-Z left-handed: z_ndc = (n / (f - n)) * (-1 + f/z) -> [1 at near, 0 at far]
        let inv = 1.0 / (f - n);
        (-n * inv, f * n * inv)
    } else {
        let inv = 1.0 / (f - n);
        (f * inv, -f * n * inv)
    };
    let proj = [
        [fx, 0.0, 0.0, 0.0],
        [0.0, fy, 0.0, 0.0],
        [0.0, 0.0, a, 1.0],
        [0.0, 0.0, b, 0.0],
    ];
    let inv_b = if b.abs() > 1e-9 { 1.0 / b } else { 1.0 };
    let inv_proj = [
        [1.0 / fx, 0.0, 0.0, 0.0],
        [0.0, 1.0 / fy, 0.0, 0.0],
        [0.0, 0.0, 0.0, inv_b],
        [0.0, 0.0, 1.0, -a * inv_b],
    ];
    (proj, inv_proj)
}

/// Converts FFX's pixel-space motion-vector scale to Streamline's UV-space
/// `[-1, 1]` scale.
pub(crate) fn streamline_mvec_scale(ffx_scale: [f32; 2], render_size: [u32; 2]) -> [f32; 2] {
    let rw = render_size[0].max(1) as f32;
    let rh = render_size[1].max(1) as f32;
    [ffx_scale[0] / rw, ffx_scale[1] / rh]
}

fn tag_resources(
    api: &Api,
    token: *const c_void,
    viewport: &ffi::ViewportHandle,
    tags: &[ffi::ResourceTag],
    cmd: *mut c_void,
) -> i32 {
    if tags.is_empty() {
        return ffi::RESULT_OK;
    }
    // SAFETY: live Streamline token, viewport, tag array, and command list.
    unsafe {
        if let Some(f) = api.set_tag_for_frame {
            f(token, viewport, tags.as_ptr(), tags.len() as u32, cmd)
        } else if let Some(f) = api.set_tag {
            f(viewport, tags.as_ptr(), tags.len() as u32, cmd)
        } else {
            -1
        }
    }
}

/// Evaluates NVIDIA DLSS Super Resolution on the title's command list and caches
/// the frame token + buffer metadata for DLSS Frame Generation at `Present`.
pub fn evaluate_dlss(list: &crate::external::Recording<'_>, inputs: &DlssDispatch) -> bool {
    let Some(api) = API.get().and_then(Option::as_ref) else {
        return false;
    };
    let Some(set_opts) = api.dlss_set_options else {
        return false;
    };
    if !api.dlss_supported || inputs.color_in.resource.is_null() || inputs.color_out.resource.is_null() {
        return false;
    }

    let frame_idx = FRAME_COUNTER.fetch_add(1, Relaxed);
    let mut token: *mut c_void = null_mut();
    // SAFETY: Streamline returns an owned frame token valid for this frame.
    let tok_res = unsafe { (api.get_new_frame_token)(&mut token, &frame_idx) };
    if tok_res != ffi::RESULT_OK || token.is_null() {
        once!(warn, tok_res, "Streamline: slGetNewFrameToken failed");
        return false;
    }

    let viewport = ffi::ViewportHandle::new(0);
    let depth_inverted = (inputs.ffx_flags & (1 << 3)) != 0;
    let display_res_mv = (inputs.ffx_flags & (1 << 1)) != 0;
    let jitter_cancelled = (inputs.ffx_flags & (1 << 2)) != 0;
    let hdr = (inputs.ffx_flags & (1 << 0)) != 0;
    let auto_exposure = (inputs.ffx_flags & (1 << 5)) != 0 || inputs.exposure.resource.is_null();

    let aspect = inputs.render_size[0].max(1) as f32 / inputs.render_size[1].max(1) as f32;
    // The title names the far plane first on reversed-Z (near 10000, far 0.15).
    // Streamline / DLSS-G require `cameraNear < cameraFar` in order.
    let (near, far) = if inputs.near.is_finite() && inputs.far.is_finite() && inputs.near > 0.0 && inputs.far > 0.0 {
        if inputs.near > inputs.far {
            (inputs.far, inputs.near)
        } else {
            (inputs.near, inputs.far)
        }
    } else {
        (
            if inputs.near.is_finite() && inputs.near > 0.0 { inputs.near } else { 0.1 },
            if inputs.far.is_finite() && inputs.far > 0.1 { inputs.far } else { 10_000.0 },
        )
    };
    let (view_to_clip, clip_to_view) =
        perspective_matrices(inputs.fov, aspect, near, far, depth_inverted);

    let constants = ffi::Constants {
        base: ffi::BaseStructure::new(ffi::GUID_CONSTANTS, 2),
        camera_view_to_clip: view_to_clip,
        clip_to_camera_view: clip_to_view,
        clip_to_lens_clip: IDENTITY_4X4,
        clip_to_prev_clip: IDENTITY_4X4,
        prev_clip_to_clip: IDENTITY_4X4,
        jitter_offset: inputs.jitter,
        mvec_scale: streamline_mvec_scale(inputs.motion_scale, inputs.render_size),
        camera_pinhole_offset: [0.0, 0.0],
        camera_pos: [0.0, 0.0, 0.0],
        camera_up: [0.0, 1.0, 0.0],
        camera_right: [1.0, 0.0, 0.0],
        camera_fwd: [0.0, 0.0, 1.0],
        camera_near: near,
        camera_far: if far > near { far } else { near + 10_000.0 },
        camera_fov: if inputs.fov > 0.05 { inputs.fov } else { std::f32::consts::FRAC_PI_3 },
        camera_aspect_ratio: aspect,
        motion_vectors_invalid_value: ffi::INVALID_FLOAT,
        depth_inverted: if depth_inverted { ffi::BOOL_TRUE } else { ffi::BOOL_FALSE },
        camera_motion_included: ffi::BOOL_TRUE,
        motion_vectors_3d: ffi::BOOL_FALSE,
        reset: if inputs.reset { ffi::BOOL_TRUE } else { ffi::BOOL_FALSE },
        orthographic_projection: ffi::BOOL_FALSE,
        motion_vectors_dilated: if display_res_mv { ffi::BOOL_TRUE } else { ffi::BOOL_FALSE },
        motion_vectors_jittered: if jitter_cancelled { ffi::BOOL_FALSE } else { ffi::BOOL_TRUE },
        min_relative_linear_depth_object_separation: 40.0,
    };

    // SAFETY: live constants, token, and viewport handle.
    let const_res = unsafe { (api.set_constants)(&constants, token, &viewport) };
    if const_res != ffi::RESULT_OK {
        once!(warn, const_res, "Streamline: slSetConstants failed");
        return false;
    }

    let preset = parse_dlss_preset(std::env::var("VICTORY_DLSS_PRESET").ok().as_deref());
    let dlss_opts = ffi::DlssOptions {
        base: ffi::BaseStructure::new(ffi::GUID_DLSS_OPTIONS, 3),
        mode: dlss_mode_for(inputs.quality_mode),
        output_width: inputs.output_size[0],
        output_height: inputs.output_size[1],
        sharpness: inputs.sharpness.clamp(0.0, 1.0),
        pre_exposure: if inputs.pre_exposure.is_finite() && inputs.pre_exposure > 0.0 {
            inputs.pre_exposure
        } else {
            1.0
        },
        exposure_scale: 1.0,
        color_buffers_hdr: if hdr { ffi::BOOL_TRUE } else { ffi::BOOL_FALSE },
        indicator_invert_axis_x: ffi::BOOL_FALSE,
        indicator_invert_axis_y: ffi::BOOL_FALSE,
        dlaa_preset: preset,
        quality_preset: preset,
        balanced_preset: preset,
        performance_preset: preset,
        ultra_performance_preset: preset,
        ultra_quality_preset: preset,
        use_auto_exposure: if auto_exposure { ffi::BOOL_TRUE } else { ffi::BOOL_FALSE },
        alpha_upscaling_enabled: ffi::BOOL_FALSE,
    };

    {
        let mut st = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
        if st.last_dlss_opts != Some(dlss_opts) {
            let opt_res = unsafe { set_opts(&viewport, &dlss_opts) };
            if opt_res != ffi::RESULT_OK && opt_res != ffi::RESULT_WARN_OUT_OF_VRAM {
                once!(warn, opt_res, "Streamline: slDLSSSetOptions failed");
                return false;
            }
            st.last_dlss_opts = Some(dlss_opts);
        }
    }

    let render_ext = ffi::Extent {
        top: 0,
        left: 0,
        width: inputs.render_size[0],
        height: inputs.render_size[1],
    };
    let output_ext = ffi::Extent {
        top: 0,
        left: 0,
        width: inputs.output_size[0],
        height: inputs.output_size[1],
    };
    let mv_ext = if display_res_mv { output_ext } else { render_ext };

    // Keep depth & motion vectors valid until present whenever DLSS-G is available
    // so DLSS Frame Generation can consume them without an extra copy.
    let shared_life = if api.dlssg_supported {
        ffi::LIFECYCLE_VALID_UNTIL_PRESENT
    } else {
        ffi::LIFECYCLE_VALID_UNTIL_EVALUATE
    };

    let mut res_in = ffi::Resource::tex2d(inputs.color_in.resource, inputs.color_in.state.0 as u32);
    let mut res_out = ffi::Resource::tex2d(inputs.color_out.resource, inputs.color_out.state.0 as u32);
    let mut res_depth = ffi::Resource::tex2d(inputs.depth.resource, inputs.depth.state.0 as u32);
    let mut res_mv = ffi::Resource::tex2d(inputs.motion.resource, inputs.motion.state.0 as u32);
    let mut res_exp = ffi::Resource::tex2d(inputs.exposure.resource, inputs.exposure.state.0 as u32);
    let mut res_react = ffi::Resource::tex2d(inputs.reactive.resource, inputs.reactive.state.0 as u32);
    let mut res_trans = ffi::Resource::tex2d(inputs.transparency.resource, inputs.transparency.state.0 as u32);

    let mut tags = Vec::with_capacity(7);
    tags.push(ffi::ResourceTag::new(&raw mut res_in, ffi::BUFFER_SCALING_INPUT_COLOR, ffi::LIFECYCLE_VALID_UNTIL_EVALUATE, render_ext));
    tags.push(ffi::ResourceTag::new(&raw mut res_out, ffi::BUFFER_SCALING_OUTPUT_COLOR, ffi::LIFECYCLE_VALID_UNTIL_EVALUATE, output_ext));
    if !inputs.depth.resource.is_null() {
        tags.push(ffi::ResourceTag::new(&raw mut res_depth, ffi::BUFFER_DEPTH, shared_life, render_ext));
    }
    if !inputs.motion.resource.is_null() {
        tags.push(ffi::ResourceTag::new(&raw mut res_mv, ffi::BUFFER_MOTION_VECTORS, shared_life, mv_ext));
    }
    if !inputs.exposure.resource.is_null() && !auto_exposure {
        tags.push(ffi::ResourceTag::new(&raw mut res_exp, ffi::BUFFER_EXPOSURE, ffi::LIFECYCLE_VALID_UNTIL_EVALUATE, ffi::Extent::default()));
    }
    if !inputs.reactive.resource.is_null() {
        tags.push(ffi::ResourceTag::new(&raw mut res_react, ffi::BUFFER_REACTIVE_MASK_HINT, ffi::LIFECYCLE_VALID_UNTIL_EVALUATE, render_ext));
    }
    if !inputs.transparency.resource.is_null() {
        tags.push(ffi::ResourceTag::new(&raw mut res_trans, ffi::BUFFER_TRANSPARENCY_MASK_HINT, ffi::LIFECYCLE_VALID_UNTIL_EVALUATE, render_ext));
    }

    let cmd = list.commands().as_raw();
    let tag_res = tag_resources(api, token, &viewport, &tags, cmd);
    if tag_res != ffi::RESULT_OK {
        once!(warn, tag_res, "Streamline: slSetTagForFrame failed for DLSS");
        return false;
    }

    let eval_inputs: [*const ffi::BaseStructure; 1] = [&raw const viewport.base];
    // SAFETY: `evaluate` records DLSS compute dispatches onto `cmd`.
    let eval_res = unsafe { (api.evaluate)(ffi::FEATURE_DLSS, token, eval_inputs.as_ptr(), eval_inputs.len() as u32, cmd) };
    if eval_res != ffi::RESULT_OK && eval_res != ffi::RESULT_WARN_OUT_OF_VRAM {
        once!(warn, eval_res, "Streamline: slEvaluateFeature(DLSS) failed");
        return false;
    }

    // Record frame token & metadata for DLSS-G at Present.
    let mut st = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
    st.last_token = token as usize;
    st.last_frame_index = frame_idx;
    st.dispatched_this_frame = true;
    st.mvec_depth_size = inputs.render_size;
    st.mvec_format = inputs.motion.format.0 as u32;
    st.depth_format = inputs.depth.format.0 as u32;
    true
}

/// Queries estimated DLSS VRAM usage in bytes (0 if unavailable).
pub fn dlss_estimated_vram_bytes() -> u64 {
    let Some(api) = API.get().and_then(Option::as_ref) else {
        return 0;
    };
    let Some(get_state) = api.dlss_get_state else {
        return 0;
    };
    let viewport = ffi::ViewportHandle::new(0);
    let mut st = ffi::DlssState {
        base: ffi::BaseStructure::new(ffi::GUID_DLSS_STATE, 1),
        estimated_vram_usage_in_bytes: 0,
    };
    if unsafe { get_state(&viewport, &mut st) } == ffi::RESULT_OK {
        st.estimated_vram_usage_in_bytes
    } else {
        0
    }
}

/// Presenter-side handle for NVIDIA DLSS Frame Generation (DLSS-G + Reflex).
pub(crate) struct DlssSwap {
    ui: Option<(ID3D12Resource, (u32, u32), DXGI_FORMAT)>,
    hudless_full: Option<(ID3D12Resource, (u32, u32), DXGI_FORMAT)>,
    since: Instant,
    real: u32,
    generated_frames: u32,
    presented: u32,
    with_hudless: u32,
    rate: Option<crate::overlay::ui::Generation>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    back_buffers: u32,
    active_token: usize,
}

/// Upgrades a plain DXGI swap chain via `slUpgradeInterface` when DLSS SR is
/// active without DLSS Frame Generation so Streamline's `presentCommon()` runs
/// every frame (avoiding the `"presentCommon() was not observed"` error and
/// freeing retired internal resources on presents and resizes).
pub(crate) fn upgrade_swap_chain(swap_chain: IDXGISwapChain3) -> IDXGISwapChain3 {
    let Some(api) = API.get().and_then(Option::as_ref) else {
        return swap_chain;
    };
    if !api.dlss_supported {
        return swap_chain;
    }
    // SAFETY: `swap_chain` is live; on success `slUpgradeInterface` returns a
    // brand-new proxy COM pointer (refcount 1) holding its own reference to
    // `swap_chain`.
    unsafe {
        let mut raw: *mut c_void = swap_chain.as_raw();
        let res = (api.upgrade_interface)(&mut raw);
        if res == ffi::RESULT_OK && !raw.is_null() && raw != swap_chain.as_raw() {
            tracing::info!("Streamline: swap chain upgraded for DLSS presentCommon() tracking");
            return IDXGISwapChain3::from_raw(raw);
        }
        tracing::warn!(res, "Streamline: slUpgradeInterface(IDXGISwapChain3) failed; presents will stay unseen by Streamline");
        swap_chain
    }
}

fn set_reflex_mode(api: &Api, on: bool) {
    let Some(set_reflex) = api.reflex_set_options else {
        return;
    };
    let reflex_opts = ffi::ReflexOptions {
        base: ffi::BaseStructure::new(ffi::GUID_REFLEX_OPTIONS, 1),
        mode: if on { ffi::REFLEX_MODE_LOW_LATENCY } else { ffi::REFLEX_MODE_OFF },
        frame_limit_us: 0,
        use_markers_to_optimize: false,
        virtual_key: 0,
        id_thread: 0,
    };
    let r = unsafe { set_reflex(&reflex_opts) };
    if r != ffi::RESULT_OK {
        once!(warn, r, on, "Streamline: slReflexSetOptions failed");
    }
}

impl DlssSwap {
    /// Creates a Streamline-upgraded swap chain for NVIDIA DLSS Frame Generation.
    pub(crate) fn create(
        factory: &IDXGIFactory2,
        hwnd: HWND,
        desc: &DXGI_SWAP_CHAIN_DESC1,
        queue: &ID3D12CommandQueue,
    ) -> Option<(Self, IDXGISwapChain3)> {
        if !fg_requested() {
            return None;
        }
        let api = API.get().and_then(Option::as_ref)?;
        if !api.dlssg_supported || api.dlssg_set_options.is_none() {
            return None;
        }

        // Use Streamline's proxy queue created in `init_for_device` (whose
        // parent `proxy_device` stays alive in `PROXIES`).
        let proxy_queue = PROXIES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queue
            .clone()
            .unwrap_or_else(|| queue.clone());

        // Per Streamline Manual Hooking guide (section 4.1): upgrade DXGI factory
        // so `CreateSwapChainForHwnd` returns Streamline's DLSS-G proxy swap chain.
        let swap_chain: IDXGISwapChain3 = unsafe {
            let mut raw: *mut c_void = factory.as_raw();
            let res = (api.upgrade_interface)(&mut raw);
            if res != ffi::RESULT_OK || raw.is_null() || raw == factory.as_raw() {
                tracing::warn!(res, "Streamline: slUpgradeInterface(IDXGIFactory2) failed; disabling DLSS Frame Generation");
                set_fg_status(format!("Streamline factory upgrade failed (code {res})"));
                return None;
            }
            let proxy_factory = IDXGIFactory2::from_raw(raw);
            let sc = match proxy_factory
                .CreateSwapChainForHwnd(&proxy_queue, hwnd, desc, None, None)
                .and_then(|s| s.cast::<IDXGISwapChain3>())
            {
                Ok(sc) => sc,
                Err(e) => {
                    tracing::warn!(error = %e, "Streamline: proxy CreateSwapChainForHwnd failed");
                    set_fg_status(format!("DLSS-G swap chain creation failed: {e}"));
                    return None;
                }
            };
            PROXIES.lock().unwrap_or_else(|e| e.into_inner()).factory = Some(proxy_factory);
            sc
        };

        // Enable NVIDIA Reflex (mandatory while DLSS-G is active).
        let want_reflex = crate::live::FRAMEGEN.get();
        if want_reflex {
            set_reflex_mode(api, true);
            RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).reflex_enabled = true;
        }

        // Query max supported multi-frame generation count (1 = 2x, 2 = 3x, 3 = 4x),
        // passing swap chain dimensions & back buffer count so the driver answers accurately.
        let mut max_gen = 1u32;
        if let Some(get_state) = api.dlssg_get_state {
            let viewport = ffi::ViewportHandle::new(0);
            let probe_opts = ffi::DlssGOptions {
                base: ffi::BaseStructure::new(ffi::GUID_DLSSG_OPTIONS, 4),
                mode: ffi::DLSSG_MODE_ON,
                num_frames_to_generate: fg_multiplier().saturating_sub(1).max(1),
                flags: ffi::DLSSG_FLAG_RETAIN_RESOURCES_WHEN_OFF,
                dynamic_res_width: 0,
                dynamic_res_height: 0,
                num_back_buffers: desc.BufferCount,
                mvec_depth_width: 0,
                mvec_depth_height: 0,
                color_width: desc.Width,
                color_height: desc.Height,
                color_buffer_format: desc.Format.0 as u32,
                mvec_buffer_format: 0,
                depth_buffer_format: 0,
                hudless_buffer_format: 0,
                ui_buffer_format: 0,
                on_error_callback: null(),
                b_reserved15: ffi::BOOL_INVALID,
                queue_parallelism_mode: 0,
                enable_user_interface_recomposition: ffi::BOOL_FALSE,
                dynamic_target_frame_rate: 0.0,
            };
            let mut st = ffi::DlssGState {
                base: ffi::BaseStructure::new(ffi::GUID_DLSSG_STATE, 3),
                estimated_vram_usage_in_bytes: 0,
                status: 0,
                min_width_or_height: 0,
                num_frames_actually_presented: 0,
                num_frames_to_generate_max: 1,
                b_reserved4: 0,
                b_is_vsync_support_available: 0,
                inputs_processing_completion_fence: null_mut(),
                last_present_inputs_processing_completion_fence_value: 0,
                b_is_dynamic_mfg_supported: 0,
            };
            if unsafe { get_state(&viewport, &mut st, &probe_opts) } == ffi::RESULT_OK
                && st.num_frames_to_generate_max > 0
            {
                max_gen = st.num_frames_to_generate_max;
            }
        }
        RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).dlssg_max_gen = max_gen;

        let mult = fg_multiplier().min(max_gen + 1);
        tracing::info!(
            width = desc.Width,
            height = desc.Height,
            format = desc.Format.0,
            multiplier = mult,
            max_multiplier = max_gen + 1,
            "NVIDIA DLSS Frame Generation swap chain active (toggles live in F1 menu)"
        );
        set_fg_status(format!("NVIDIA DLSS Frame Generation ({mult}x + Reflex)"));

        Some((
            Self {
                ui: None,
                hudless_full: None,
                since: Instant::now(),
                real: 0,
                generated_frames: 0,
                presented: 0,
                with_hudless: 0,
                rate: None,
                width: desc.Width,
                height: desc.Height,
                format: desc.Format,
                back_buffers: desc.BufferCount,
                active_token: 0,
            },
            swap_chain,
        ))
    }

    pub(crate) fn resizing(&mut self) {
        self.set_dlssg_off();
        self.ui = None;
        self.hudless_full = None;
    }

    pub(crate) fn resized(&mut self, size: (u32, u32), format: DXGI_FORMAT) {
        self.width = size.0;
        self.height = size.1;
        self.format = format;
    }

    fn set_dlssg_off(&self) {
        let Some(api) = API.get().and_then(Option::as_ref) else { return };
        let Some(set_opts) = api.dlssg_set_options else { return };
        let viewport = ffi::ViewportHandle::new(0);
        let opts = ffi::DlssGOptions {
            base: ffi::BaseStructure::new(ffi::GUID_DLSSG_OPTIONS, 4),
            mode: ffi::DLSSG_MODE_OFF,
            num_frames_to_generate: 1,
            flags: ffi::DLSSG_FLAG_RETAIN_RESOURCES_WHEN_OFF,
            dynamic_res_width: 0,
            dynamic_res_height: 0,
            num_back_buffers: self.back_buffers,
            mvec_depth_width: 0,
            mvec_depth_height: 0,
            color_width: self.width,
            color_height: self.height,
            color_buffer_format: self.format.0 as u32,
            mvec_buffer_format: 0,
            depth_buffer_format: 0,
            hudless_buffer_format: 0,
            ui_buffer_format: 0,
            on_error_callback: null(),
            b_reserved15: ffi::BOOL_INVALID,
            queue_parallelism_mode: 0,
            enable_user_interface_recomposition: ffi::BOOL_FALSE,
            dynamic_target_frame_rate: 0.0,
        };
        let _ = unsafe { set_opts(&viewport, &opts) };
        let mut st = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
        st.dlssg_active = false;
        st.dlssg_applied_gen = 0;
    }

    /// Configures DLSS-G and tags optional HUD-less + overlay UI buffers before `Present`.
    /// Returns `true` if DLSS-G is actively generating interpolated frames for this present.
    pub(crate) fn before_present(
        &mut self,
        _cmd: &ID3D12GraphicsCommandList,
        rect: (u32, u32, u32, u32),
        hudless: Option<&ID3D12Resource>,
        ui_tex: Option<&ID3D12Resource>,
    ) -> bool {
        let Some(api) = API.get().and_then(Option::as_ref) else {
            return false;
        };
        let Some(set_opts) = api.dlssg_set_options else {
            return false;
        };

        let switched_on = crate::live::FRAMEGEN.get();
        let (token, dispatched, mv_size, mv_fmt, depth_fmt, max_gen, was_active, applied_gen, was_reflex) = {
            let mut st = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
            let dispatched = st.dispatched_this_frame;
            st.dispatched_this_frame = false;
            (
                st.last_token as *mut c_void,
                dispatched,
                st.mvec_depth_size,
                st.mvec_format,
                st.depth_format,
                st.dlssg_max_gen.max(1),
                st.dlssg_active,
                st.dlssg_applied_gen,
                st.reflex_enabled,
            )
        };

        // Ensure we have a valid Streamline frame token for Reflex/PCL markers even in menus.
        let token = if !token.is_null() {
            token
        } else {
            let idx = FRAME_COUNTER.fetch_add(1, Relaxed);
            let mut fresh: *mut c_void = null_mut();
            if unsafe { (api.get_new_frame_token)(&mut fresh, &idx) } == ffi::RESULT_OK {
                fresh
            } else {
                null_mut()
            }
        };
        self.active_token = token as usize;

        // Send all required PCL markers (SIMULATION, RENDER_SUBMIT, PRESENT_START).
        // Do NOT call `slReflexSleep` here on the presenting thread — it stalls
        // submission while the GPU sits idle.
        if !token.is_null()
            && let Some(marker) = api.pcl_set_marker
        {
            unsafe {
                let _ = marker(ffi::PCL_MARKER_SIMULATION_START, token);
                let _ = marker(ffi::PCL_MARKER_SIMULATION_END, token);
                let _ = marker(ffi::PCL_MARKER_RENDER_SUBMIT_START, token);
                let _ = marker(ffi::PCL_MARKER_RENDER_SUBMIT_END, token);
            }
        }

        // Keep Reflex active only when frame generation is toggled on.
        if switched_on != was_reflex {
            set_reflex_mode(api, switched_on);
            RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).reflex_enabled = switched_on;
        }

        let generate = switched_on && dispatched && !token.is_null();
        let viewport = ffi::ViewportHandle::new(0);
        let want_gen = if generate {
            fg_multiplier().saturating_sub(1).clamp(1, max_gen)
        } else {
            0
        };

        let mut tags = Vec::with_capacity(4);
        let mut res_hudless = hudless.map(|r| {
            ffi::Resource::tex2d(r.as_raw(), crate::framegen::Swap::OVERLAY_STATE.0 as u32)
        });
        let mut res_ui = ui_tex.map(|r| {
            ffi::Resource::tex2d(r.as_raw(), crate::framegen::Swap::OVERLAY_STATE.0 as u32)
        });
        let full_ext = ffi::Extent {
            top: 0,
            left: 0,
            width: self.width,
            height: self.height,
        };
        let sub_ext = ffi::Extent {
            top: rect.1,
            left: rect.0,
            width: rect.2,
            height: rect.3,
        };
        if generate {
            if let Some(ref mut r) = res_hudless {
                tags.push(ffi::ResourceTag::new(r, ffi::BUFFER_HUDLESS_COLOR, ffi::LIFECYCLE_VALID_UNTIL_PRESENT, full_ext));
            }
            if let Some(ref mut r) = res_ui {
                tags.push(ffi::ResourceTag::new(r, ffi::BUFFER_UI_COLOR_AND_ALPHA, ffi::LIFECYCLE_VALID_UNTIL_PRESENT, full_ext));
            }
            if sub_ext != full_ext {
                tags.push(ffi::ResourceTag::new(null_mut(), ffi::BUFFER_BACKBUFFER, ffi::LIFECYCLE_VALID_UNTIL_PRESENT, sub_ext));
            }
            // VALID_UNTIL_PRESENT tags are consumed at Present(), so pass null
            // for `cmd` to avoid recording barriers onto `copy` before backbuffer transition.
            let _ = tag_resources(api, token, &viewport, &tags, null_mut());
        } else if was_active && !token.is_null() {
            // Menus / loading screens: clear stale tags so Streamline does not
            // reference textures from earlier scenes.
            let clear_tags = [
                ffi::BUFFER_DEPTH,
                ffi::BUFFER_MOTION_VECTORS,
                ffi::BUFFER_HUDLESS_COLOR,
                ffi::BUFFER_UI_COLOR_AND_ALPHA,
            ]
            .map(|kind| ffi::ResourceTag::new(null_mut(), kind, ffi::LIFECYCLE_VALID_UNTIL_PRESENT, full_ext));
            let _ = tag_resources(api, token, &viewport, &clear_tags, null_mut());
        }

        // Only call `slDLSSGSetOptions` when the active state or multiplier changes
        // (re-issuing it every frame on a near-full 12 GB card can suppress generation
        // when `RESULT_WARN_OUT_OF_VRAM` is returned).
        let mut active = was_active;
        if generate != was_active || want_gen != applied_gen {
            let opts = ffi::DlssGOptions {
                base: ffi::BaseStructure::new(ffi::GUID_DLSSG_OPTIONS, 4),
                mode: if generate { ffi::DLSSG_MODE_ON } else { ffi::DLSSG_MODE_OFF },
                num_frames_to_generate: want_gen.max(1),
                flags: ffi::DLSSG_FLAG_RETAIN_RESOURCES_WHEN_OFF,
                dynamic_res_width: 0,
                dynamic_res_height: 0,
                num_back_buffers: self.back_buffers,
                mvec_depth_width: mv_size[0],
                mvec_depth_height: mv_size[1],
                color_width: self.width,
                color_height: self.height,
                color_buffer_format: self.format.0 as u32,
                mvec_buffer_format: mv_fmt,
                depth_buffer_format: depth_fmt,
                hudless_buffer_format: if hudless.is_some() { self.format.0 as u32 } else { 0 },
                ui_buffer_format: if ui_tex.is_some() { self.format.0 as u32 } else { 0 },
                on_error_callback: null(),
                b_reserved15: ffi::BOOL_INVALID,
                queue_parallelism_mode: 0,
                enable_user_interface_recomposition: ffi::BOOL_FALSE,
                dynamic_target_frame_rate: 0.0,
            };
            let res = unsafe { set_opts(&viewport, &opts) };
            let ok = res == ffi::RESULT_OK || res == ffi::RESULT_WARN_OUT_OF_VRAM;
            if res == ffi::RESULT_WARN_OUT_OF_VRAM {
                once!(warn, "NVIDIA DLSS-G enabled with VRAM past budget (code 39); frames may pace unevenly");
            } else if !ok {
                once!(warn, res, "Streamline: slDLSSGSetOptions failed");
            }
            if ok {
                active = generate;
                let mut st = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
                st.dlssg_active = active;
                st.dlssg_applied_gen = want_gen;
                tracing::info!(
                    on = active,
                    multiplier = if active { want_gen + 1 } else { 1 },
                    code = res,
                    "NVIDIA DLSS Frame Generation switched"
                );
            }
        }

        if !token.is_null()
            && let Some(marker) = api.pcl_set_marker
        {
            let _ = unsafe { marker(ffi::PCL_MARKER_PRESENT_START, token) };
        }

        if active && hudless.is_some() {
            self.with_hudless += 1;
        }
        active
    }

    /// Ensures the off-screen overlay UI texture exists so DLSS-G can composite
    /// the F1/F3 overlay without interpolating it.
    pub(crate) fn overlay_texture(
        &mut self,
        device: &ID3D12Device,
        size: (u32, u32),
        format: DXGI_FORMAT,
    ) -> Option<ID3D12Resource> {
        if let Some((t, s, f)) = &self.ui
            && *s == size
            && *f == format
        {
            return Some(t.clone());
        }
        self.ui = None;
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(size.0),
            Height: size.1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let mut tex: Option<ID3D12Resource> = None;
        let made = unsafe {
            device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                crate::framegen::Swap::OVERLAY_STATE,
                None,
                &mut tex,
            )
        };
        let tex = made.ok().and(tex)?;
        self.ui = Some((tex.clone(), size, format));
        Some(tex)
    }

    /// Copies the captured HUD-less texture into a backbuffer-sized texture kept
    /// in `Swap::OVERLAY_STATE` so DLSS-G can read it at `Present` without racing
    /// the next frame's `capture_hudless`. `base`: the base display plane
    /// and its state where the presenter composed two planes (Series S: the
    /// title's UI is on a plane of its own, so the base plane is the picture
    /// without it and no capture is ever taken), as for FidelityFX
    /// ([`crate::framegen::Swap::hudless`]).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hudless_buffer(
        &mut self,
        host: &crate::host::Host,
        copy: &crate::host::HostList,
        picture: (u32, u32),
        at: Option<(u32, u32)>,
        buffer: (u32, u32),
        format: DXGI_FORMAT,
        base: Option<(&ID3D12Resource, D3D12_RESOURCE_STATES)>,
    ) -> Option<ID3D12Resource> {
        let fits = |size: (u32, u32), of: DXGI_FORMAT| {
            size == picture && (at.is_some() || picture == buffer) && of == format
        };
        let base = base.filter(|(t, _)| {
            // SAFETY: a plain query of a live texture.
            let d = unsafe { t.GetDesc() };
            let fit = fits((d.Width as u32, d.Height), d.Format);
            if !fit {
                once!(info, size = ?(d.Width, d.Height), plane_format = d.Format.0, buffer_format = format.0, ?picture, "DLSS frame generation: the base display plane does not fit as the HUD-less picture");
            }
            fit && crate::framegen::hudless_on()
        });
        let (src, from_state) = match base {
            Some((t, state)) => {
                once!(info, ?picture, "DLSS frame generation: the HUD-less picture is the base display plane (the UI is on the overlay plane)");
                (t.clone(), state)
            }
            None => {
                let (src, src_size, src_fmt) = crate::framegen::take_hudless_resource()?;
                if !fits(src_size, src_fmt) {
                    return None;
                }
                (src, D3D12_RESOURCE_STATE_COMMON)
            }
        };
        let read_state = crate::framegen::Swap::OVERLAY_STATE;
        if !self.hudless_full.as_ref().is_some_and(|(_, s, f)| *s == buffer && *f == format) {
            self.hudless_full = None;
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(buffer.0),
                Height: buffer.1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            let mut dst: Option<ID3D12Resource> = None;
            if unsafe {
                host.device.CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    read_state,
                    None,
                    &mut dst,
                )
            }
            .is_ok()
                && let Some(dst) = dst
            {
                self.hudless_full = Some((dst, buffer, format));
            }
        }
        let dst = self.hudless_full.as_ref()?.0.clone();
        copy.keep(&src);
        copy.keep(&dst);
        let l = &copy.list;
        // SAFETY: `copy` is an open list; `src` is in `from_state` (the capture
        // is kept in COMMON between frames) and `dst` is kept in `read_state`.
        unsafe {
            if from_state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                l.ResourceBarrier(&[crate::host::transition(
                    &src,
                    from_state,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
            }
            match at {
                Some((dx, dy)) => {
                    l.ResourceBarrier(&[crate::host::transition(
                        &dst,
                        read_state,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                    )]);
                    l.ClearRenderTargetView(
                        host.rtv(Some(&dst), None),
                        &[0.0, 0.0, 0.0, 1.0],
                        None,
                    );
                    l.ResourceBarrier(&[crate::host::transition(
                        &dst,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )]);
                    let d = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&dst),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    let s = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&src),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    l.CopyTextureRegion(&d, dx, dy, 0, &s, None);
                }
                None => {
                    l.ResourceBarrier(&[crate::host::transition(
                        &dst,
                        read_state,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )]);
                    l.CopyResource(&dst, &src);
                }
            }
            l.ResourceBarrier(&[crate::host::transition(&dst, D3D12_RESOURCE_STATE_COPY_DEST, read_state)]);
            if from_state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                l.ResourceBarrier(&[crate::host::transition(
                    &src,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    from_state,
                )]);
            }
        }
        Some(dst)
    }

    pub(crate) fn after_present(&mut self, generated: bool) {
        let Some(api) = API.get().and_then(Option::as_ref) else { return };
        if self.active_token != 0
            && let Some(marker) = api.pcl_set_marker
        {
            let _ = unsafe { marker(ffi::PCL_MARKER_PRESENT_END, self.active_token as *const c_void) };
        }
        let mut presented_now = 1u32;
        if let Some(get_state) = api.dlssg_get_state {
            let viewport = ffi::ViewportHandle::new(0);
            let mut st = ffi::DlssGState {
                base: ffi::BaseStructure::new(ffi::GUID_DLSSG_STATE, 3),
                estimated_vram_usage_in_bytes: 0,
                status: 0,
                min_width_or_height: 0,
                num_frames_actually_presented: 0,
                num_frames_to_generate_max: 1,
                b_reserved4: 0,
                b_is_vsync_support_available: 0,
                inputs_processing_completion_fence: null_mut(),
                last_present_inputs_processing_completion_fence_value: 0,
                b_is_dynamic_mfg_supported: 0,
            };
            if unsafe { get_state(&viewport, &mut st, null()) } == ffi::RESULT_OK {
                if st.num_frames_actually_presented > 0 {
                    presented_now = st.num_frames_actually_presented;
                }
                LAST_FG_STATUS.store(st.status, Relaxed);
                if generated && st.status != ffi::DLSSG_STATUS_OK {
                    let mut rt = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
                    if !rt.logged_dlssg_error {
                        rt.logged_dlssg_error = true;
                        tracing::warn!(status = format_args!("{:#x}", st.status), "NVIDIA DLSS-G reported non-OK runtime status");
                    }
                }
            }
        }
        self.real += 1;
        if generated {
            self.generated_frames += 1;
        }
        self.presented += if generated { presented_now.max(1) } else { 1 };
        let elapsed = self.since.elapsed().as_secs_f64();
        if elapsed >= 0.5 && self.real > 0 {
            let real_fps = f64::from(self.real) / elapsed;
            let shown_fps = f64::from(self.presented) / elapsed;
            let share = f64::from(self.generated_frames) / f64::from(self.real);
            let hudless = if self.generated_frames > 0 {
                f64::from(self.with_hudless) / f64::from(self.generated_frames)
            } else {
                0.0
            };
            self.rate = Some(crate::overlay::ui::Generation {
                presented_fps: shown_fps,
                real_fps,
                measured: true,
                share,
                hudless,
            });
            self.since = Instant::now();
            self.real = 0;
            self.generated_frames = 0;
            self.presented = 0;
            self.with_hudless = 0;
        }
    }

    pub(crate) fn rate(&self) -> Option<crate::overlay::ui::Generation> {
        self.rate
    }
}

/// Shuts down NVIDIA Streamline cleanly if initialized.
pub fn shutdown() {
    {
        let mut proxies = PROXIES.lock().unwrap_or_else(|e| e.into_inner());
        proxies.factory = None;
        proxies.queue = None;
        proxies.device = None;
    }
    if INITIALIZED.swap(false, Relaxed)
        && let Some(api) = API.get().and_then(Option::as_ref)
    {
        let _ = unsafe { (api.shutdown)() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_quality_modes_multipliers_and_presets() {
        assert_eq!(dlss_mode_for(0), ffi::DLSS_MODE_DLAA);
        assert_eq!(dlss_mode_for(1), ffi::DLSS_MODE_MAX_QUALITY);
        assert_eq!(dlss_mode_for(2), ffi::DLSS_MODE_BALANCED);
        assert_eq!(dlss_mode_for(3), ffi::DLSS_MODE_MAX_PERFORMANCE);
        assert_eq!(dlss_mode_for(4), ffi::DLSS_MODE_ULTRA_PERFORMANCE);
        assert_eq!(parse_fg_multiplier(None), 2);
        assert_eq!(parse_fg_multiplier(Some("2")), 2);
        assert_eq!(parse_fg_multiplier(Some("3x")), 3);
        assert_eq!(parse_fg_multiplier(Some("4")), 4);
        assert_eq!(parse_dlss_preset(None), ffi::DLSS_PRESET_DEFAULT);
        assert_eq!(parse_dlss_preset(Some("K")), ffi::DLSS_PRESET_K);
        assert_eq!(parse_dlss_preset(Some("m")), ffi::DLSS_PRESET_M);
    }

    #[test]
    fn converts_motion_vector_scale_and_perspective_matrix() {
        let mv = streamline_mvec_scale([-2560.0, 1440.0], [2560, 1440]);
        assert!((mv[0] - (-1.0)).abs() < 1e-6);
        assert!((mv[1] - 1.0).abs() < 1e-6);

        // Verify proj * inv_proj == I for both inverted and standard depth.
        for inv_depth in [true, false] {
            let (p, ip) = perspective_matrices(1.2, 16.0 / 9.0, 0.1, 1000.0, inv_depth);
            for r in 0..4 {
                for c in 0..4 {
                    let mut sum = 0.0f32;
                    for k in 0..4 {
                        sum += p[r][k] * ip[k][c];
                    }
                    let want = if r == c { 1.0 } else { 0.0 };
                    assert!((sum - want).abs() < 1e-4, "inv_depth={inv_depth} ({r},{c}) got {sum}");
                }
            }
        }
    }

    #[test]
    #[ignore = "requires an NVIDIA RTX 40/50 GPU and bin/streamline DLLs"]
    fn smoke_test_dlssg_swap_chain_on_rtx_hardware() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WS_OVERLAPPEDWINDOW,
        };
        // Find an NVIDIA adapter via DXGI.
        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }.unwrap();
        let mut nv_adapter = None;
        for i in 0..16 {
            let Ok(a) = (unsafe { factory.EnumAdapters1(i) }) else { break };
            let desc = unsafe { a.GetDesc1() }.unwrap();
            if desc.VendorId == 0x10de {
                nv_adapter = Some(a);
                break;
            }
        }
        let adapter = nv_adapter.expect("no NVIDIA GPU found for hardware DLSS-G test");
        let mut device: Option<ID3D12Device> = None;
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }.unwrap();
        let device = device.unwrap();

        // Point Streamline at bin/streamline if not already set.
        let sl_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("bin")
            .join("streamline");
        configure_dir(Some(&sl_dir));
        // SAFETY: single-threaded ignored test.
        unsafe {
            std::env::set_var("VICTORY_DLSS", "1");
            std::env::set_var("VICTORY_DLSS_FRAMEGEN", "1");
        }

        let queue = init_for_device(&device).expect("init_for_device should create DLSS-G queue");
        assert!(dlss_ready(), "DLSS SR must be ready");
        assert!(fg_ready(), "DLSS-G must be ready on RTX 40/50");

        let factory2: IDXGIFactory2 = factory.cast().unwrap();
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                windows::core::PCWSTR(class.as_ptr()),
                windows::core::PCWSTR(class.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                1280,
                720,
                None,
                None,
                None,
                None,
            )
        }
        .unwrap();
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: 1280,
            Height: 720,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let (mut dlss_fg, swap_chain) = DlssSwap::create(&factory2, hwnd, &desc, &queue)
            .expect("DlssSwap::create must succeed without crashing");
        for _ in 0..3 {
            let _idx = unsafe { swap_chain.GetCurrentBackBufferIndex() };
            let status = unsafe { swap_chain.Present(0, DXGI_PRESENT(0)) };
            assert!(status.is_ok(), "Present failed: {status:?}");
            dlss_fg.after_present(false);
        }
        dlss_fg.resizing();
        drop(dlss_fg);
        drop(swap_chain);
        drop(queue);
        let _ = unsafe { DestroyWindow(hwnd) };
        shutdown();
    }
}