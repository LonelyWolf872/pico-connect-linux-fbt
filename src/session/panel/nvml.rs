//! Optional NVML telemetry sampled off the video path.
use std::{
    collections::HashMap,
    ffi::{CString, c_char, c_void},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};

type Device = *mut c_void;
type QueryU32 = unsafe extern "C" fn(Device, *mut u32) -> i32;
#[repr(C)]
#[derive(Default)]
struct Utilization {
    gpu: u32,
    memory: u32,
}
#[repr(C)]
#[derive(Default)]
struct Memory {
    total: u64,
    free: u64,
    used: u64,
}

struct Api {
    handle_by_uuid: unsafe extern "C" fn(*const c_char, *mut Device) -> i32,
    device_count: Option<unsafe extern "C" fn(*mut u32) -> i32>,
    handle_by_index: Option<unsafe extern "C" fn(u32, *mut Device) -> i32>,
    device_uuid: Option<unsafe extern "C" fn(Device, *mut c_char, u32) -> i32>,
    utilization: Option<unsafe extern "C" fn(Device, *mut Utilization) -> i32>,
    encoder: Option<unsafe extern "C" fn(Device, *mut u32, *mut u32) -> i32>,
    temperature: Option<unsafe extern "C" fn(Device, u32, *mut u32) -> i32>,
    power: Option<QueryU32>,
    memory: Option<unsafe extern "C" fn(Device, *mut Memory) -> i32>,
    name: Option<unsafe extern "C" fn(Device, *mut c_char, u32) -> i32>,
}

impl Api {
    fn get() -> Option<&'static Self> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| {
            // Keep the successfully initialized driver library resident for the
            // process lifetime. All device monitors share this one NVML init.
            unsafe {
                let lib = libc::dlopen(
                    c"libnvidia-ml.so.1".as_ptr(),
                    libc::RTLD_NOW | libc::RTLD_LOCAL,
                );
                if lib.is_null() {
                    return None;
                }
                macro_rules! symbol {
                    ($name:expr, $ty:ty) => {{
                        let ptr = libc::dlsym(lib, $name.as_ptr());
                        if ptr.is_null() {
                            None
                        } else {
                            Some(std::mem::transmute::<*mut c_void, $ty>(ptr))
                        }
                    }};
                }
                let init = symbol!(c"nvmlInit_v2", unsafe extern "C" fn() -> i32);
                let handle_by_uuid = symbol!(
                    c"nvmlDeviceGetHandleByUUID",
                    unsafe extern "C" fn(*const c_char, *mut Device) -> i32
                );
                let (Some(init), Some(handle_by_uuid)) = (init, handle_by_uuid) else {
                    libc::dlclose(lib);
                    return None;
                };
                if init() != 0 {
                    libc::dlclose(lib);
                    return None;
                }
                Some(Self {
                    handle_by_uuid,
                    device_count: symbol!(
                        c"nvmlDeviceGetCount_v2",
                        unsafe extern "C" fn(*mut u32) -> i32
                    ),
                    handle_by_index: symbol!(
                        c"nvmlDeviceGetHandleByIndex_v2",
                        unsafe extern "C" fn(u32, *mut Device) -> i32
                    ),
                    device_uuid: symbol!(
                        c"nvmlDeviceGetUUID",
                        unsafe extern "C" fn(Device, *mut c_char, u32) -> i32
                    ),
                    utilization: symbol!(
                        c"nvmlDeviceGetUtilizationRates",
                        unsafe extern "C" fn(Device, *mut Utilization) -> i32
                    ),
                    encoder: symbol!(
                        c"nvmlDeviceGetEncoderUtilization",
                        unsafe extern "C" fn(Device, *mut u32, *mut u32) -> i32
                    ),
                    temperature: symbol!(
                        c"nvmlDeviceGetTemperature",
                        unsafe extern "C" fn(Device, u32, *mut u32) -> i32
                    ),
                    power: symbol!(c"nvmlDeviceGetPowerUsage", QueryU32),
                    memory: symbol!(
                        c"nvmlDeviceGetMemoryInfo",
                        unsafe extern "C" fn(Device, *mut Memory) -> i32
                    ),
                    name: symbol!(
                        c"nvmlDeviceGetName",
                        unsafe extern "C" fn(Device, *mut c_char, u32) -> i32
                    ),
                })
            }
        })
        .as_ref()
    }

    fn sample(&self, device: Device, name: &str) -> GpuSample {
        let mut s = GpuSample {
            sampled_at: Instant::now(),
            name: name.to_owned(),
            gpu_percent: None,
            memory_controller_percent: None,
            encoder_percent: None,
            temperature_c: None,
            power_mw: None,
            vram_percent: None,
        };
        unsafe {
            if let Some(f) = self.utilization {
                let mut u = Utilization::default();
                if f(device, &mut u) == 0 {
                    s.gpu_percent = valid_percent(u.gpu);
                    s.memory_controller_percent = valid_percent(u.memory);
                }
            }
            if let Some(f) = self.encoder {
                let (mut usage, mut period) = (0, 0);
                if f(device, &mut usage, &mut period) == 0 {
                    s.encoder_percent = valid_percent(usage);
                }
            }
            if let Some(f) = self.temperature {
                let mut t = 0;
                if f(device, 0, &mut t) == 0 && t <= 150 {
                    s.temperature_c = Some(t);
                }
            }
            if let Some(f) = self.power {
                let mut p = 0;
                if f(device, &mut p) == 0 {
                    s.power_mw = Some(p);
                }
            }
            if let Some(f) = self.memory {
                let mut m = Memory::default();
                if f(device, &mut m) == 0 && m.total > 0 && m.used <= m.total {
                    s.vram_percent =
                        Some(((u128::from(m.used) * 100) / u128::from(m.total)) as u32);
                }
            }
        }
        s.sampled_at = Instant::now();
        s
    }
}

fn valid_percent(v: u32) -> Option<u32> {
    (v <= 100).then_some(v)
}

pub(crate) fn nvml_uuid(uuid: [u8; 16]) -> String {
    let mut result = String::from("GPU-");
    for (i, b) in uuid.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            result.push('-');
        }
        use std::fmt::Write;
        let _ = write!(result, "{b:02x}");
    }
    result
}

pub(crate) fn parse_nvml_uuid(raw: &str) -> Option<[u8; 16]> {
    if !raw.is_ascii() || raw.len() != 40 {
        return None;
    }
    let hex: String = raw
        .strip_prefix("GPU-")?
        .chars()
        .filter(|&c| c != '-')
        .collect();
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    (out != [0; 16] && nvml_uuid(out).eq_ignore_ascii_case(raw)).then_some(out)
}

#[derive(Debug, Clone)]
pub struct GpuSample {
    pub sampled_at: Instant,
    pub name: String,
    pub gpu_percent: Option<u32>,
    pub memory_controller_percent: Option<u32>,
    pub encoder_percent: Option<u32>,
    pub temperature_c: Option<u32>,
    pub power_mw: Option<u32>,
    pub vram_percent: Option<u32>,
}

impl GpuSample {
    fn fresh(&self) -> bool {
        self.sampled_at.elapsed() < Duration::from_secs(3)
    }
}
pub(crate) struct Monitor {
    latest: Mutex<Option<GpuSample>>,
}
type Registry = HashMap<[u8; 16], Weak<Monitor>>;
fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

impl Monitor {
    pub(crate) fn for_gpu(uuid: [u8; 16]) -> Option<Arc<Self>> {
        if std::env::var_os("PICO_DESKTOP_NVML").is_some_and(|v| v == "0") {
            return None;
        }
        let mut devices = registry().lock().ok()?;
        devices.retain(|_, monitor| monitor.strong_count() > 0);
        if let Some(existing) = devices.get(&uuid).and_then(Weak::upgrade) {
            return Some(existing);
        }
        let monitor = Arc::new(Self {
            latest: Mutex::new(None),
        });
        let weak = Arc::downgrade(&monitor);
        std::thread::Builder::new()
            .name("pico-nvml".into())
            .spawn(move || {
                // All NVML initialization and calls happen here, outside media threads.
                let Some(api) = Api::get() else {
                    return;
                };
                let Ok(uuid) = CString::new(nvml_uuid(uuid)) else {
                    return;
                };
                let mut device: Device = std::ptr::null_mut();
                if unsafe { (api.handle_by_uuid)(uuid.as_ptr(), &mut device) } != 0
                    || device.is_null()
                {
                    return;
                }
                let mut buf = [0u8; 128];
                let name = if api.name.is_some_and(
                    |f| unsafe { f(device, buf.as_mut_ptr().cast(), buf.len() as u32) } == 0,
                ) {
                    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                    String::from_utf8_lossy(&buf[..len]).into_owned()
                } else {
                    String::new()
                };
                loop {
                    let Some(monitor) = weak.upgrade() else {
                        break;
                    };
                    let sample = api.sample(device, &name);
                    if let Ok(mut slot) = monitor.latest.lock() {
                        *slot = Some(sample);
                    }
                    drop(monitor);
                    std::thread::sleep(Duration::from_secs(1));
                }
            })
            .ok()?;
        devices.insert(uuid, Arc::downgrade(&monitor));
        Some(monitor)
    }

    /// Start or reuse a monitor when the host has exactly one NVIDIA GPU.
    /// Used by VR streaming (which encodes inside SteamVR rather than a local
    /// native desktop worker) without guessing on multi-NVIDIA systems.
    pub(crate) fn for_sole_nvidia_gpu() -> Option<Arc<Self>> {
        if std::env::var_os("PICO_DESKTOP_NVML").is_some_and(|v| v == "0") {
            return None;
        }
        let api = Api::get()?;
        let (count_fn, by_index_fn, uuid_fn) =
            (api.device_count?, api.handle_by_index?, api.device_uuid?);
        let mut count = 0u32;
        if unsafe { count_fn(&mut count) } != 0 || count != 1 {
            return None;
        }
        let mut device: Device = std::ptr::null_mut();
        if unsafe { by_index_fn(0, &mut device) } != 0 || device.is_null() {
            return None;
        }
        let mut buf = [0u8; 96];
        if unsafe { uuid_fn(device, buf.as_mut_ptr().cast(), buf.len() as u32) } != 0 {
            return None;
        }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let uuid = parse_nvml_uuid(std::str::from_utf8(&buf[..len]).ok()?)?;
        Self::for_gpu(uuid)
    }

    pub(super) fn snapshot(&self) -> Option<GpuSample> {
        self.latest
            .try_lock()
            .ok()?
            .as_ref()
            .filter(|s| s.fresh())
            .cloned()
    }
}
