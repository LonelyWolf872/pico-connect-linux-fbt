//! Optional NVML telemetry for the performance panel, on its own thread: loading the library
//! and waking a sleeping laptop GPU can take a while.
use std::{
    ffi::{c_char, c_void},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

const PERIOD: Duration = Duration::from_secs(1);

type Device = *mut c_void;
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
    device_count: unsafe extern "C" fn(*mut u32) -> i32,
    handle_by_index: unsafe extern "C" fn(u32, *mut Device) -> i32,
    utilization: Option<unsafe extern "C" fn(Device, *mut Utilization) -> i32>,
    encoder: Option<unsafe extern "C" fn(Device, *mut u32, *mut u32) -> i32>,
    memory: Option<unsafe extern "C" fn(Device, *mut Memory) -> i32>,
    name: Option<unsafe extern "C" fn(Device, *mut c_char, u32) -> i32>,
}

impl Api {
    /// The library stays loaded and initialized for the life of the process.
    fn get() -> Option<&'static Self> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| unsafe {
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
                    (!ptr.is_null()).then(|| std::mem::transmute::<*mut c_void, $ty>(ptr))
                }};
            }
            let init = symbol!(c"nvmlInit_v2", unsafe extern "C" fn() -> i32)?;
            let api = Self {
                device_count: symbol!(
                    c"nvmlDeviceGetCount_v2",
                    unsafe extern "C" fn(*mut u32) -> i32
                )?,
                handle_by_index: symbol!(
                    c"nvmlDeviceGetHandleByIndex_v2",
                    unsafe extern "C" fn(u32, *mut Device) -> i32
                )?,
                utilization: symbol!(
                    c"nvmlDeviceGetUtilizationRates",
                    unsafe extern "C" fn(Device, *mut Utilization) -> i32
                ),
                encoder: symbol!(
                    c"nvmlDeviceGetEncoderUtilization",
                    unsafe extern "C" fn(Device, *mut u32, *mut u32) -> i32
                ),
                memory: symbol!(
                    c"nvmlDeviceGetMemoryInfo",
                    unsafe extern "C" fn(Device, *mut Memory) -> i32
                ),
                name: symbol!(
                    c"nvmlDeviceGetName",
                    unsafe extern "C" fn(Device, *mut c_char, u32) -> i32
                ),
            };
            (init() == 0).then_some(api)
        })
        .as_ref()
    }

    /// The NVIDIA GPU, if there is exactly one: with several, the one SteamVR uses is unknown.
    fn sole_device(&self) -> Option<Device> {
        let mut count = 0;
        let mut device: Device = std::ptr::null_mut();
        unsafe {
            ((self.device_count)(&mut count) == 0
                && count == 1
                && (self.handle_by_index)(0, &mut device) == 0
                && !device.is_null())
            .then_some(device)
        }
    }

    fn device_name(&self, device: Device) -> String {
        let mut buf = [0u8; 128];
        match self.name {
            Some(f) if unsafe { f(device, buf.as_mut_ptr().cast(), buf.len() as u32) } == 0 => {
                let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                String::from_utf8_lossy(&buf[..len]).into_owned()
            }
            _ => String::new(),
        }
    }

    fn sample(&self, device: Device, name: &str) -> GpuSample {
        let mut s = GpuSample {
            name: name.to_owned(),
            ..Default::default()
        };
        unsafe {
            let mut u = Utilization::default();
            if self.utilization.is_some_and(|f| f(device, &mut u) == 0) {
                s.gpu_percent = u.gpu.min(100);
            }
            let (mut usage, mut period_us) = (0, 0);
            if self
                .encoder
                .is_some_and(|f| f(device, &mut usage, &mut period_us) == 0)
            {
                s.encoder_percent = usage.min(100);
            }
            let mut m = Memory::default();
            if self.memory.is_some_and(|f| f(device, &mut m) == 0) && m.total > 0 {
                s.vram_percent = (m.used.min(m.total) as f64 * 100.0 / m.total as f64) as u32;
            }
        }
        s
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct GpuSample {
    pub(super) name: String,
    pub(super) gpu_percent: u32,
    pub(super) encoder_percent: u32,
    pub(super) vram_percent: u32,
}

/// Samples the GPU until dropped.
pub(super) struct Monitor {
    latest: Mutex<Option<(Instant, GpuSample)>>,
}

impl Monitor {
    pub(super) fn start() -> Option<Arc<Self>> {
        let monitor = Arc::new(Self {
            latest: Mutex::new(None),
        });
        let weak = Arc::downgrade(&monitor);
        std::thread::Builder::new()
            .name("pico-nvml".into())
            .spawn(move || {
                let Some(api) = Api::get() else { return };
                let Some(device) = api.sole_device() else {
                    return;
                };
                let name = api.device_name(device);
                while weak.strong_count() > 0 {
                    let sample = api.sample(device, &name);
                    let Some(monitor) = weak.upgrade() else { break };
                    *monitor.latest.lock().unwrap() = Some((Instant::now(), sample));
                    drop(monitor);
                    std::thread::sleep(PERIOD);
                }
            })
            .ok()?;
        Some(monitor)
    }

    /// The latest sample, unless the driver stopped answering.
    pub(super) fn snapshot(&self) -> Option<GpuSample> {
        let latest = self.latest.lock().unwrap();
        let (at, sample) = latest.as_ref()?;
        (at.elapsed() < PERIOD * 3).then(|| sample.clone())
    }
}

#[cfg(test)]
#[test]
#[ignore = "needs an NVIDIA GPU"]
fn samples_the_local_gpu() {
    let monitor = Monitor::start().unwrap();
    std::thread::sleep(PERIOD);
    let sample = monitor.snapshot().expect("no sample");
    println!("{sample:?}");
    assert!(!sample.name.is_empty() && sample.vram_percent > 0);
}
