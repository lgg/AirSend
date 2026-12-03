mod diagnostics;
pub mod host;
#[cfg(windows)]
mod native;
mod platform;
pub use audio_capture::AudioEndpoint;
pub use platform::AppHandle;
pub mod preferences;
mod session;
mod standby;
use cap_core::discovery::DiscoveryEvent;
use cap_core::streaming::{LocalBufferPolicy, PreparedLiveStream};
pub use diagnostics::DiagnosticState;
use diagnostics::SessionRecord;
use preferences::{AudioOptions, ReceiverPreferences, ReceiverPreferencesPatch};
use session::{SessionControl, SessionEvent};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cap_core::{
    browse_once,
    pairing::{pair_homepod, DeviceDescriptor, PairedSession},
    probe::{manual_device, parse_manual_endpoint},
    probe_airplay, Device, Discovery,
};

static RECEIVER_SETTINGS_LOCK: Mutex<()> = Mutex::new(());
const KEY_LAST_DEVICE: &str = "last_device";
const KEY_LAST_STEREO_PAIR: &str = "last_stereo_pair";
const KEY_VOLUME: &str = "volume";
const KEY_LATENCY: &str = "latency";
const KEY_MULTI_DEVICE: &str = "multi_device";
const KEY_LOCAL_BUFFER: &str = "experimental_local_buffer";
const AUDIO_DIAGNOSTICS_INTERVAL: Duration = Duration::from_secs(10);
const LATENCY_CHANGE_COOLDOWN: Duration = Duration::from_secs(10);

fn latency_cooldown_remaining(last_change: Option<Instant>, now: Instant) -> Duration {
    last_change
        .map(|at| LATENCY_CHANGE_COOLDOWN.saturating_sub(now.saturating_duration_since(at)))
        .unwrap_or(Duration::ZERO)
}

#[cfg(test)]
mod latency_tests {
    use super::*;

    #[test]
    fn changes_unlock_after_ten_seconds() {
        let changed_at = Instant::now();
        assert_eq!(
            latency_cooldown_remaining(Some(changed_at), changed_at + Duration::from_secs(9)),
            Duration::from_secs(1)
        );
        assert_eq!(
            latency_cooldown_remaining(Some(changed_at), changed_at + Duration::from_secs(10)),
            Duration::ZERO
        );
    }

    #[test]
    fn older_latency_settings_survive_the_slider_upgrade() {
        assert_eq!(decode_latency(&serde_json::json!("music")), Some(3000));
        assert_eq!(decode_latency(&serde_json::json!("video")), Some(2000));
        assert_eq!(decode_latency(&serde_json::json!("gaming")), Some(1000));
        assert_eq!(decode_latency(&serde_json::json!(700)), Some(700));
        assert_eq!(decode_latency(&serde_json::json!(750)), Some(750));
        assert_eq!(decode_latency(&serde_json::json!(725)), None);
        assert_eq!(decode_latency(&serde_json::json!(0)), Some(100));
        for invalid in [1, 49, 99, 3100, u64::MAX] {
            assert_eq!(decode_latency(&serde_json::json!(invalid)), None);
        }
    }
}

#[cfg(windows)]
struct MmcssGuard(*mut std::ffi::c_void);

#[cfg(windows)]
impl Drop for MmcssGuard {
    fn drop(&mut self) {
        #[link(name = "avrt")]
        extern "system" {
            fn AvRevertMmThreadCharacteristics(handle: *mut std::ffi::c_void) -> i32;
        }
        unsafe {
            if AvRevertMmThreadCharacteristics(self.0) == 0 {
                tracing::warn!("airplay-pump: no se pudo liberar el registro MMCSS");
            }
        }
    }
}

#[cfg(windows)]
fn register_audio_pump_mmcss() -> Option<MmcssGuard> {
    const AVRT_PRIORITY_CRITICAL: i32 = 2;
    #[link(name = "avrt")]
    extern "system" {
        fn AvSetMmThreadCharacteristicsW(
            task: *const u16,
            task_index: *mut u32,
        ) -> *mut std::ffi::c_void;
        fn AvSetMmThreadPriority(handle: *mut std::ffi::c_void, priority: i32) -> i32;
        fn AvRevertMmThreadCharacteristics(handle: *mut std::ffi::c_void) -> i32;
    }

    let task: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
    let mut task_index = 0;
    unsafe {
        let handle = AvSetMmThreadCharacteristicsW(task.as_ptr(), &mut task_index);
        if handle.is_null() {
            tracing::warn!("airplay-pump: no se pudo registrar el hilo en MMCSS Pro Audio");
            return None;
        }
        if AvSetMmThreadPriority(handle, AVRT_PRIORITY_CRITICAL) == 0 {
            tracing::warn!("airplay-pump: no se pudo asignar prioridad MMCSS crítica");
            let _ = AvRevertMmThreadCharacteristics(handle);
            return None;
        }
        tracing::info!(
            task_index,
            "airplay-pump: hilo registrado en MMCSS Pro Audio"
        );
        Some(MmcssGuard(handle))
    }
}

#[cfg(not(windows))]
fn register_audio_pump_mmcss() {}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LastDevice {
    ip: String,
    port: u16,
    name: String,
}

/// Mantiene el `Discovery` activo entre llamadas para no recrear el daemon
/// (cada uno abre montones de sockets en 5353 — sin esto, cada hot-reload
/// del frontend filtraba un daemon nuevo).
///
/// `cache` guarda todo dispositivo visto (mDNS o manual). El frontend llama
/// `start_discovery_stream` cada vez que el usuario pulsa "Buscar"; sin
/// replay, los anuncios mDNS ya consumidos no se vuelven a emitir y la lista
/// queda vacía hasta el siguiente broadcast (puede tardar minutos).
#[derive(Default)]
pub struct DiscoveryState {
    inner: Mutex<Option<Discovery>>,
    cache: Mutex<HashMap<String, Device>>,
    group_info: Mutex<HashMap<String, GroupObservation>>,
    topology_revision: std::sync::atomic::AtomicU64,
    browse_generation: std::sync::atomic::AtomicU64,
}

struct GroupObservation {
    route: Device,
    at: Instant,
    info: Option<cap_core::group_info::GroupInfo>,
}

const GROUP_INFO_REFRESH: Duration = Duration::from_secs(12);
const GROUP_INFO_MAX_AGE: Duration = Duration::from_secs(30);

/// Mantiene la sesión RTSP autenticada con el HomePod. Por ahora, sólo una a la
/// vez (alcance MVP: un solo HomePod). El Connection no es Send/Sync trivial
/// porque tiene streams TCP/UDP; usamos un Mutex async para acceso seguro.
#[derive(Default)]
pub struct ConnectionState {
    control: SessionControl,
    inner: tokio::sync::Mutex<Option<PairedSession>>,
}

/// Each receiver owns its RTSP connection and feedback task. All receivers in
/// an active stream share one system-audio capture and one pump.
struct ActiveOutput {
    connection: std::sync::Arc<tokio::sync::Mutex<cap_core::streaming::Connection>>,
    _heartbeat: cap_core::streaming::HeartbeatGuard,
    ip: String,
    port: u16,
    name: String,
    volume: f32,
    metrics: std::sync::Arc<cap_core::stream_metrics::StreamMetrics>,
    volume_read_supported: Option<bool>,
}

impl ActiveOutput {
    fn info(&self, sample_rate: u32, channels: u8) -> StreamingInfo {
        StreamingInfo {
            ip: self.ip.clone(),
            port: self.port,
            name: self.name.clone(),
            sample_rate,
            channels,
            volume: self.volume,
        }
    }
}

struct ActiveStream {
    outputs: HashMap<String, ActiveOutput>,
    senders: std::sync::Arc<Mutex<HashMap<String, cap_core::streaming::LiveFrameSender>>>,
    _capture: Option<Box<dyn audio_capture::Capture>>,
    diagnostics: SessionRecord,
    policy: LocalBufferPolicy,
    pump: Option<std::thread::JoinHandle<()>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    latency_ms: u32,
    sample_rate: u32,
    channels: u8,
    generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    group_mode: bool,
    group_binding: Option<GroupBinding>,
    target_order: Vec<String>,
    silence: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ActiveStream {
    fn bound_receiver_id(&self, key: &str) -> Option<String> {
        let binding = self.group_binding.as_ref()?;
        let index = self.target_order.iter().position(|k| k == key)?;
        binding.identities.get(index).cloned()
    }

    fn apply_mute(&self, app: &AppHandle) -> Result<(), String> {
        let options = get_audio_options(app.clone())?;
        if options.mute_local {
            let path = app.data_dir().join("local-mute-recovery.json");
            self._capture
                .as_ref()
                .ok_or("capture_interrupted")?
                .request_local_mute(path)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    async fn stop_outputs(&mut self) {
        for output in self.outputs.values_mut() {
            output._heartbeat.shutdown();
            let stopped = tokio::time::timeout(Duration::from_secs(3), async {
                output.connection.lock().await.disconnect().await
            })
            .await;
            if !matches!(stopped, Ok(Ok(()))) {
                tracing::warn!("AirPlay output did not disconnect within the shutdown deadline");
            }
        }
    }
    fn shutdown(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.pump.take() {
            let _ = h.join();
        }
        self.senders.lock().unwrap().clear();
        if let Some(capture) = self._capture.take() {
            capture.stop();
        }
        self.diagnostics.lock().unwrap().finish();
        // _heartbeat se aborta solo al dropearse.
    }
}

impl Drop for ActiveStream {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Default)]
pub struct StreamingState {
    control: SessionControl,
    operation: tokio::sync::Mutex<()>,
    inner: tokio::sync::Mutex<Option<ActiveStream>>,
    last_latency_change: tokio::sync::Mutex<Option<Instant>>,
    phase: Mutex<(u64, &'static str)>,
    manual_resume: std::sync::atomic::AtomicBool,
    standby: Mutex<Option<PendingResume>>,
}

#[derive(Clone)]
struct PendingResume {
    generation: u64,
    targets: Vec<(String, u16, String, f32)>,
    latency_ms: u32,
    group_mode: bool,
    group_binding: Option<GroupBinding>,
}

fn standby_detector(app: &AppHandle) -> Option<standby::SilenceDetector> {
    use std::sync::atomic::Ordering;
    if !app.streaming().manual_resume.load(Ordering::Relaxed) {
        return None;
    }
    let options = get_standby_options(app).unwrap_or_default();
    options
        .enabled
        .then(|| standby::SilenceDetector::new(options))
}

fn output_key(ip: &str, port: u16) -> String {
    format!("{ip}:{port}")
}

pub async fn discover_devices(timeout_ms: Option<u64>) -> Result<Vec<Device>, String> {
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(3_000));
    browse_once(timeout).await.map_err(|e| e.to_string())
}

pub async fn start_discovery_stream(app: AppHandle, state: &DiscoveryState) -> Result<(), String> {
    start_discovery_stream_inner(app, state, false)
}

fn start_discovery_stream_inner(app: AppHandle, state: &DiscoveryState, restart: bool) -> Result<(), String> {
    // Replay del cache: si el usuario pulsó "Buscar" otra vez, el listener de JS
    // se acaba de recrear con `known` vacío, así que reemitimos lo que ya
    // conocemos para rellenar la lista al instante.
    let cached: Vec<Device> = state
        .cache
        .lock()
        .map_err(|e| e.to_string())?
        .values()
        .cloned()
        .collect();
    for dev in &cached {
        let _ = app.emit("airplay://device", dev);
    }

    // Lock + spawn + drop del guard antes de devolver. Sin await durante el lock,
    // así el std::sync::Mutex es seguro aunque la fn sea async.
    let (mut rx, browse_generation) = {
        let mut slot = state.inner.lock().map_err(|e| e.to_string())?;
        if slot.is_some() && !restart {
            tracing::debug!("discovery ya en curso, replayé {} cacheados", cached.len());
            return Ok(());
        }
        let discovery = Discovery::new().map_err(|e| e.to_string())?;
        let rx = discovery.browse_events().map_err(|e| e.to_string())?;
        let mut cache = state.cache.lock().map_err(|e| e.to_string())?;
        let generation = state.browse_generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        if restart {
            // Require a fresh announcement; do not make manual endpoints disappear.
            for d in cache.values_mut().filter(|d| !d.manual) { d.available = false; }
            state.topology_revision.fetch_add(1, std::sync::atomic::Ordering::Release);
            state.group_info.lock().map_err(|e| e.to_string())?.clear();
        }
        if let Some(old) = slot.replace(discovery) { old.shutdown(); }
        (rx, generation)
    };

    let app_pump = app.clone();
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            match event {
                DiscoveryEvent::Resolved(device) => {
                    let state = app_pump.discovery();
                    if let Ok(mut cache) = state.cache.lock() {
                        if state.browse_generation.load(std::sync::atomic::Ordering::Acquire) != browse_generation { break; }
                        let group_claim = |d: &Device| cap_core::group_info::eligible(d)
                            || d.group_id.is_some() || d.tight_sync_id.is_some() || d.txt.contains_key("pgid");
                        let changed = (group_claim(&device)
                            || cache.get(&device.id).is_some_and(group_claim))
                            && cache.get(&device.id).map_or(true, |old|
                                !cap_core::group_info::same_topology(old,&device));
                        if changed {
                            state.topology_revision.fetch_add(1,std::sync::atomic::Ordering::Release);
                            if let Ok(mut observed) = state.group_info.lock() { observed.remove(&device.id); }
                        }
                        cache.insert(device.id.clone(), device.clone());
                    }
                    let _ = app_pump.emit("airplay://device", &device);
                }
                DiscoveryEvent::Removed(id) => {
                    let state = app_pump.discovery();
                    if let Ok(mut cache) = state.cache.lock() {
                        if state.browse_generation.load(std::sync::atomic::Ordering::Acquire) != browse_generation { break; }
                        if let Some(device) = cache.get_mut(&id) {
                            if device.available {
                                device.available = false;
                                state.topology_revision.fetch_add(1,std::sync::atomic::Ordering::Release);
                                if let Ok(mut observed) = state.group_info.lock() { observed.remove(&id); }
                            }
                        }
                    }
                    let _ = app_pump.emit("airplay://device-removed", &id);
                }
            }
        }
    });

    Ok(())
}

pub async fn stop_discovery_stream(state: &DiscoveryState) -> Result<(), String> {
    let mut slot = state.inner.lock().map_err(|e| e.to_string())?;
    let _cache = state.cache.lock().map_err(|e| e.to_string())?;
    state.browse_generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    if let Some(discovery) = slot.take() {
        discovery.shutdown();
    }
    Ok(())
}

#[derive(serde::Serialize, Clone)]
pub struct StreamingInfo {
    ip: String,
    port: u16,
    name: String,
    sample_rate: u32,
    channels: u8,
    volume: f32,
}

fn resolve_descriptor(
    app: &AppHandle,
    device_id: Option<&str>,
    ip: IpAddr,
    port: u16,
    name: &str,
) -> Result<DeviceDescriptor, String> {
    let state = app.discovery();
    let cache = state.cache.lock().map_err(|e| e.to_string())?;
    let route = if let Some(id) = device_id {
        cache
            .get(id)
            .filter(|d| d.port == port && d.addresses.contains(&ip))
    } else {
        cache
            .values()
            .find(|d| d.port == port && d.addresses.contains(&ip) && !d.manual)
            .or_else(|| {
                cache
                    .values()
                    .find(|d| d.port == port && d.addresses.contains(&ip))
            })
    };
    if device_id.is_some() && route.is_none() {
        return Err("receiver_unavailable".into());
    }
    match route {
        Some(device) => device
            .descriptor(ip, &cache.values().cloned().collect::<Vec<_>>())
            .map_err(|e| e.to_string()),
        None => Ok(DeviceDescriptor {
            ip,
            port,
            name: name.into(),
            mac: None,
            model: None,
            features: None,
            advertised: None,
        }),
    }
}

async fn prepare_output(
    ip: &str,
    port: u16,
    name: &str,
    volume: f32,
    latency_ms: u32,
    policy: LocalBufferPolicy,
    diagnostics: &SessionRecord,
    app: &AppHandle,
) -> Result<PreparedLiveStream, String> {
    let parsed: IpAddr = ip.parse().map_err(|e| format!("IP inválida: {e}"))?;
    let descriptor = resolve_descriptor(app, None, parsed, port, name)?;
    cap_core::streaming::prepare_live_stream_with_compatibility(
        descriptor,
        Some(volume),
        Some(latency_ms),
        policy,
        get_audio_options(app.clone())?.legacy_timing,
    )
    .await
    .map_err(|e| {
        diagnostics.lock().unwrap().record_stream_failure(&e);
        stream_error(e)
    })
}

fn stream_error(error: cap_core::streaming::StreamError) -> String {
    if error.receiver_in_use() {
        "receiver_in_use".into()
    } else {
        format!("stream: {}", error.failure_code())
    }
}

async fn start_output(
    prepared: PreparedLiveStream,
    ip: &str,
    port: u16,
    name: &str,
    volume: f32,
    diagnostics: &SessionRecord,
) -> Result<ActiveOutput, String> {
    let metrics = prepared.metrics();
    let handle = prepared.start().await.map_err(|e| {
        diagnostics.lock().unwrap().record_stream_failure(&e);
        stream_error(e)
    })?;
    let (_, connection, heartbeat, _, _) = handle.into_parts();
    Ok(ActiveOutput {
        connection,
        _heartbeat: heartbeat,
        ip: ip.to_string(),
        port,
        name: name.to_string(),
        volume,
        metrics,
        volume_read_supported: None,
    })
}

async fn attach_output(
    active: &mut ActiveStream,
    ip: &str,
    port: u16,
    name: &str,
    volume: f32,
    app: &AppHandle,
) -> Result<(), String> {
    let prepared = prepare_output(
        ip,
        port,
        name,
        volume,
        active.latency_ms,
        active.policy,
        &active.diagnostics,
        app,
    )
    .await?;
    if (prepared.sample_rate(), prepared.channels()) != (active.sample_rate, active.channels) {
        return Err("los receptores no comparten formato de audio".into());
    }
    let key = output_key(ip, port);
    let sender = prepared.sender();
    active
        .diagnostics
        .lock()
        .unwrap()
        .add_output(sender.clone(), prepared.metrics());
    active
        .senders
        .lock()
        .map_err(|e| e.to_string())?
        .insert(key.clone(), sender);
    // The existing pump feeds pre-roll while this receiver starts.
    match start_output(prepared, ip, port, name, volume, &active.diagnostics).await {
        Ok(output) => {
            active.outputs.insert(key, output);
            Ok(())
        }
        Err(error) => {
            active
                .senders
                .lock()
                .map_err(|e| e.to_string())?
                .remove(&key);
            Err(error)
        }
    }
}

/// Prepare the network before capturing. Feed live PCM before waiting for pre-roll.
/// The previous stream remains owned by the caller until this returns successfully.
async fn prepare_stream(
    app: AppHandle,
    targets: &[(String, u16, String, f32)],
    latency_ms: u32,
    generation: u64,
) -> Result<ActiveStream, String> {
    use audio_capture::{CaptureFormat, CapturePolicy};
    use std::sync::{atomic::AtomicBool, Arc};
    cap_core::streaming::validate_latency_ms(latency_ms).map_err(|e| e.to_string())?;
    let (first_ip, first_port, first_name, first_volume) =
        targets.first().ok_or("no hay receptores")?;
    let policy = if get_experimental_local_buffer(app.clone())? {
        LocalBufferPolicy::LowLatency
    } else {
        LocalBufferPolicy::Stable
    };
    let diagnostics = app.diagnostics().begin(latency_ms, policy);
    let _preparation = diagnostics::PreparationGuard::new(diagnostics.clone());
    let prepared = match prepare_output(
        first_ip,
        *first_port,
        first_name,
        *first_volume,
        latency_ms,
        policy,
        &diagnostics,
        &app,
    )
    .await
    {
        Ok(value) => value,
        Err(error) => {
            diagnostics.lock().unwrap().failed();
            return Err(error);
        }
    };
    let sample_rate = prepared.sample_rate();
    let channels = prepared.channels();
    let began = Instant::now();
    let capture_policy = if policy == LocalBufferPolicy::LowLatency {
        CapturePolicy::LowLatency
    } else {
        CapturePolicy::Stable
    };
    let audio_options = get_audio_options(app.clone())?;
    let (capture, rx) = match tokio::task::spawn_blocking(move || {
        start_capture(
            CaptureFormat::AIRPLAY_DEFAULT,
            capture_policy,
            audio_options,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    {
        Ok(value) => value,
        Err(error) => {
            diagnostics.lock().unwrap().record_failure("capture_start");
            diagnostics.lock().unwrap().failed();
            return Err(capture_error(error));
        }
    };
    diagnostics.lock().unwrap().capture_started(began.elapsed());
    let key = output_key(first_ip, *first_port);
    let sender = prepared.sender();
    diagnostics
        .lock()
        .unwrap()
        .add_output(sender.clone(), prepared.metrics());
    let senders = Arc::new(Mutex::new(HashMap::from([(key.clone(), sender)])));
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let pump_senders = senders.clone();
    let pump_diagnostics = diagnostics.clone();
    let detector = standby_detector(&app);
    let silence = Arc::new(AtomicBool::new(false));
    let pump_silence = silence.clone();
    let generation = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(generation));
    let pump_generation = generation.clone();
    let pump = std::thread::Builder::new()
        .name("airplay-pump".into())
        .spawn(move || {
            pump_loop(
                detector,
                pump_silence,
                rx,
                pump_senders,
                sample_rate,
                channels,
                stop_thread,
                pump_diagnostics,
                pump_generation,
            )
        })
        .map_err(|e| {
            diagnostics.lock().unwrap().failed();
            format!("pump thread: {e}")
        })?;
    let mut active = ActiveStream {
        outputs: HashMap::new(),
        senders,
        _capture: Some(capture),
        diagnostics,
        policy,
        pump: Some(pump),
        stop,
        latency_ms,
        sample_rate,
        channels,
        generation,
        group_mode: false,
        group_binding: None,
        silence,
        target_order: targets
            .iter()
            .map(|(ip, port, _, _)| output_key(ip, *port))
            .collect(),
    };
    let first = start_output(
        prepared,
        first_ip,
        *first_port,
        first_name,
        *first_volume,
        &active.diagnostics,
    )
    .await?;
    if active.stop.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("capture_interrupted".into());
    }
    active.outputs.insert(key, first);
    for (ip, port, name, volume) in targets.iter().skip(1) {
        attach_output(&mut active, ip, *port, name, *volume, &app).await?;
    }
    if active.stop.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("capture_interrupted".into());
    }
    active.diagnostics.lock().unwrap().streaming();
    Ok(active)
}

async fn prepare_synchronized_stream(
    app: AppHandle,
    targets: &[(String, u16, String, f32)],
    latency_ms: u32,
    generation: u64,
    binding: &GroupBinding,
) -> Result<ActiveStream, String> {
    if targets.len() != 2 {
        return Err("group_requires_two_receivers".into());
    }
    let policy = if get_experimental_local_buffer(app.clone())? {
        LocalBufferPolicy::LowLatency
    } else {
        LocalBufferPolicy::Stable
    };
    let diagnostics = app.diagnostics().begin(latency_ms, policy);
    let _preparation = diagnostics::PreparationGuard::new(diagnostics.clone());
    let descriptors = binding.descriptors(&app, targets)?;
    let volumes = targets.iter().map(|t| t.3).collect::<Vec<_>>();
    let prepared =
        cap_core::streaming::prepare_group_live_stream(descriptors, &volumes, latency_ms, policy)
            .await
            .map_err(|e| {
                diagnostics.lock().unwrap().record_stream_failure(&e);
                stream_error(e)
            })?;
    let options = get_audio_options(app.clone())?;
    let capture_policy = if policy == LocalBufferPolicy::LowLatency {
        audio_capture::CapturePolicy::LowLatency
    } else {
        audio_capture::CapturePolicy::Stable
    };
    let began = Instant::now();
    let (capture, rx) = tokio::task::spawn_blocking(move || {
        start_capture(
            audio_capture::CaptureFormat::AIRPLAY_DEFAULT,
            capture_policy,
            options,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| {
        diagnostics.lock().unwrap().record_failure("capture_start");
        capture_error(e)
    })?;
    diagnostics.lock().unwrap().capture_started(began.elapsed());
    let sender = prepared.sender.clone();
    for metrics in &prepared.metrics {
        diagnostics
            .lock()
            .unwrap()
            .add_group_output(sender.clone(), metrics.clone());
    }
    let senders = std::sync::Arc::new(Mutex::new(HashMap::from([(
        output_key(&targets[0].0, targets[0].1),
        sender,
    )])));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (pump_senders, pump_stop, pump_diagnostics) =
        (senders.clone(), stop.clone(), diagnostics.clone());
    let detector = standby_detector(&app);
    let silence = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pump_silence = silence.clone();
    let generation = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(generation));
    let pump_generation = generation.clone();
    let pump = std::thread::Builder::new()
        .name("airplay-group-pump".into())
        .spawn(move || {
            pump_loop(
                detector,
                pump_silence,
                rx,
                pump_senders,
                44100,
                2,
                pump_stop,
                pump_diagnostics,
                pump_generation,
            )
        })
        .map_err(|e| e.to_string())?;
    let mut active = ActiveStream {
        outputs: HashMap::new(),
        senders,
        _capture: Some(capture),
        diagnostics,
        policy,
        pump: Some(pump),
        stop,
        latency_ms,
        sample_rate: 44100,
        channels: 2,
        generation,
        group_mode: true,
        group_binding: None,
        silence,
        target_order: targets
            .iter()
            .map(|(ip, port, _, _)| output_key(ip, *port))
            .collect(),
    };
    let handle = prepared.start().await.map_err(|e| {
        active
            .diagnostics
            .lock()
            .unwrap()
            .record_stream_failure(&e);
        stream_error(e)
    })?;
    for ((connection, heartbeat, metrics), (ip, port, name, volume)) in
        handle.outputs.into_iter().zip(targets)
    {
        active.outputs.insert(
            output_key(ip, *port),
            ActiveOutput {
                connection,
                _heartbeat: heartbeat,
                ip: ip.clone(),
                port: *port,
                name: name.clone(),
                volume: *volume,
                metrics,
                volume_read_supported: None,
            },
        );
    }
    if active.stop.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("capture_interrupted".into());
    }
    active.diagnostics.lock().unwrap().streaming();
    Ok(active)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GroupBinding {
    identities: Vec<String>,
    pair_id: Option<String>,
}

impl GroupBinding {
    /// Resolve physical identities against current, usable AirPlay routes.
    /// The order is the original transport order, not a channel assignment.
    fn route_ids(&self, devices: &[Device]) -> Result<Vec<String>, String> {
        if self.identities.len() != 2 || self.identities[0] == self.identities[1] {
            return Err("group_requires_two_receivers".into());
        }
        let mut routes = Vec::new();
        for identity in &self.identities {
            let mut matching: Vec<_> = devices.iter().filter(|d| d.available
                && d.receiver_id() == *identity && !d.addresses.is_empty()
                && (self.pair_id.is_none() || (cap_core::groups::usable_stereo_route(d)
                    && d.tight_sync_id == self.pair_id))).collect();
            // The same deterministic preference as the native Speakers UI.
            matching.sort_by(|a,b| {
                let airplay = |d: &Device| d.id.to_ascii_lowercase().contains("._airplay._tcp.");
                airplay(b).cmp(&airplay(a)).then_with(|| a.id.cmp(&b.id))
            });
            let route = matching.first().ok_or("receiver_unavailable")?;
            routes.push(route.id.clone());
        }
        Ok(routes)
    }

    /// Build protocol descriptors from the exact selected physical identities.
    /// Never resolve a grouped receiver by IP alone or use an offline peer's
    /// TXT records. Recheck pair membership immediately before connecting.
    fn descriptors(&self, app: &AppHandle, targets: &[(String,u16,String,f32)])
        -> Result<Vec<DeviceDescriptor>,String>
    {
        if targets.len() != 2 || self.identities.len() != 2
            || self.identities[0] == self.identities[1] {
            return Err("group_requires_two_receivers".into());
        }
        let cache = app.discovery().cache.lock().map_err(|e| e.to_string())?;
        let resolved = app.resolve_stereo_snapshot(cache.values().cloned().collect()).0;
        let mut result = Vec::new();
        for (index,(ip,port,_,_)) in targets.iter().enumerate() {
            let ip: IpAddr = ip.parse().map_err(|_| "invalid_ip")?;
            // Keep the selected endpoint even if a different DNS service for
            // this same receiver sorts first. Never choose by IP alone.
            let route = resolved.iter().filter(|d| d.available
                && d.receiver_id() == self.identities[index] && d.port == *port && d.addresses.contains(&ip)
                && (self.pair_id.is_none() || (cap_core::groups::usable_stereo_route(d)
                    && d.tight_sync_id == self.pair_id)))
                .min_by(|a,b| {
                    let airplay = |d: &Device| d.id.to_ascii_lowercase().contains("._airplay._tcp.");
                    airplay(b).cmp(&airplay(a)).then_with(|| a.id.cmp(&b.id))
                }).ok_or("receiver_unavailable")?;
            if resolved.iter().any(|d| d.available && !d.manual && d.port == *port
                && d.addresses.contains(&ip) && d.receiver_id() != self.identities[index]) {
                return Err("ambiguous_group_endpoint".into());
            }
            // Use real TXT from the selected route. Local pair IDs are never
            // protocol metadata. Only current, same-identity peers contribute.
            let mut peers: Vec<_> = cache.values().filter(|d| d.available
                && d.receiver_id() == self.identities[index]).cloned().collect();
            // The selected route still wins, but other routes are combined
            // deterministically rather than in HashMap iteration order.
            peers.sort_by(|a,b| a.id.cmp(&b.id));
            let raw = cache.get(&route.id).ok_or("receiver_unavailable")?;
            result.push(raw.descriptor(ip,&peers).map_err(|e| e.to_string())?);
        }
        Ok(result)
    }

    fn from_selection(selection: &GroupSelection) -> Self {
        Self { identities: selection.identities.clone(), pair_id: selection.pair_id.clone() }
    }

    fn matches(&self, selection: &GroupSelection) -> bool {
        self.identities == selection.identities && self.pair_id == selection.pair_id
    }

    /// Retain the actual per-receiver session volumes across reconnection, while
    /// replacing stale addresses and names with current discovery values.
    fn current_targets(&self, app: &AppHandle, previous: &[(String,u16,String,f32)])
        -> Result<Vec<(String,u16,String,f32)>,String>
    {
        if previous.len() != self.identities.len() { return Err("group_requires_two_receivers".into()); }
        let ids = self.route_ids(&app.discovered_devices()?)?;
        let selection = group_selection(app, &ids, self.pair_id.is_some())?;
        if !self.matches(&selection) { return Err("stereo_candidate_changed".into()); }
        let mut targets = selection.targets;
        for (target, old) in targets.iter_mut().zip(previous) { target.3 = old.3; }
        Ok(targets)
    }

    /// Direct-only explicit TSIDs can expire while streaming or on standby,
    /// when optional probes are disabled. Re-observe before rejecting that
    /// binding; never replace the original pair ID or physical identities.
    async fn refreshed_targets(&self, app: &AppHandle, previous: &[(String,u16,String,f32)])
        -> Result<Vec<(String,u16,String,f32)>,String>
    {
        let local = self.pair_id.as_deref().is_some_and(|id| id.starts_with("local:"));
        if !local {
            match self.current_targets(app, previous) {
                Ok(targets) => return Ok(targets),
                Err(error) if self.pair_id.is_none() => return Err(error),
                Err(_) => {}
            }
        }
        if app.refresh_homepod_group_metadata_locked(true).await? {
            let _ = app.emit("airplay://group-topology-changed", ());
        }
        self.current_targets(app, previous)
    }
}

/// All group restarts must carry the original physical binding. In particular,
/// standby, a buffer change and transport recovery must not reuse stale IPs.
/// The caller serializes the operation; no audio/clock algorithm is changed.
async fn restart_targets(app: AppHandle, targets: &[(String,u16,String,f32)],
    latency_ms: u32, generation: u64, group_mode: bool, binding: Option<&GroupBinding>)
    -> Result<ActiveStream,String>
{
    let current;
    let targets = if group_mode {
        let binding = binding.ok_or("incomplete_stereo_pair")?;
        current = binding.refreshed_targets(&app, targets).await?;
        current.as_slice()
    } else { targets };
    let mut stream = if group_mode {
        prepare_synchronized_stream(app, targets, latency_ms, generation,
            binding.ok_or("incomplete_stereo_pair")?).await?
    } else {
        prepare_stream(app, targets, latency_ms, generation).await?
    };
    stream.group_binding = binding.cloned();
    Ok(stream)
}

struct GroupSelection {
    targets: Vec<(String, u16, String, f32)>,
    identities: Vec<String>,
    pair_id: Option<String>,
}

impl GroupSelection {
    fn same_selection(&self, other: &Self) -> bool {
        self.identities == other.identities && self.pair_id == other.pair_id
            && self.targets.iter().map(|t| (&t.0,t.1)).eq(other.targets.iter().map(|t| (&t.0,t.1)))
    }
}

fn group_selection(app: &AppHandle, device_ids: &[String], stereo_pair: bool) -> Result<GroupSelection,String> {
    if device_ids.len() != 2 || device_ids[0] == device_ids[1] {
        return Err("group_requires_two_receivers".into());
    }
    let (targets, identities, pair_id) = {
        let discovery = app.discovery();
        let cache = discovery.cache.lock().map_err(|e| e.to_string())?;
        let resolved = app.resolve_stereo_snapshot(cache.values().cloned().collect()).0;
        let devices = device_ids
            .iter()
            .map(|id| {
                resolved
                    .iter()
                    .find(|device| &device.id == id)
                    .filter(|d| d.available)
                    .cloned()
                    .ok_or_else(|| "receiver_unavailable".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        if devices[0].receiver_id() == devices[1].receiver_id() {
            return Err("group_requires_two_receivers".into());
        }
        if stereo_pair
            && (devices.iter().any(|d| !cap_core::groups::usable_stereo_route(d))
                || devices[0].tight_sync_id.is_none()
                || devices[0].tight_sync_id != devices[1].tight_sync_id)
        {
            return Err("incomplete_stereo_pair".into());
        }
        if devices[0].port == devices[1].port
            && devices[0].addresses.iter().any(|ip| devices[1].addresses.contains(ip))
        {
            return Err("group_requires_two_receivers".into());
        }
        let identities = devices.iter().map(|d| d.receiver_id()).collect::<Vec<_>>();
        let pair_id = if stereo_pair { devices[0].tight_sync_id.clone() } else { None };
        let targets = devices
            .into_iter()
            .map(|d| {
                let ip = cap_core::group_info::preferred_ip(&d)
                    .ok_or_else(|| "receiver_unavailable".to_string())?;
                if resolved.iter().any(|other| other.available && !other.manual
                    && other.port == d.port && other.addresses.contains(&ip)
                    && other.receiver_id() != d.receiver_id()) {
                    return Err("ambiguous_group_endpoint".into());
                }
                let preferences = get_receiver_preferences(app.clone(), d.receiver_id())?;
                Ok((ip.to_string(), d.port, d.name, preferences.volume))
            })
            .collect::<Result<Vec<_>, String>>()?;
        (targets, identities, pair_id)
    };
    Ok(GroupSelection { targets, identities, pair_id })
}

pub async fn start_group_streaming(
    app: AppHandle,
    device_ids: Vec<String>,
    stereo_pair: bool,
    latency_ms: u32,
    state: &StreamingState,
) -> Result<Vec<StreamingInfo>, String> {
    cap_core::streaming::validate_latency_ms(latency_ms).map_err(|e| e.to_string())?;
    if device_ids.len() != 2 || device_ids[0] == device_ids[1] {
        return Err("group_requires_two_receivers".into());
    }
    start_group_streaming_checked(app, device_ids, stereo_pair, latency_ms, state, None, None).await
}

pub(crate) async fn start_group_streaming_checked(
    app: AppHandle, device_ids: Vec<String>, stereo_pair: bool, latency_ms: u32,
    state: &StreamingState, expected_pair: Option<String>, expected_members: Option<Vec<String>>,
) -> Result<Vec<StreamingInfo>, String> {
    let previous_generation = state.control.current();
    cap_core::streaming::validate_latency_ms(latency_ms).map_err(|e| e.to_string())?;
    if state.standby.lock().unwrap().is_some() {
        return Err("resume_required".into());
    }
    if device_ids.len() != 2 || device_ids[0] == device_ids[1] {
        return Err("group_requires_two_receivers".into());
    }
    let local_expected = stereo_pair && expected_pair.as_deref().is_some_and(|id| id.starts_with("local:"));
    // An expired observation may be refreshed if the native UI supplied the
    // exact confirmed identity. Without that identity, never guess a pair.
    let initial = match group_selection(&app, &device_ids, stereo_pair) {
        Ok(selection) => Some(selection),
        Err(_) if local_expected => None,
        Err(error) => return Err(error),
    };
    if initial.as_ref().is_some_and(|s|
        expected_pair.as_ref().is_some_and(|id| s.pair_id.as_ref() != Some(id))
        || expected_members.as_ref().is_some_and(|ids| s.identities != *ids)) {
        return Err("stereo_candidate_changed".into());
    }
    let local = local_expected || initial.as_ref().and_then(|s| s.pair_id.as_deref())
        .is_some_and(|id| id.starts_with("local:"));
    // A monitor can publish standby while this request waits. Do not
    // invalidate its generation before checking the pending resume under
    // the same operation lock. A concurrent Stop must also win.
    let _operation = state.operation.lock().await;
    if state.control.current() != previous_generation {
        return Err("session_cancelled".into());
    }
    if state.standby.lock().unwrap().is_some() {
        return Err("resume_required".into());
    }
    let mut token = state.control.begin_if_current(previous_generation).ok_or("session_cancelled")?;
    let generation = token.generation;
    if state.control.current() != generation {
        return Err("session_cancelled".into());
    }
    // Before playing a locally confirmed pair, recheck /info under the same
    // operation lock used by streaming. Never substitute a different receiver.
    if local {
        // Probing during another live session is deliberately avoided.
        // Stop that session before changing to a locally confirmed pair.
        if state.inner.lock().await.is_some() {
            monitor_active(&app, state, generation).await;
            return Err("stop_before_local_pair".into());
        }
        let refreshed = tokio::select! {
            biased;
            _ = token.cancelled() => return Err("session_cancelled".into()),
            result = app.refresh_homepod_group_metadata_locked(true) => result,
        };
        match refreshed {
            Ok(true) => { let _ = app.emit("airplay://group-topology-changed", ()); }
            Ok(false) => {}
            Err(error) => {
                monitor_active(&app, state, generation).await;
                return Err(error);
            }
        }
    }
    let selection = match group_selection(&app, &device_ids, stereo_pair) {
        Ok(current) if initial.as_ref().map_or(true, |s| s.same_selection(&current))
            && expected_pair.as_ref().map_or(true, |id| current.pair_id.as_ref() == Some(id))
            && expected_members.as_ref().map_or(true, |ids| current.identities == *ids) => current,
        _ => {
            monitor_active(&app, state, generation).await;
            return Err("stereo_candidate_changed".into());
        }
    };
    if state.control.current() != generation { return Err("session_cancelled".into()); }
    let binding = GroupBinding::from_selection(&selection);
    let targets = selection.targets;
    state.standby.lock().unwrap().take();
    emit_session(&app, generation, "preparing");
    let prepared = tokio::select! { biased; _ = token.cancelled() => return Err("session_cancelled".into()), result = prepare_synchronized_stream(app.clone(), &targets, latency_ms, generation, &binding) => result };
    let mut active = match prepared {
        Ok(value) => value,
        Err(error) => {
            monitor_active(&app, &state, generation).await;
            return Err(error);
        }
    };
    let selected_pair = binding.pair_id.as_ref().map(|id| LastStereoPair {
        pair_id:id.clone(),member_ids:binding.identities.clone()
    });
    active.group_binding = Some(binding);
    let info = active.target_order.iter().filter_map(|key| active.outputs.get(key))
        .map(|o| o.info(44100, 2)).collect();
    let previous = {
        let mut slot = state.inner.lock().await;
        if state.control.current() != generation {
            drop(slot);
            active.shutdown();
            active.stop_outputs().await;
            return Err("session_cancelled".into());
        }
        slot.replace(active)
    };
    if let Some(mut previous) = previous {
        previous.shutdown();
        previous.stop_outputs().await;
    }
    if let Some(active) = state.inner.lock().await.as_ref() {
        let _ = active.apply_mute(&app);
    }
    start_session_monitor(app.clone(), generation);
    emit_session(&app, generation, "streaming");
    // Only the native caller uses this saved pair selection. A persistence
    // failure must not report a successful audio start as a failed stream.
    if expected_pair.is_some() && state.control.current()==generation {
        if let Some(selected)=selected_pair {
            if persist_last_stereo_pair(&app,selected).is_err() {
                tracing::warn!("could not save last stereo selection");
            }
        }
    }
    Ok(info)
}

pub async fn start_streaming(
    app: AppHandle,
    device_id: Option<String>,
    ip: String,
    port: Option<u16>,
    name: Option<String>,
    volume: Option<f32>,
    latency_ms: Option<u32>,
    state: &StreamingState,
) -> Result<StreamingInfo, String> {
    let parsed: IpAddr = ip.parse().map_err(|e| format!("IP inválida: {e}"))?;
    let port = port.unwrap_or(7000);
    let name = name.unwrap_or_else(|| format!("HomePod {parsed}"));
    let volume = volume
        .unwrap_or(cap_core::streaming::DEFAULT_INITIAL_VOLUME)
        .clamp(0.0, 1.0);
    let latency_ms = latency_ms.unwrap_or(cap_core::streaming::DEFAULT_LATENCY_MS);
    cap_core::streaming::validate_latency_ms(latency_ms).map_err(|e| e.to_string())?;
    if !volume.is_finite() {
        return Err("invalid_volume".into());
    }
    resolve_descriptor(&app, device_id.as_deref(), parsed, port, &name)?;
    let mut token = state.control.begin();
    let _operation = state.operation.lock().await;
    if token.generation != state.control.current() {
        return Err("session_cancelled".into());
    }
    let generation = token.generation;
    state.standby.lock().unwrap().take();
    emit_session(&app, generation, "preparing");
    let targets = [(parsed.to_string(), port, name, volume)];
    let prepared = tokio::select! {
        biased;
        _ = token.cancelled() => return Err("session_cancelled".into()),
        result = prepare_stream(app.clone(), &targets, latency_ms, generation) => result,
    };
    let mut active = match prepared {
        Ok(value) => value,
        Err(error) => {
            monitor_active(&app, &state, generation).await;
            return Err(error);
        }
    };
    let info = active
        .outputs
        .values()
        .next()
        .unwrap()
        .info(active.sample_rate, active.channels);
    let previous = {
        let mut slot = state.inner.lock().await;
        if generation != state.control.current() {
            active.shutdown();
            return Err("session_cancelled".into());
        }
        slot.replace(active)
    };
    if let Some(mut previous) = previous {
        previous.shutdown();
        previous.stop_outputs().await;
    }
    if let Some(active) = state.inner.lock().await.as_ref() {
        let _ = active.apply_mute(&app);
    }
    start_session_monitor(app.clone(), generation);
    emit_session(&app, generation, "streaming");
    Ok(info)
}

/// Add a receiver to the existing capture without interrupting other outputs.
pub async fn add_streaming(
    app: AppHandle,
    device_id: Option<String>,
    ip: String,
    port: Option<u16>,
    name: Option<String>,
    volume: Option<f32>,
    latency_ms: Option<u32>,
    state: &StreamingState,
) -> Result<StreamingInfo, String> {
    let previous_generation = state.control.current();
    if let Some(requested) = latency_ms {
        cap_core::streaming::validate_latency_ms(requested).map_err(|e| e.to_string())?;
    }
    let parsed: IpAddr = ip.parse().map_err(|e| format!("IP inválida: {e}"))?;
    let port = port.unwrap_or(7000);
    let name = name.unwrap_or_else(|| format!("HomePod {parsed}"));
    let volume = volume
        .unwrap_or(cap_core::streaming::DEFAULT_INITIAL_VOLUME)
        .clamp(0.0, 1.0);
    if !volume.is_finite() {
        return Err("invalid_volume".into());
    }
    resolve_descriptor(&app, device_id.as_deref(), parsed, port, &name)?;
    let _operation = state.operation.lock().await;
    if previous_generation != state.control.current() {
        return Err("session_cancelled".into());
    }
    // A native session monitor can move the stream to standby while an Add
    // request is waiting for operation. Do not invalidate the pending resume
    // or silently start a single receiver in place of that session.
    if state.standby.lock().unwrap().is_some() {
        return Err("resume_required".into());
    }
    let mut token = state.control.begin_if_current(previous_generation).ok_or("session_cancelled")?;
    if token.generation != state.control.current() {
        return Err("session_cancelled".into());
    }
    let mut slot = state.inner.lock().await;
    let Some(active) = slot.as_mut() else {
        let latency = latency_ms.unwrap_or(cap_core::streaming::DEFAULT_LATENCY_MS);
        let generation = token.generation;
        let targets = [(parsed.to_string(), port, name, volume)];
        drop(slot);
        let stream = tokio::select! { biased; _ = token.cancelled() => return Err("session_cancelled".into()), result = prepare_stream(
            app.clone(),
            &targets,
            latency,
            generation,
        ) => result? };
        let info = stream
            .outputs
            .values()
            .next()
            .unwrap()
            .info(stream.sample_rate, stream.channels);
        let mut slot = state.inner.lock().await;
        if state.control.current() != token.generation {
            return Err("session_cancelled".into());
        }
        *slot = Some(stream);
        drop(slot);
        monitor_active(&app, &state, token.generation).await;
        return Ok(info);
    };
    if active.group_mode {
        drop(slot);
        monitor_active(&app, &state, token.generation).await;
        return Err("stop_before_group_change".into());
    }
    if let Some(requested) = latency_ms {
        if requested != active.latency_ms {
            drop(slot);
            monitor_active(&app, &state, token.generation).await;
            return Err("la latencia no coincide con la reproducción actual".to_string());
        }
    }
    let key = output_key(&parsed.to_string(), port);
    if let Some(output) = active.outputs.get(&key) {
        let info = output.info(active.sample_rate, active.channels);
        drop(slot);
        monitor_active(&app, &state, token.generation).await;
        return Ok(info);
    }
    let address = parsed.to_string();
    let attached = tokio::select! {
        biased;
        _ = token.cancelled() => Err("session_cancelled".into()),
        result = attach_output(active, &address, port, &name, volume, &app) => result,
    };
    if let Err(error) = attached {
        active.senders.lock().unwrap().remove(&key);
        drop(slot);
        monitor_active(&app, &state, token.generation).await;
        return Err(error);
    }

    active.target_order.push(key.clone());
    let info = active
        .outputs
        .get(&key)
        .unwrap()
        .info(active.sample_rate, active.channels);
    drop(slot);
    monitor_active(&app, &state, token.generation).await;
    Ok(info)
}

fn pump_loop(
    mut detector: Option<standby::SilenceDetector>,
    silence: std::sync::Arc<std::sync::atomic::AtomicBool>,
    rx: audio_capture::CaptureReceiver,
    senders: std::sync::Arc<Mutex<HashMap<String, cap_core::streaming::LiveFrameSender>>>,
    sample_rate: u32,
    channels: u8,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    diagnostics: SessionRecord,
    generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
) {
    use cap_core::streaming::LivePcmFrame;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    let _mmcss = register_audio_pump_mmcss();
    let mut unexpected_exit = false;
    let mut frames_forwarded = 0u64;
    let mut frames_dropped = 0u64;
    let mut last_frame = Instant::now();
    let mut last_report = last_frame;
    let mut max_capture_gap = Duration::ZERO;
    while !stop.load(Ordering::SeqCst) {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(frame) => {
                let now = Instant::now();
                max_capture_gap = max_capture_gap.max(now.saturating_duration_since(last_frame));
                if let Some(detector) = detector.as_mut() {
                    if now.saturating_duration_since(last_frame) > Duration::from_secs(1) {
                        detector.reset();
                    }
                    silence.store(
                        detector.observe(&frame.samples, channels, now),
                        Ordering::Relaxed,
                    );
                }
                last_frame = now;
                let Ok(targets) = senders.lock() else {
                    unexpected_exit = true;
                    break;
                };
                let mut samples = Some(frame.samples);
                let count = targets.len();
                for (index, sender) in targets.values().enumerate() {
                    let payload = if index + 1 == count {
                        samples.take().unwrap()
                    } else {
                        samples.as_ref().unwrap().clone()
                    };
                    if !sender.try_send_at(
                        LivePcmFrame {
                            samples: payload,
                            channels,
                            sample_rate,
                        },
                        frame.captured_at,
                    ) {
                        frames_dropped += 1;
                    } else {
                        frames_forwarded += 1;
                    }
                }

                if last_report.elapsed() >= AUDIO_DIAGNOSTICS_INTERVAL {
                    tracing::info!(
                        frames_forwarded,
                        frames_dropped,
                        max_capture_gap_ms = max_capture_gap.as_millis(),
                        "airplay-pump diagnostics"
                    );
                    diagnostics.lock().unwrap().update(
                        rx.diagnostics(),
                        frames_forwarded,
                        frames_dropped,
                        max_capture_gap,
                    );
                    last_report = Instant::now();
                    max_capture_gap = Duration::ZERO;
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if let Some(detector) = detector.as_mut() {
                    detector.reset();
                    silence.store(false, Ordering::Relaxed);
                }
                continue;
            }
            Err(_) => {
                // El canal de captura se cerró sin que nosotros pidamos shutdown:
                // device removed, driver crash, parec mató al subproceso, etc.
                unexpected_exit = !stop.load(Ordering::SeqCst);
                break;
            }
        }
    }
    diagnostics.lock().unwrap().update(
        rx.diagnostics(),
        frames_forwarded,
        frames_dropped,
        max_capture_gap,
    );
    if unexpected_exit {
        stop.store(true, Ordering::SeqCst);
        diagnostics.lock().unwrap().record_failure("capture");
        diagnostics.lock().unwrap().failed();
        tracing::warn!(
            generation = generation.load(Ordering::SeqCst),
            "capture stopped unexpectedly; session monitor will recover or report the failure"
        );
    } else {
        tracing::info!("airplay-pump thread exit");
    }
}

pub async fn stop_streaming(app: AppHandle, state: &StreamingState) -> Result<(), String> {
    // Cancel preparation before waiting for its operation guard. A newer
    // request must not be stopped by an older queued Stop.
    let generation = state.control.begin().generation;
    let _operation = state.operation.lock().await;
    if state.control.current() != generation { return Ok(()); }
    state.standby.lock().unwrap().take();
    emit_session(&app, generation, "disconnected");
    let active = state.inner.lock().await.take();
    if let Some(mut active) = active {
        active.shutdown();
        active.stop_outputs().await;
    }
    Ok(())
}

// Removing the final output must not publish a new generation: another
// start or Stop may already have published its token while waiting for the
// operation lock. The old monitor sees the empty slot and exits.
fn mark_removed_stream(state: &StreamingState, generation: u64) {
    let mut phase = state.phase.lock().unwrap();
    if state.control.current() == generation {
        *phase = (generation,"disconnected");
    }
}

pub async fn remove_streaming(ip: String, port: u16, state: &StreamingState) -> Result<(), String> {
    let _operation = state.operation.lock().await;
    let mut slot = state.inner.lock().await;
    let Some(active) = slot.as_mut() else {
        return Ok(());
    };
    if active.group_mode {
        if !active.outputs.contains_key(&output_key(&ip,port)) {
            return Err("receiver_not_streaming".into());
        }
        let mut group = slot.take().unwrap();
        let generation = group.generation.load(std::sync::atomic::Ordering::SeqCst);
        drop(slot);
        mark_removed_stream(state,generation);
        group.shutdown();
        group.stop_outputs().await;
        return Ok(());
    }
    let key = output_key(&ip, port);
    active
        .senders
        .lock()
        .map_err(|e| e.to_string())?
        .remove(&key);
    active.target_order.retain(|target| target != &key);
    if let Some(mut output) = active.outputs.remove(&key) {
        output._heartbeat.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            output.connection.lock().await.disconnect().await
        })
        .await;
    }
    if active.outputs.is_empty() {
        if let Some(mut empty) = slot.take() {
            let generation = empty.generation.load(std::sync::atomic::Ordering::SeqCst);
            empty.shutdown();
            mark_removed_stream(state,generation);
        }
    }
    Ok(())
}

pub async fn set_stream_volume(
    app: AppHandle,
    volume: f32,
    state: &StreamingState,
) -> Result<f32, String> {
    let mut slot = state.inner.lock().await;
    let active = slot
        .as_mut()
        .ok_or_else(|| "no hay streaming activo".to_string())?;
    if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
        return Err("invalid_volume".into());
    }
    let v = volume;
    let mut errors = Vec::new();
    // Persist group settings under bound physical identities, not reassigned IPs.
    let bound_ids: HashMap<_,_> = active.outputs.keys().filter_map(|key|
        active.bound_receiver_id(key).map(|id| (key.clone(),id))).collect();
    if active.group_mode && bound_ids.len() != active.outputs.len() {
        return Err("group_requires_two_receivers".into());
    }
    for (key,output) in active.outputs.iter_mut() {
        let mut conn = output.connection.lock().await;
        match tokio::time::timeout(Duration::from_secs(3), conn.set_volume(v)).await {
            Ok(Ok(())) => {
                output.volume = v;
                let receiver_id = bound_ids.get(key).cloned().unwrap_or_else(|| {
                    let discovery = app.discovery();
                    let cache = discovery.cache.lock().unwrap();
                    cache
                        .values()
                        .find(|d| {
                            d.port == output.port
                                && d.addresses.iter().any(|a| a.to_string() == output.ip)
                        })
                        .map(|d| d.receiver_id())
                        .unwrap_or_else(|| format!("manual://{}:{}", output.ip, output.port))
                });
                if let Err(error) = patch_receiver_preferences(
                    app.clone(),
                    receiver_id,
                    ReceiverPreferencesPatch {
                        volume: Some(v),
                        latency_ms: None,
                        reconnect: None,
                    },
                ) {
                    errors.push(error);
                }
            }
            Ok(Err(error)) => errors.push(format!("{}: {error}", output.name)),
            Err(_) => errors.push(format!("{}: volume_timeout", output.name)),
        }
    }
    if errors.is_empty() {
        Ok(v)
    } else {
        Err(errors.join("; "))
    }
}

pub async fn is_streaming(state: &StreamingState) -> Result<Option<StreamingInfo>, String> {
    let slot = state.inner.lock().await;
    Ok(slot.as_ref().and_then(|a| {
        a.outputs
            .values()
            .next()
            .map(|o| o.info(a.sample_rate, a.channels))
    }))
}

pub async fn list_streaming(state: &StreamingState) -> Result<Vec<StreamingInfo>, String> {
    let slot = state.inner.lock().await;
    Ok(slot
        .as_ref()
        .map(|a| {
            a.outputs
                .values()
                .map(|o| o.info(a.sample_rate, a.channels))
                .collect()
        })
        .unwrap_or_default())
}

#[derive(serde::Serialize)]
pub struct ConnectionInfo {
    ip: String,
    port: u16,
    name: String,
}

/// Hace pair-setup transient + pair-verify contra el HomePod indicado y
/// mantiene la sesión RTSP abierta hasta que se llame a `disconnect_device`.
pub async fn connect_device(
    app: AppHandle,
    device_id: Option<String>,
    ip: String,
    port: Option<u16>,
    name: Option<String>,
    state: &ConnectionState,
) -> Result<ConnectionInfo, String> {
    let parsed: IpAddr = ip.parse().map_err(|e| format!("IP inválida '{ip}': {e}"))?;
    let port = port.unwrap_or(7000);
    let display_name = name.clone().unwrap_or_else(|| format!("HomePod {parsed}"));

    let descriptor = resolve_descriptor(&app, device_id.as_deref(), parsed, port, &display_name)?;
    // Keep the previous pairing until the new target succeeds.
    let mut token = state.control.begin();
    let mut slot = state.inner.lock().await;
    let session = tokio::select! {
        biased;
        _ = token.cancelled() => return Err("session_cancelled".into()),
        result = pair_homepod(descriptor) => result.map_err(|e| format!("pairing falló: {e}"))?,
    };
    if let Some(mut previous) = slot.replace(session) {
        let _ =
            tokio::time::timeout(Duration::from_secs(3), previous.connection.disconnect()).await;
    }

    Ok(ConnectionInfo {
        ip: parsed.to_string(),
        port,
        name: display_name,
    })
}

/// Suelta la sesión RTSP actual (si hay).
pub async fn disconnect_device(state: &ConnectionState) -> Result<(), String> {
    state.control.cancel();
    let mut slot = state.inner.lock().await;
    if let Some(mut session) = slot.take() {
        let _ = tokio::time::timeout(Duration::from_secs(3), session.connection.disconnect()).await;
    }
    Ok(())
}

pub async fn is_connected(state: &ConnectionState) -> Result<bool, String> {
    let slot = state.inner.lock().await;
    Ok(slot.is_some())
}

/// Añade un dispositivo introducido manualmente por IP. Útil en redes donde
/// mDNS no se propaga (típicamente router Movistar HGU sin reflexión multicast
/// entre 2.4 y 5 GHz). Verifica que hay un AirPlay escuchando antes de emitir.
pub async fn add_manual_device(
    app: AppHandle,
    ip: String,
    port: Option<u16>,
    name: Option<String>,
    state: &DiscoveryState,
) -> Result<Device, String> {
    let (parsed, port) =
        parse_manual_endpoint(&ip, port).map_err(|e| format!("endpoint inválido '{ip}': {e}"))?;

    let probe = probe_airplay(parsed, port)
        .await
        .map_err(|e| format!("no parece un AirPlay en {parsed}:{port} — {e}"))?;

    let mut device = manual_device(parsed, Some(port), name);
    device.server_header = probe.server_header;

    if let Ok(mut cache) = state.cache.lock() {
        cache.insert(device.id.clone(), device.clone());
    }

    app.emit("airplay://device", &device)
        .map_err(|e| e.to_string())?;

    Ok(device)
}

pub async fn list_audio_outputs() -> Result<Vec<audio_capture::AudioEndpoint>, String> {
    tokio::task::spawn_blocking(audio_capture::list_audio_outputs)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn start_capture(
    format: audio_capture::CaptureFormat,
    policy: audio_capture::CapturePolicy,
    options: AudioOptions,
) -> Result<
    (
        Box<dyn audio_capture::Capture>,
        audio_capture::CaptureReceiver,
    ),
    audio_capture::CaptureError,
> {
    #[cfg(windows)]
    if let Some(path) = options.application_path {
        return audio_capture::process_loopback::start(format, policy, path);
    }
    audio_capture::start_loopback_with_device(format, policy, options.device_id)
}

fn capture_error(error: audio_capture::CaptureError) -> String {
    match &error {
        audio_capture::CaptureError::Backend(code) if code == "selected_audio_app_unavailable" => {
            code.clone()
        }
        audio_capture::CaptureError::ProcessLoopback(_) => "process_loopback_failed".into(),
        _ => format!("captura: {error}"),
    }
}
pub fn get_audio_options(app: AppHandle) -> Result<AudioOptions, String> {
    let store = app.store();
    store
        .get("audio_options")
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| e.to_string())
        .map(|v: Option<AudioOptions>| {
            let mut options = v.unwrap_or_default();
            if !app
                .streaming()
                .manual_resume
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                options.application_path = None;
            }
            options
        })
}
pub async fn save_audio_options(
    app: AppHandle,
    mut options: AudioOptions,
    state: &StreamingState,
) -> Result<(), String> {
    let _operation = state.operation.lock().await;
    if state.inner.lock().await.is_some() {
        return Err("stop_before_source_change".into());
    }
    let store = app.store();
    if !state
        .manual_resume
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        options.application_path = store
            .get("audio_options")
            .and_then(|value| serde_json::from_value::<AudioOptions>(value).ok())
            .and_then(|saved| saved.application_path);
    }
    store.set(
        "audio_options",
        serde_json::to_value(options).map_err(|e| e.to_string())?,
    )
}

fn get_standby_options(app: &AppHandle) -> Result<standby::Options, String> {
    let options: standby::Options = app
        .store()
        .get("standby")
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    options.validate()?;
    Ok(options)
}

async fn save_standby_options(app: &AppHandle, options: standby::Options) -> Result<(), String> {
    options.validate()?;
    let state = app.streaming();
    let _operation = state.operation.lock().await;
    if state.inner.lock().await.is_some() {
        return Err("stop_before_source_change".into());
    }
    app.store().set(
        "standby",
        serde_json::to_value(options).map_err(|error| error.to_string())?,
    )
}

async fn resume_streaming(app: AppHandle) -> Result<(), String> {
    let state = app.streaming();
    let requested_generation = state.control.current();
    let _operation = state.operation.lock().await;
    // A queued Resume belongs to the session observed on entry, never to
    // a replacement session that reached standby while it was waiting.
    if state.control.current() != requested_generation {
        return Err("session_cancelled".into());
    }
    let pending = state
        .standby
        .lock()
        .unwrap()
        .clone()
        .ok_or("no_session_to_resume")?;
    if pending.generation != state.control.current() {
        return Err("session_cancelled".into());
    }
    let mut token = state.control.subscribe(pending.generation);
    let prepared = tokio::select! {
        biased;
        _ = token.cancelled() => return Err("session_cancelled".into()),
        result = restart_targets(app.clone(), &pending.targets, pending.latency_ms, pending.generation, pending.group_mode, pending.group_binding.as_ref()) => result,
    };
    let mut active = prepared?;
    let mut slot = state.inner.lock().await;
    if pending.generation != state.control.current() {
        drop(slot);
        active.shutdown();
        active.stop_outputs().await;
        return Err("session_cancelled".into());
    }
    let _ = active.apply_mute(&app);
    *slot = Some(active);
    state.standby.lock().unwrap().take();
    start_session_monitor(app.clone(), pending.generation);
    app.diagnostics().record_reconnection();
    emit_session(&app, pending.generation, "streaming");
    Ok(())
}

pub async fn get_session_status(state: &StreamingState) -> Result<serde_json::Value, String> {
    let stream = state.inner.lock().await;
    Ok(match stream.as_ref() {
        Some(active) => {
            let group_routes = active.group_binding.as_ref().map(|binding|
                binding.identities.iter().zip(&active.target_order)
                    .filter_map(|(id,key)| active.outputs.get(key).map(|o|
                        serde_json::json!({"receiver_id":id,"ip":o.ip,"port":o.port})))
                    .collect::<Vec<_>>());
            serde_json::json!({ "generation": active.generation.load(std::sync::atomic::Ordering::SeqCst), "status": "streaming", "mute_status": active._capture.as_ref().map_or("off", |c| c.mute_status()), "source_waiting": active._capture.as_ref().is_some_and(|c| c.source_waiting()), "group_mode": active.group_mode, "group_routes": group_routes })
        }
        None => {
            let phase = state.phase.lock().unwrap();
            let generation = state.control.current();
            let status = if phase.0 != generation || phase.1.is_empty() {
                "disconnected"
            } else {
                phase.1
            };
            serde_json::json!({ "generation": generation, "status": status, "mute_status": "off" })
        }
    })
}
pub fn get_receiver_preferences(
    app: AppHandle,
    receiver_id: String,
) -> Result<ReceiverPreferences, String> {
    let store = app.store();
    if let Some(value) = store.get(format!("receiver:{receiver_id}")) {
        return ReceiverPreferences::from_stored(value);
    }
    // Lazy migration: retain the user's existing global settings for first use.
    Ok(ReceiverPreferences {
        volume: get_volume(app.clone())?.unwrap_or(0.2),
        latency_ms: get_latency(app)?.unwrap_or(3000),
        reconnect: false,
    })
}
/// Persist an idle pair's master volume under both physical members and its group.
pub(crate) async fn save_idle_pair_volume(app: AppHandle, ids: Vec<String>,
    pair_id: String, expected_members: Vec<String>, volume: f32) -> Result<(),String>
{
    if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
        return Err("invalid_volume".into());
    }
    let state = app.streaming();
    let _operation = state.operation.lock().await;
    if state.inner.lock().await.is_some() || state.standby.lock().unwrap().is_some() {
        return Err("receiver_in_use".into());
    }
    let selection = group_selection(&app,&ids,true)?;
    if selection.pair_id.as_deref() != Some(pair_id.as_str()) || selection.identities != expected_members {
        return Err("stereo_candidate_changed".into());
    }
    let _settings = RECEIVER_SETTINGS_LOCK.lock().map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    for id in selection.identities.into_iter().chain(std::iter::once(format!("stereo:{pair_id}"))) {
        let mut preferences = get_receiver_preferences(app.clone(),id.clone())?;
        preferences.volume = volume;
        preferences.validate()?;
        entries.push((format!("receiver:{id}"),serde_json::to_value(preferences).map_err(|e| e.to_string())?));
    }
    app.store().set_many(entries)
}

pub fn save_receiver_preferences(
    app: AppHandle,
    receiver_id: String,
    preferences: ReceiverPreferences,
) -> Result<(), String> {
    preferences.validate()?;
    if receiver_id.len() > 512 {
        return Err("invalid_receiver_id".into());
    }
    let store = app.store();
    store.set(
        format!("receiver:{receiver_id}"),
        serde_json::to_value(preferences).map_err(|e| e.to_string())?,
    )
}
pub fn patch_receiver_preferences(
    app: AppHandle,
    receiver_id: String,
    patch: ReceiverPreferencesPatch,
) -> Result<(), String> {
    let _guard = RECEIVER_SETTINGS_LOCK.lock().map_err(|e| e.to_string())?;
    let mut preferences = get_receiver_preferences(app.clone(), receiver_id.clone())?;
    patch.apply(&mut preferences);
    save_receiver_preferences(app, receiver_id, preferences)
}

// ── Persistencia ────────────────────────────────────────────────────────
//
// Usamos `tauri-plugin-store` para volcar a `%APPDATA%/<bundle-id>/settings.json`
// las preferencias del usuario que sobreviven a reinicios de la app:
// - Último HomePod conectado: para reconectar en frío y para el menú del tray.
// - Volumen: para que la sesión nueva arranque al nivel que dejaste.
//
// El plugin maneja serialización JSON, escritura atómica y carga lazy.

pub fn save_last_device(app: AppHandle, ip: String, port: u16, name: String) -> Result<(), String> {
    let dev = LastDevice { ip, port, name };
    let value = serde_json::to_value(&dev).map_err(|e| e.to_string())?;
    app.store().update(|values| {
        values.remove(KEY_LAST_STEREO_PAIR);
        values.insert(KEY_LAST_DEVICE.into(),value);
    })
}

/// Selection persistence is separate from auto-reconnect and never starts
/// audio. Restore only a complete pair with the exact two physical members.
#[derive(Debug,Clone,serde::Serialize,serde::Deserialize)]
pub(crate) struct LastStereoPair {
    pair_id: String,
    member_ids: Vec<String>,
}

fn persist_last_stereo_pair(app: &AppHandle, selection: LastStereoPair) -> Result<(),String> {
    let value=serde_json::to_value(selection).map_err(|e| e.to_string())?;
    app.store().update(|values| {
        values.remove(KEY_LAST_DEVICE);
        values.insert(KEY_LAST_STEREO_PAIR.into(),value);
    })
}

pub(crate) fn get_last_stereo_pair(app: &AppHandle) -> Result<Option<LastStereoPair>,String> {
    app.store().get(KEY_LAST_STEREO_PAIR).map(serde_json::from_value)
        .transpose().map_err(|e| e.to_string())
}

pub(crate) async fn save_last_stereo_pair(app: &AppHandle, device_ids: Vec<String>, pair_id: String,
    expected_members: Vec<String>) -> Result<(),String> {
    let _operation=app.streaming().operation.lock().await;
    let selection=group_selection(app,&device_ids,true)?;
    if selection.pair_id.as_deref()!=Some(pair_id.as_str()) || selection.identities != expected_members {
        return Err("stereo_candidate_changed".into());
    }
    persist_last_stereo_pair(app,LastStereoPair {pair_id,member_ids:selection.identities})
}

pub fn get_last_device(app: AppHandle) -> Result<Option<LastDevice>, String> {
    let store = app.store();
    let value = store.get(KEY_LAST_DEVICE);
    match value {
        Some(v) => serde_json::from_value(v)
            .map(Some)
            .map_err(|e| e.to_string()),
        None => Ok(None),
    }
}

pub fn clear_last_device(app: AppHandle) -> Result<(), String> {
    app.store().update(|values| {
        values.remove(KEY_LAST_DEVICE);
        values.remove(KEY_LAST_STEREO_PAIR);
    })
}

pub fn save_volume(app: AppHandle, volume: f32) -> Result<(), String> {
    let store = app.store();
    let v = volume.clamp(0.0, 1.0);
    store.set(
        KEY_VOLUME,
        serde_json::to_value(v).map_err(|e| e.to_string())?,
    )
}

pub fn get_volume(app: AppHandle) -> Result<Option<f32>, String> {
    let store = app.store();
    let value = store.get(KEY_VOLUME);
    match value {
        Some(v) => serde_json::from_value(v)
            .map(Some)
            .map_err(|e| e.to_string()),
        None => Ok(None),
    }
}

pub fn save_multi_device(app: AppHandle, enabled: bool) -> Result<(), String> {
    let store = app.store();
    store.set(KEY_MULTI_DEVICE, serde_json::json!(enabled))
}

pub fn get_multi_device(app: AppHandle) -> Result<bool, String> {
    let store = app.store();
    Ok(store
        .get(KEY_MULTI_DEVICE)
        .as_ref()
        .and_then(|v| v.as_bool())
        .unwrap_or(false))
}

pub fn get_experimental_local_buffer(app: AppHandle) -> Result<bool, String> {
    let store = app.store();
    Ok(store
        .get(KEY_LOCAL_BUFFER)
        .and_then(|v| v.as_bool())
        .unwrap_or(false))
}

pub async fn save_experimental_local_buffer(
    app: AppHandle,
    enabled: bool,
    state: &StreamingState,
) -> Result<(), String> {
    let stream = state.inner.lock().await;
    if stream.is_some() {
        return Err("stop_before_buffer_change".into());
    }
    let store = app.store();
    store.set(KEY_LOCAL_BUFFER, serde_json::json!(enabled))
}

pub fn export_audio_diagnostics(state: &DiagnosticState) -> Result<String, String> {
    serde_json::to_string_pretty(&state.report()).map_err(|e| e.to_string())
}

fn save_latency(app: &AppHandle, latency_ms: u32) -> Result<(), String> {
    cap_core::streaming::validate_latency_ms(latency_ms).map_err(|e| e.to_string())?;
    let store = app.store();
    store.set(KEY_LATENCY, serde_json::json!(latency_ms))
}

fn decode_latency(value: &serde_json::Value) -> Option<u32> {
    let latency_ms = match value.as_str() {
        Some("music") => Some(3000),
        Some("video") => Some(2000),
        Some("gaming") => Some(1000),
        Some(_) => None,
        None => value.as_u64().and_then(|n| u32::try_from(n).ok()),
    };
    // Older releases accepted zero, which can leave HomePods silent.
    latency_ms
        .map(|ms| {
            if matches!(ms, 0 | 50) {
                100
            } else {
                ms
            }
        })
        .filter(|ms| cap_core::streaming::validate_latency_ms(*ms).is_ok())
}

pub fn get_latency(app: AppHandle) -> Result<Option<u32>, String> {
    let store = app.store();
    Ok(store.get(KEY_LATENCY).as_ref().and_then(decode_latency))
}

pub async fn get_latency_cooldown_ms(state: &StreamingState) -> Result<u64, String> {
    let changed = state.last_latency_change.lock().await;
    Ok(latency_cooldown_remaining(*changed, Instant::now()).as_millis() as u64)
}

/// Confirm one negotiated buffer change at most every ten seconds. A live
/// stream needs a fresh AirPlay SETUP, so restart it only after confirmation.
pub async fn confirm_latency(
    app: AppHandle,
    latency_ms: u32,
    state: &StreamingState,
) -> Result<bool, String> {
    cap_core::streaming::validate_latency_ms(latency_ms).map_err(|e| e.to_string())?;
    let previous_generation = state.control.current();
    let _operation = state.operation.lock().await;
    if previous_generation != state.control.current() {
        return Err("session_cancelled".into());
    }
    if state.standby.lock().unwrap().is_some() {
        return Err("resume_required".into());
    }
    let mut token = state.control.begin_if_current(previous_generation).ok_or("session_cancelled")?;
    let generation = token.generation;
    if generation != state.control.current() {
        return Err("session_cancelled".into());
    }
    let mut changed = state.last_latency_change.lock().await;
    let remaining = latency_cooldown_remaining(*changed, Instant::now());
    if !remaining.is_zero() {
        monitor_active(&app, &state, generation).await;
        return Err(format!("latency_cooldown:{}", remaining.as_millis()));
    }

    let active_latency = state.inner.lock().await.as_ref().map(|s| s.latency_ms);
    let previous = match active_latency {
        Some(value) => value,
        None => match get_latency(app.clone()) {
            Ok(value) => value.unwrap_or(cap_core::streaming::DEFAULT_LATENCY_MS),
            Err(error) => {
                monitor_active(&app,state,generation).await;
                return Err(error);
            }
        },
    };
    if previous == latency_ms {
        monitor_active(&app, &state, generation).await;
        return Ok(false);
    }

    let mut slot = state.inner.lock().await;
    let restarted = if let Some(mut stream) = slot.take() {
        let targets = stream
            .target_order
            .iter()
            .filter_map(|key| stream.outputs.get(key))
            .map(|output| {
                (
                    output.ip.clone(),
                    output.port,
                    output.name.clone(),
                    output.volume,
                )
            })
            .collect::<Vec<_>>();
        let old_latency_ms = stream.latency_ms;
        let group_mode = stream.group_mode;
        let group_binding = stream.group_binding.clone();
        if let Err(error) = save_latency(&app, latency_ms) {
            *slot = Some(stream);
            drop(slot);
            // The generation changed, so the existing stream needs a new
            // monitor even though saving preferences failed.
            monitor_active(&app,state,generation).await;
            return Err(error);
        }
        // A receiver may reject a second RTSP session to itself. Close the old
        // sessions before reopening them, then restore the old setup on error.
        stream.shutdown();
        stream.stop_outputs().await;
        drop(stream);
        match tokio::select! { biased; _ = token.cancelled() => Err("session_cancelled".into()), result = restart_targets(app.clone(), &targets, latency_ms, generation, group_mode, group_binding.as_ref()) => result }
        {
            Ok(mut replacement) => {
                if state.control.current() != generation {
                    drop(slot);
                    replacement.shutdown();
                    replacement.stop_outputs().await;
                    let _ = save_latency(&app,previous);
                    return Err("session_cancelled".into());
                }
                *slot = Some(replacement);
            }
            Err(error) => {
                let _ = save_latency(&app, previous);
                if token.generation != state.control.current() {
                    return Err(error);
                }
                if state
                    .manual_resume
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    *state.standby.lock().unwrap() = Some(PendingResume {
                        generation,
                        targets,
                        latency_ms: old_latency_ms,
                        group_mode,
                        group_binding,
                    });
                    emit_session(&app, generation, "resume_required");
                    return Err(error);
                }
                let restored = tokio::select! { biased; _ = token.cancelled() => return Err("session_cancelled".into()), result = restart_targets(
                    app.clone(),
                    &targets,
                    old_latency_ms,
                    generation,
                    group_mode,
                    group_binding.as_ref(),
                ) => result };
                if let Ok(mut restored) = restored {
                    if state.control.current() != generation {
                        drop(slot);
                        restored.shutdown();
                        restored.stop_outputs().await;
                        return Err("session_cancelled".into());
                    }
                    *slot = Some(restored);
                }
                drop(slot);
                monitor_active(&app, &state, generation).await;
                return Err(error);
            }
        }
        true
    } else {
        if let Err(error) = save_latency(&app,latency_ms) {
            drop(slot);
            monitor_active(&app,state,generation).await;
            return Err(error);
        }
        false
    };

    drop(slot);
    monitor_active(&app, &state, generation).await;
    *changed = Some(Instant::now());
    Ok(restarted)
}

#[cfg(test)]
mod standby_session_tests {
    use super::*;

    #[tokio::test]
    async fn group_start_waiting_for_standby_does_not_invalidate_resume() {
        let directory=tempfile::tempdir().unwrap();
        let app=AppHandle::new(directory.path().into(),|_,_|{}).unwrap();
        let state=app.streaming();
        let generation=state.control.begin().generation;
        let operation=state.operation.lock().await;
        let other=app.clone();
        let task=tokio::spawn(async move {
            start_group_streaming_checked(other.clone(),vec!["a".into(),"b".into()],true,3000,
                other.streaming(),Some("local:example".into()),None).await
        });
        tokio::task::yield_now().await;
        *state.standby.lock().unwrap()=Some(PendingResume {
            generation,targets:Vec::new(),latency_ms:3000,group_mode:true,group_binding:None
        });
        emit_session(&app,generation,"standby");
        drop(operation);
        let result=task.await.unwrap();
        assert!(matches!(result,Err(error) if error=="resume_required"));
        assert_eq!(state.control.current(),generation);
        assert_eq!(state.standby.lock().unwrap().as_ref().unwrap().generation,generation);
    }
    #[tokio::test]
    async fn add_waiting_for_standby_does_not_invalidate_resume() {
        let directory = tempfile::tempdir().unwrap();
        let app = AppHandle::new(directory.path().into(), |_, _| {}).unwrap();
        let state = app.streaming();
        let generation = state.control.begin().generation;
        let operation = state.operation.lock().await;
        let other = app.clone();
        let task = tokio::spawn(async move {
            add_streaming(other.clone(), None, "192.0.2.10".into(), Some(7000),
                Some("Example speaker".into()), Some(0.2), Some(3000), other.streaming()).await
        });
        tokio::task::yield_now().await;
        *state.standby.lock().unwrap() = Some(PendingResume {
            generation, targets: Vec::new(), latency_ms: 3000,
            group_mode: false, group_binding: None,
        });
        emit_session(&app,generation,"standby");
        drop(operation);
        let result=task.await.unwrap();
        assert!(matches!(result,Err(error) if error=="resume_required"));
        assert_eq!(state.control.current(),generation);
        assert_eq!(get_session_status(state).await.unwrap()["status"],"standby");
        assert_eq!(state.standby.lock().unwrap().as_ref().unwrap().generation,generation);
    }

    #[tokio::test]
    async fn removal_does_not_cancel_a_newer_operation_or_overwrite_its_phase() {
        let state = StreamingState::default();
        let old = state.control.begin().generation;
        *state.phase.lock().unwrap() = (old,"streaming");
        let mut next = state.control.begin();
        *state.phase.lock().unwrap() = (next.generation,"preparing");
        mark_removed_stream(&state,old);
        assert_eq!(state.control.current(),next.generation);
        assert_eq!(*state.phase.lock().unwrap(),(next.generation,"preparing"));
        assert!(tokio::time::timeout(Duration::from_millis(10),next.cancelled()).await.is_err());
        mark_removed_stream(&state,next.generation);
        assert_eq!(get_session_status(&state).await.unwrap()["status"],"disconnected");
    }

    #[tokio::test]
    async fn old_phase_cannot_overwrite_current_session_state() {
        let directory=tempfile::tempdir().unwrap();
        let app=AppHandle::new(directory.path().into(),|_,_|{}).unwrap();
        let state=app.streaming();
        let old=state.control.begin().generation;
        let current=state.control.begin().generation;
        emit_session(&app,current,"disconnected");
        emit_session(&app,old,"recovering");
        assert_eq!(get_session_status(state).await.unwrap()["status"],"disconnected");
        assert_eq!(*state.phase.lock().unwrap(),(current,"disconnected"));
        emit_session(&app,current,"recovering");
        let next=state.control.begin().generation;
        let status=get_session_status(state).await.unwrap();
        assert_eq!(status["status"],"disconnected");
        assert_eq!(status["generation"],next);
    }
    #[tokio::test]
    async fn queued_resume_cannot_resume_a_newer_pending_session() {
        let directory = tempfile::tempdir().unwrap();
        let app = AppHandle::new(directory.path().into(), |_, _| {}).unwrap();
        let state = app.streaming();
        let original = state.control.begin().generation;
        let operation = state.operation.lock().await;
        *state.standby.lock().unwrap() = Some(PendingResume {
            generation: original, targets: Vec::new(), latency_ms: 3000,
            group_mode: true, group_binding: None,
        });
        // Poll once while holding the operation lock to deterministically
        // register the original generation before replacing the pending state.
        let mut resume = Box::pin(resume_streaming(app.clone()));
        tokio::select! {
            biased;
            result = &mut resume => panic!("resume unexpectedly completed: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        let replacement = state.control.begin().generation;
        *state.standby.lock().unwrap() = Some(PendingResume {
            generation: replacement, targets: Vec::new(), latency_ms: 3000,
            group_mode: true, group_binding: None,
        });
        emit_session(&app, replacement, "standby");
        drop(operation);
        assert_eq!(resume.await, Err("session_cancelled".into()));
        assert_eq!(state.standby.lock().unwrap().as_ref().unwrap().generation, replacement);
        assert_eq!(get_session_status(state).await.unwrap()["status"], "standby");
    }

    #[tokio::test]
    async fn stop_clears_the_pending_resume_without_starting_a_connection() {
        let directory = tempfile::tempdir().unwrap();
        let app = AppHandle::new(directory.path().into(), |_, _| {}).unwrap();
        let state = app.streaming();
        let generation = state.control.begin().generation;
        *state.standby.lock().unwrap() = Some(PendingResume {
            generation,
            targets: Vec::new(),
            latency_ms: 3000,
            group_mode: false,
            group_binding: None,
        });
        emit_session(&app, generation, "standby");
        assert_eq!(get_session_status(state).await.unwrap()["status"], "standby");
        stop_streaming(app.clone(), state).await.unwrap();
        assert_eq!(get_session_status(state).await.unwrap()["status"], "disconnected");
        assert_eq!(resume_streaming(app).await, Err("no_session_to_resume".into()));
    }
}

// ── System tray (C3) ─────────────────────────────────────────────────────────
//
// La app vive en bandeja del sistema. Cerrar la ventana la oculta pero el
// proceso sigue (streaming continúa). Sólo "Salir" del menú o un kill mata el
// daemon. Esto es lo esperado para una app de tipo "siempre disponible".

fn emit_session(app: &AppHandle, generation: u64, code: &'static str) {
    let state = app.streaming();
    let mut phase = state.phase.lock().unwrap();
    if generation != state.control.current() || generation < phase.0 {
        return;
    }
    *phase = (generation, code);
    let _ = app.emit(
        "airplay://session",
        SessionEvent {
            generation,
            code: code.into(),
        },
    );
}

async fn monitor_active(app: &AppHandle, state: &StreamingState, generation: u64) {
    let slot = state.inner.lock().await;
    if state.control.current() != generation {
        return;
    }
    if let Some(active) = slot.as_ref() {
        active
            .generation
            .store(generation, std::sync::atomic::Ordering::SeqCst);
        if active
            ._capture
            .as_ref()
            .is_some_and(|c| c.mute_status() == "off")
        {
            if let Err(error) = active.apply_mute(app) {
                tracing::warn!(%error, "local mute unavailable");
            }
        }
        start_session_monitor(app.clone(), generation);
        emit_session(app, generation, "streaming");
    } else {
        emit_session(app, generation, "disconnected");
    }
}

fn start_session_monitor(app: AppHandle, generation: u64) {
    tokio::spawn(async move {
        let mut last_send_errors = 0;
        let mut failed_sends = 0;
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let state = app.streaming();
            let manual = state
                .manual_resume
                .load(std::sync::atomic::Ordering::Relaxed);
            // Both native standby and legacy automatic recovery must
            // serialize taking ownership of the stream with starts/stops.
            let operation = state.operation.lock().await;
            if state.control.current() != generation {
                return;
            }
            let reason = {
                let slot = state.inner.lock().await;
                let Some(active) = slot.as_ref().filter(|s| {
                    s.generation.load(std::sync::atomic::Ordering::SeqCst) == generation
                }) else {
                    return;
                };
                let sends = active.diagnostics.lock().unwrap().send_errors();
                if sends > last_send_errors {
                    failed_sends += 1;
                } else {
                    failed_sends = 0;
                }
                last_send_errors = sends;
                if active.stop.load(std::sync::atomic::Ordering::SeqCst) {
                    Some("capture_interrupted")
                } else if active.outputs.values().any(|o| o.metrics.unhealthy()) {
                    Some("feedback_failed")
                } else if failed_sends >= 3 {
                    Some("transport_failed")
                } else if active.silence.load(std::sync::atomic::Ordering::Relaxed) {
                    Some("idle")
                } else {
                    None
                }
            };
            let Some(reason) = reason else {
                continue;
            };
            let mut failed = {
                let mut slot = state.inner.lock().await;
                if state.control.current() != generation || slot.as_ref().is_none_or(|s| {
                    s.generation.load(std::sync::atomic::Ordering::SeqCst) != generation
                }) {
                    return;
                }
                slot.take().unwrap()
            };
            let targets = failed
                .target_order
                .iter()
                .filter_map(|key| failed.outputs.get(key))
                .map(|o| (o.ip.clone(), o.port, o.name.clone(), o.volume))
                .collect::<Vec<_>>();
            let latency_ms = failed.latency_ms;
            let group_mode = failed.group_mode;
            let group_binding = failed.group_binding.clone();
            if reason != "idle" {
                failed.diagnostics.lock().unwrap().record_failure(reason);
            }
            failed.shutdown();
            failed.stop_outputs().await;
            drop(failed);
            if manual {
                let _ = disconnect_device(app.connection()).await;
                let mut pending = state.standby.lock().unwrap();
                if state.control.current() == generation {
                    *pending = Some(PendingResume {
                        generation,
                        targets,
                        latency_ms,
                        group_mode,
                        group_binding,
                    });
                    emit_session(
                        &app,
                        generation,
                        if reason == "idle" {
                            "standby"
                        } else {
                            "resume_required"
                        },
                    );
                }
                return;
            }
            // Release the operation lock during retry backoff. Each retry
            // takes it again and retains it until the replacement is installed.
            drop(operation);
            // A user-requested replacement/Stop always takes priority over automatic recovery.
            if state.control.current() != generation {
                return;
            }
            let reconnect = if let Some(binding) = &group_binding {
                // Use the original pair identity, not today's owner of an old IP.
                binding.pair_id.as_ref().is_some_and(|id|
                    get_receiver_preferences(app.clone(),format!("stereo:{id}")).is_ok_and(|p| p.reconnect))
                    || binding.identities.iter().any(|id|
                        get_receiver_preferences(app.clone(),id.clone()).is_ok_and(|p| p.reconnect))
            } else {
                targets.iter().any(|(ip, port, _, _)| {
                    let discovery = app.discovery();
                    let cache = discovery.cache.lock().unwrap();
                    let id = cache.values()
                        .find(|d| d.port == *port && d.addresses.iter().any(|a| a.to_string() == *ip))
                        .map(|d| d.receiver_id())
                        .unwrap_or_else(|| format!("manual://{ip}:{port}"));
                    get_receiver_preferences(app.clone(), id).is_ok_and(|p| p.reconnect)
                })
            };
            if reconnect {
                let mut token = state.control.subscribe(generation);
                emit_session(&app, generation, "recovering");
                for delay in [1, 2, 4] {
                    let restored = tokio::select! {
                        biased;
                        _ = token.cancelled() => return,
                        result = async {
                            tokio::time::sleep(Duration::from_secs(delay)).await;
                            // Serialize recovery with new connection operations, and
                            // check cancellation again after taking the lock.
                            let operation = state.operation.lock().await;
                            if state.control.current() != generation { return Err("session_cancelled".into()); }
                            let stream = restart_targets(app.clone(), &targets, latency_ms, generation, group_mode, group_binding.as_ref()).await?;
                            Ok::<_, String>((stream, operation))
                        } => result,
                    };
                    match restored {
                        Ok((mut stream, _operation)) => {
                            let mut slot = state.inner.lock().await;
                            if state.control.current() != generation {
                                drop(slot);
                                stream.shutdown();
                                stream.stop_outputs().await;
                                return;
                            }
                            let _ = stream.apply_mute(&app);
                            *slot = Some(stream);
                            app.diagnostics().record_reconnection();
                            emit_session(&app, generation, "streaming");
                            last_send_errors = 0;
                            failed_sends = 0;
                            break;
                        }
                        Err(error) => {
                            // Authentication/configuration failures require user action.
                            if !session::recoverable_failure(&error) {
                                break;
                            }
                        }
                    }
                }
                if state.control.current() != generation { return; }
                if state.inner.lock().await.is_some() {
                    continue;
                }
            }
            if state.control.current() != generation { return; }
            emit_session(&app,generation,"disconnected");
            let _ = app.emit(
                "airplay://error",
                SessionEvent {
                    generation,
                    code: reason.into(),
                },
            );
            return;
        }
    });
}

#[derive(serde::Serialize)]
pub struct ReceiverVolume {
    ip: String,
    port: u16,
    volume: f32,
    readable: bool,
}
pub async fn get_receiver_volumes(state: &StreamingState) -> Result<Vec<ReceiverVolume>, String> {
    let mut slot = state.inner.lock().await;
    let Some(active) = slot.as_mut() else {
        return Ok(Vec::new());
    };
    let mut values = Vec::new();
    for output in active.outputs.values_mut() {
        let Ok(mut connection) = output.connection.try_lock() else {
            values.push(ReceiverVolume {
                ip: output.ip.clone(),
                port: output.port,
                volume: output.volume,
                readable: output.volume_read_supported.unwrap_or(false),
            });
            continue;
        };
        let volume = if output.volume_read_supported == Some(false) {
            None
        } else {
            match tokio::time::timeout(Duration::from_secs(2), connection.read_volume()).await {
                Ok(Ok(Some(v))) => {
                    output.volume_read_supported = Some(true);
                    Some(v)
                }
                _ => {
                    output.volume_read_supported = Some(false);
                    None
                }
            }
        };
        if let Some(volume) = volume {
            output.volume = volume;
        }
        values.push(ReceiverVolume {
            ip: output.ip.clone(),
            port: output.port,
            volume: output.volume,
            readable: volume.is_some(),
        });
    }
    Ok(values)
}
pub async fn set_receiver_volume(
    app: AppHandle,
    ip: String,
    port: u16,
    volume: f32,
    state: &StreamingState,
) -> Result<f32, String> {
    set_receiver_volume_checked(app,ip,port,volume,state,None,None).await
}

pub(crate) async fn set_receiver_volume_checked(
    app: AppHandle, ip: String, port: u16, volume: f32, state: &StreamingState,
    expected_generation: Option<u64>, expected_receiver: Option<String>,
) -> Result<f32,String> {
    if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
        return Err("invalid_volume".into());
    }
    let _operation = state.operation.lock().await;
    let mut slot = state.inner.lock().await;
    let active = slot.as_mut().ok_or("receiver_not_streaming")?;
    if expected_generation.is_some_and(|g| g != state.control.current()
        || g != active.generation.load(std::sync::atomic::Ordering::SeqCst)) {
        return Err("session_cancelled".into());
    }
    let key = output_key(&ip,port);
    let bound = active.bound_receiver_id(&key);
    if active.group_mode && expected_receiver.as_ref().is_some_and(|id| bound.as_ref() != Some(id)) {
        return Err("receiver_not_streaming".into());
    }
    if active.group_mode && bound.is_none() {
        return Err("receiver_not_streaming".into());
    }
    let output = active.outputs.get_mut(&key).ok_or("receiver_not_streaming")?;
    tokio::time::timeout(
        Duration::from_secs(3),
        output.connection.lock().await.set_volume(volume),
    )
    .await
    .map_err(|_| "volume_timeout")?
    .map_err(|e| e.to_string())?;
    output.volume = volume;
    let receiver_id = bound.unwrap_or_else(|| {
        let discovery = app.discovery();
        let cache = discovery.cache.lock().unwrap();
        cache
            .values()
            .find(|d| d.port == port && d.addresses.iter().any(|a| a.to_string() == ip))
            .map(|d| d.receiver_id())
            .unwrap_or_else(|| format!("manual://{ip}:{port}"))
    });
    patch_receiver_preferences(
        app,
        receiver_id,
        ReceiverPreferencesPatch {
            volume: Some(volume),
            latency_ms: None,
            reconnect: None,
        },
    )?;
    Ok(volume)
}

impl AppHandle {
    /// Refresh only known HomePod routes while no stream or start/stop operation is active.
    /// No IP scanning, authentication, playback or raw response logging.
    pub async fn refresh_homepod_group_metadata(&self) -> Result<bool, String> {
        let streaming = self.streaming();
        let generation = streaming.control.current();
        let Ok(_operation) = streaming.operation.try_lock() else { return Ok(false); };
        if streaming.control.current() != generation
            || streaming.inner.try_lock().map_or(true, |s| s.is_some())
            || streaming.standby.lock().map_or(true, |s| s.is_some()) {
            return Ok(false);
        }
        // An optional idle probe must not delay an ordinary stream start or
        // Stop until an unrelated HomePod's network timeout expires. These
        // commands publish a new generation before waiting for operation.
        // Dropping the probe future aborts its JoinSet; no partial observation
        // pass is committed. Forced validation of a confirmed pair is unchanged.
        let mut token = streaming.control.subscribe(generation);
        tokio::select! {
            biased;
            _ = token.cancelled() => Ok(false),
            result = self.refresh_homepod_group_metadata_locked(false) => result,
        }
    }

    /// Manual Scan restarts DNS-SD only when idle; never disturb playback.
    pub(crate) async fn rescan_discovery(&self) -> Result<(), String> {
        let streaming = self.streaming();
        let _operation = streaming.operation.lock().await;
        let idle = streaming.inner.lock().await.is_none()
            && streaming.standby.lock().map_err(|e| e.to_string())?.is_none();
        start_discovery_stream_inner(self.clone(), self.discovery(), idle)
    }

    /// Explicit recheck ignores the normal refresh interval, but cannot probe
    /// during streaming or standby. A concurrent Stop cancels the probe.
    pub(crate) async fn recheck_homepod_group_metadata(&self) -> Result<bool, String> {
        let streaming = self.streaming();
        let generation = streaming.control.current();
        let _operation = streaming.operation.lock().await;
        if streaming.control.current() != generation
            || streaming.inner.lock().await.is_some()
            || streaming.standby.lock().map_err(|e| e.to_string())?.is_some() {
            return Ok(false);
        }
        let mut token = streaming.control.subscribe(generation);
        tokio::select! {
            biased;
            _ = token.cancelled() => Ok(false),
            result = self.refresh_homepod_group_metadata_locked(true) => match result {
                // A changing topology will be retried by normal discovery.
                Err(error) if error == "stereo_candidate_changed" => Ok(true),
                other => other,
            },
        }
    }

    /// Persistent cards are intentionally independent of currently observed
    /// membership. Never inject these saved identities into playback routes.
    pub(crate) fn confirmed_homepod_pairs(&self) -> Vec<cap_core::groups::StereoCandidate> {
        self.store().confirmed_keys("confirmed_homepod_pair:").into_iter()
            .filter_map(|id| cap_core::groups::confirmed_candidate_from_id(&id))
            .collect()
    }

    // The caller holds the stream-operation lock. No synchronous cache guard
    // survives a network await, and every response is checked against its source.
    async fn refresh_homepod_group_metadata_locked(&self, force: bool) -> Result<bool, String> {
        let state = self.discovery();
        let (raw, revision) = {
            let cache = state.cache.lock().map_err(|e| e.to_string())?;
            (cache.values().cloned().collect::<Vec<_>>(),
                state.topology_revision.load(std::sync::atomic::Ordering::Acquire))
        };
        let due = {
            let cached = state.group_info.lock().map_err(|e| e.to_string())?;
            let mut due = raw.iter().filter(|d| cap_core::group_info::eligible(d)
                && (force || cached.get(&d.id).map_or(true, |o| !cap_core::group_info::same_route(&o.route,d)
                    || o.at.elapsed() >= GROUP_INFO_REFRESH))).cloned().collect::<Vec<_>>();
            // Oldest or never observed first, not lexical service-name order.
            due.sort_by(|a,b| {
                let at = |d: &Device| cached.get(&d.id).filter(|o| cap_core::group_info::same_route(&o.route,d)).map(|o| o.at);
                at(a).cmp(&at(b)).then_with(|| a.id.cmp(&b.id))
            });
            due
        };
        if force && due.len() > 64 {
            return Err("stereo_topology_too_large".into());
        }
        // Regular passes are bounded to 16. A forced pass checks all eligible
        // routes, in bounded concurrent batches, or fails rather than silently
        // reusing unchecked topology from a larger network.
        let limit = if force { due.len() } else { due.len().min(16) };
        let mut observations = Vec::new();
        for batch in due[..limit].chunks(16) {
            let mut tasks = tokio::task::JoinSet::new();
            for route in batch {
                let d = route.clone();
                tasks.spawn(async move {
                    let info = cap_core::group_info::probe(&d).await;
                    (d, Instant::now(), info)
                });
            }
            while let Some(result) = tasks.join_next().await {
                if let Ok(value) = result { observations.push(value); }
            }
        }
        let cache = state.cache.lock().map_err(|e| e.to_string())?;
        let mut cached = state.group_info.lock().map_err(|e| e.to_string())?;
        if state.topology_revision.load(std::sync::atomic::Ordering::Acquire) != revision {
            // Discard the whole pass rather than mixing pre/post-change observations.
            let changed = !cached.is_empty();
            cached.clear();
            if force { return Err("stereo_candidate_changed".into()); }
            return Ok(changed);
        }
        let old_len = cached.len();
        // A cancelled or failed task must not leave an old observation
        // masquerading as part of this forced refresh.
        cached.retain(|id,o| cache.get(id).is_some_and(|d| cap_core::group_info::same_route(&o.route,d))
            && (!force || observations.iter().any(|(d,_,_)| &d.id == id)));
        let mut changed = old_len != cached.len();
        for (route, at, info) in observations {
            if !cache.get(&route.id).is_some_and(|d| cap_core::group_info::same_route(&route,d)) {
                continue;
            }
            changed |= cached.get(&route.id).map_or(true, |o| o.info != info || o.at.elapsed() > GROUP_INFO_MAX_AGE);
            cached.insert(route.id.clone(), GroupObservation {route,at,info});
        }
        Ok(changed)
    }

    fn group_observations(&self, mut raw: Vec<Device>) -> Vec<Device> {
        let cached = self.discovery().group_info.lock().ok();
        for d in &mut raw {
            if !cap_core::group_info::eligible(d) { continue; }
            // Remove any externally advertised copy of the internal marker.
            d.txt.remove(cap_core::group_info::UNAVAILABLE);
            d.txt.remove(cap_core::group_info::CONFLICT);
            if let Some(observation) = cached.as_ref().and_then(|c| c.get(&d.id)) {
                if cap_core::group_info::same_route(&observation.route,d)
                    && observation.at.elapsed() <= GROUP_INFO_MAX_AGE
                {
                    if let Some(info) = &observation.info {
                        if info.apply(d) { continue; }
                    }
                }
            }
            // Fail closed for inferred pairs but retain the raw group claim:
            // a third receiver whose probe timed out must still block grouping.
            // Ordinary speakers and explicit mDNS TSIDs remain usable.
            d.txt.insert(cap_core::group_info::UNAVAILABLE.into(),"1".into());
        }
        raw
    }

    fn resolve_stereo_snapshot(&self, raw: Vec<Device>) -> (Vec<Device>, Vec<cap_core::groups::StereoCandidate>) {
        let raw = self.group_observations(raw);
        // Candidate detection must see raw conflicts, not only normalized TSIDs.
        let candidates = cap_core::groups::stereo_candidates(&raw);
        let mut devices = cap_core::groups::resolve_stereo_routes(raw);
        cap_core::groups::apply_confirmed_candidates(&mut devices, &candidates, |id|
            self.store().get(format!("confirmed_homepod_pair:{id}")).and_then(|v| v.as_bool()) == Some(true));
        let unconfirmed = candidates.into_iter().filter(|candidate|
            !devices.iter().any(|d| d.tight_sync_id.as_deref() == Some(candidate.id.as_str()))).collect();
        (devices, unconfirmed)
    }

    pub fn stereo_snapshot(&self) -> Result<(Vec<Device>, Vec<cap_core::groups::StereoCandidate>), String> {
        // Hold the raw-cache guard until the matching observation snapshot
        // has been resolved. Discovery and observation writes use this same
        // lock order, preventing a mixed old/new device snapshot.
        let cache = self.discovery().cache.lock().map_err(|e| e.to_string())?;
        Ok(self.resolve_stereo_snapshot(cache.values().cloned().collect()))
    }

    pub fn discovered_devices(&self) -> Result<Vec<Device>, String> {
        Ok(self.stereo_snapshot()?.0)
    }

    pub async fn forget_all_homepod_pairs(&self) -> Result<(), String> {
        let _operation = self.streaming().operation.lock().await;
        if self.streaming().inner.lock().await.is_some() || self.streaming().standby.lock().unwrap().is_some() {
            return Err("receiver_in_use".into());
        }
        self.store().update(|values| {
            values.retain(|key,_| !key.starts_with("confirmed_homepod_pair:"));
            if values.get(KEY_LAST_STEREO_PAIR).and_then(|v| v.get("pair_id"))
                .and_then(|v| v.as_str()).is_some_and(|id| id.starts_with("local:")) {
                values.remove(KEY_LAST_STEREO_PAIR);
            }
        })
    }

    pub async fn confirm_homepod_pair(&self, id: String, enabled: bool) -> Result<(), String> {
        let _operation = self.streaming().operation.lock().await;
        if self.streaming().inner.lock().await.is_some() || self.streaming().standby.lock().unwrap().is_some() {
            return Err("receiver_in_use".into());
        }
        let key = format!("confirmed_homepod_pair:{id}");
        if !id.starts_with("local:") || id.len() > 128 {
            return Err("invalid_stereo_candidate".into());
        }
        if enabled {
            if self.refresh_homepod_group_metadata_locked(true).await? {
                let _ = self.emit("airplay://group-topology-changed", ());
            }
            // Validate against the same live topology used for playback; do not
            // allow an arbitrary pair supplied by the UI or by stale selection.
            let cache = self.discovery().cache.lock().map_err(|e| e.to_string())?;
            let raw = self.group_observations(cache.values().cloned().collect());
            if !cap_core::groups::stereo_candidates(&raw).iter().any(|c| c.id == id) {
                return Err("stereo_candidate_changed".into());
            }
            self.store().set(key, serde_json::Value::Bool(true))
        } else {
            self.store().update(|values| {
                values.remove(&key);
                if values.get(KEY_LAST_STEREO_PAIR).and_then(|v| v.get("pair_id"))
                    .and_then(|v| v.as_str())==Some(id.as_str()) {
                    values.remove(KEY_LAST_STEREO_PAIR);
                }
            })
        }
    }
}

#[cfg(test)]
mod group_binding_tests {
    use super::*;
    use std::collections::HashMap;

    const PAIR: &str = "11111111-1111-4111-8111-111111111111";
    const OTHER: &str = "22222222-2222-4222-8222-222222222222";

    fn route(mac: &str, service: &str, ip: &str, pair: &str) -> Device {
        let mut d=Device::from_txt(format!("{service}._airplay._tcp.local."),"Example speaker".into(),
            format!("{service}.local."),vec![ip.parse().unwrap()],7000,HashMap::from([
                ("deviceid".into(),mac.into()),("model".into(),"AudioAccessory5,1".into()),
                ("tsid".into(),pair.into()),
            ]));
        d.supports_airplay2=true;
        d
    }
    #[tokio::test]
    async fn stop_cancels_stalled_background_group_probe_without_waiting_for_timeout() {
        let directory = tempfile::tempdir().unwrap();
        let app = AppHandle::new(directory.path().into(), |_, _| {}).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut device = route("020000000001", "a", "127.0.0.1", PAIR);
        device.port = listener.local_addr().unwrap().port();
        app.discovery().cache.lock().unwrap().insert(device.id.clone(), device);
        let background = app.clone();
        let task = tokio::spawn(async move {
            background.refresh_homepod_group_metadata().await
        });
        // Keep the connection open without answering /info. Stop must finish
        // well before the probe's four-second deadline, even with no stream.
        let (_socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(2), stop_streaming(app.clone(), app.streaming()))
            .await.expect("Stop waited for the background RTSP timeout").unwrap();
        assert!(!task.await.unwrap().unwrap());
        assert!(app.discovery().group_info.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn background_group_probe_does_not_delay_pending_resume() {
        let directory = tempfile::tempdir().unwrap();
        let app = AppHandle::new(directory.path().into(), |_, _| {}).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut device = route("020000000001", "a", "127.0.0.1", PAIR);
        device.port = listener.local_addr().unwrap().port();
        app.discovery().cache.lock().unwrap().insert(device.id.clone(), device);
        let state = app.streaming();
        let generation = state.control.begin().generation;
        *state.standby.lock().unwrap() = Some(PendingResume {
            generation, targets: Vec::new(), latency_ms: 3000,
            group_mode: true, group_binding: None,
        });
        emit_session(&app, generation, "standby");
        assert!(!tokio::time::timeout(Duration::from_secs(1), app.refresh_homepod_group_metadata())
            .await.expect("background probe waited for network during standby").unwrap());
        assert!(app.discovery().group_info.lock().unwrap().is_empty());
        assert_eq!(get_session_status(state).await.unwrap()["status"], "standby");
        assert_eq!(state.control.current(), generation);
    }

    #[tokio::test]
    async fn restart_refreshes_direct_only_explicit_pair_and_rejects_changed_tsid() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Synthetic DNS-SD TXT blobs inside XML plists; no physical identifiers
        // or additional test dependencies are required.
        const FIRST: &str = "FWRldmljZWlkPTAyMDAwMDAwMDAwMRdtb2RlbD1BdWRpb0FjY2Vzc29yeTUsMSl0c2lkPTExMTExMTExLTExMTEtNDExMS04MTExLTExMTExMTExMTExMQ==";
        const SECOND: &str = "FWRldmljZWlkPTAyMDAwMDAwMDAwMhdtb2RlbD1BdWRpb0FjY2Vzc29yeTUsMSl0c2lkPTExMTExMTExLTExMTEtNDExMS04MTExLTExMTExMTExMTExMQ==";
        const CHANGED: &str = "FWRldmljZWlkPTAyMDAwMDAwMDAwMhdtb2RlbD1BdWRpb0FjY2Vzc29yeTUsMSl0c2lkPTIyMjIyMjIyLTIyMjItNDIyMi04MjIyLTIyMjIyMjIyMjIyMg==";
        for (second_txt, accepted) in [(SECOND, true), (CHANGED, false)] {
            let directory = tempfile::tempdir().unwrap();
            let app = AppHandle::new(directory.path().into(), |_, _| {}).unwrap();
            let mut servers = Vec::new();
            let mut previous = Vec::new();
            let mut identities = Vec::new();
            for (mac, service, txt, volume) in [
                ("020000000001", "a", FIRST, 0.3),
                ("020000000002", "b", second_txt, 0.6),
            ] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut device = route(mac, service, "127.0.0.1", PAIR);
                device.port = listener.local_addr().unwrap().port();
                // The raw announcement no longer contains a TSID; only a
                // fresh direct observation can restore the original binding.
                device.tight_sync_id = None;
                device.txt.remove("tsid");
                previous.push(("127.0.0.1".into(), device.port, service.into(), volume));
                identities.push(device.receiver_id());
                app.discovery().cache.lock().unwrap().insert(device.id.clone(), device);
                servers.push(tokio::spawn(async move {
                    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();
                    let mut request = Vec::new();
                    loop {
                        request.push(socket.read_u8().await.unwrap());
                        if request.ends_with(b"\r\n\r\n") { break; }
                        assert!(request.len() < 2048);
                    }
                    assert!(request.starts_with(b"GET /info "));
                    let body = format!(r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>txtAirPlay</key><data>{txt}</data></dict></plist>"#);
                    let response = format!("RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
                    socket.write_all(response.as_bytes()).await.unwrap();
                }));
            }
            let binding = GroupBinding { identities, pair_id: Some(PAIR.into()) };
            assert!(binding.current_targets(&app, &previous).is_err());
            let _operation = app.streaming().operation.lock().await;
            let result = binding.refreshed_targets(&app, &previous).await;
            for server in servers { server.await.unwrap(); }
            if accepted {
                let targets = result.unwrap();
                assert_eq!(targets[0].1, previous[0].1);
                assert_eq!(targets[1].1, previous[1].1);
                assert_eq!(targets[0].3, 0.3);
                assert_eq!(targets[1].3, 0.6);
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn recovery_uses_physical_identity_and_keeps_volumes_not_old_endpoints() {
        let directory=tempfile::tempdir().unwrap();
        let app=AppHandle::new(directory.path().into(),|_,_|{}).unwrap();
        let first=route("020000000001","a","192.0.2.1",PAIR);
        let second=route("020000000002","b","192.0.2.2",PAIR);
        let binding=GroupBinding { identities:vec![first.receiver_id(),second.receiver_id()],
            pair_id:Some(PAIR.into()) };
        let old=vec![("192.0.2.1".into(),7000,"A".into(),0.3),
            ("192.0.2.2".into(),7000,"B".into(),0.6)];
        let renamed=route("020000000001","renamed","192.0.2.10",PAIR);
        let stranger=route("020000000003","a","192.0.2.1",OTHER);
        {
            let mut cache=app.discovery().cache.lock().unwrap();
            for d in [renamed.clone(),second.clone(),stranger] { cache.insert(d.id.clone(),d); }
        }
        let current=binding.current_targets(&app,&old).unwrap();
        assert_eq!(current[0].0,"192.0.2.10");
        assert_eq!(current[1].0,"192.0.2.2");
        assert_eq!(current[0].3,0.3);
        assert_eq!(current[1].3,0.6);
        {
            let mut cache=app.discovery().cache.lock().unwrap();
            cache.get_mut(&renamed.id).unwrap().tight_sync_id=Some(OTHER.into());
        }
        assert!(binding.current_targets(&app,&old).is_err());
    }
    #[test]
    fn descriptor_lookup_rejects_another_receiver_claiming_the_same_endpoint() {
        let directory=tempfile::tempdir().unwrap();
        let app=AppHandle::new(directory.path().into(),|_,_|{}).unwrap();
        let a=route("020000000001","a","192.0.2.1",PAIR);
        let b=route("020000000002","b","192.0.2.2",PAIR);
        let ids=vec![a.id.clone(),b.id.clone()];
        {
            let mut cache=app.discovery().cache.lock().unwrap();
            for d in [a,b] { cache.insert(d.id.clone(),d); }
        }
        let selection=group_selection(&app,&ids,true).unwrap();
        let binding=GroupBinding::from_selection(&selection);
        let descriptors=binding.descriptors(&app,&selection.targets).unwrap();
        assert_eq!(descriptors[0].mac.as_deref(),Some("020000000001"));
        let third=route("020000000003","c","192.0.2.1",OTHER);
        app.discovery().cache.lock().unwrap().insert(third.id.clone(),third);
        assert!(binding.descriptors(&app,&selection.targets).is_err());
        assert!(group_selection(&app,&ids,true).is_err());
    }
    #[tokio::test]
    async fn stale_ui_member_identity_is_rejected_before_connection() {
        let directory=tempfile::tempdir().unwrap();
        let app=AppHandle::new(directory.path().into(),|_,_|{}).unwrap();
        let a=route("020000000001","a","192.0.2.1",PAIR);
        let b=route("020000000002","b","192.0.2.2",PAIR);
        let ids=vec![a.id.clone(),b.id.clone()];
        let expected=vec![a.receiver_id(),"hardware:020000000003".into()];
        {
            let mut cache=app.discovery().cache.lock().unwrap();
            for d in [a,b] { cache.insert(d.id.clone(),d); }
        }
        let generation=app.streaming().control.current();
        let result=start_group_streaming_checked(app.clone(),ids,true,3000,app.streaming(),
            Some(PAIR.into()),Some(expected)).await;
        assert!(matches!(result,Err(error) if error=="stereo_candidate_changed"));
        assert_eq!(app.streaming().control.current(),generation);
    }
    #[test]
    fn duplicate_group_endpoint_is_rejected_even_for_synchronized_test() {
        let directory=tempfile::tempdir().unwrap();
        let app=AppHandle::new(directory.path().into(),|_,_|{}).unwrap();
        let a=route("020000000001","a","192.0.2.1",PAIR);
        let b=route("020000000002","b","192.0.2.1",PAIR);
        let ids=vec![a.id.clone(),b.id.clone()];
        {
            let mut cache=app.discovery().cache.lock().unwrap();
            for d in [a,b] { cache.insert(d.id.clone(),d); }
        }
        assert!(group_selection(&app,&ids,false).is_err());
        assert!(group_selection(&app,&ids,true).is_err());
    }
    #[tokio::test]
    async fn idle_pair_master_volume_updates_both_members_and_group() {
        let directory=tempfile::tempdir().unwrap();
        let app=AppHandle::new(directory.path().into(),|_,_|{}).unwrap();
        let a=route("020000000001","a","192.0.2.1",PAIR);
        let b=route("020000000002","b","192.0.2.2",PAIR);
        let ids=vec![a.id.clone(),b.id.clone()];
        let receivers=[a.receiver_id(),b.receiver_id()];
        {
            let mut cache=app.discovery().cache.lock().unwrap();
            for d in [a,b] { cache.insert(d.id.clone(),d); }
        }
        save_idle_pair_volume(app.clone(),ids.clone(),PAIR.into(),receivers.to_vec(),0.42).await.unwrap();
        assert!(save_idle_pair_volume(app.clone(),ids.clone(),PAIR.into(),
            vec![receivers[0].clone(),"hardware:020000000003".into()],0.8).await.is_err());
        assert!(save_idle_pair_volume(app.clone(),ids,OTHER.into(),receivers.to_vec(),0.8).await.is_err());
        for id in receivers.into_iter().chain(std::iter::once(format!("stereo:{PAIR}"))) {
            assert_eq!(get_receiver_preferences(app.clone(),id).unwrap().volume,0.42);
        }
        assert_eq!(get_receiver_preferences(app.clone(),format!("stereo:{PAIR}")).unwrap().volume,0.42);
    }
    #[tokio::test]
    async fn stereo_selection_persists_physical_members_and_is_mutually_exclusive_with_single() {
        let directory=tempfile::tempdir().unwrap();
        let app=AppHandle::new(directory.path().into(),|_,_|{}).unwrap();
        let a=route("020000000001","a","192.0.2.1",PAIR);
        let b=route("020000000002","b","192.0.2.2",PAIR);
        let ids=vec![a.id.clone(),b.id.clone()];
        let receivers=vec![a.receiver_id(),b.receiver_id()];
        {
            let mut cache=app.discovery().cache.lock().unwrap();
            for d in [a,b] { cache.insert(d.id.clone(),d); }
        }
        save_last_device(app.clone(),"192.0.2.3".into(),7000,"Example".into()).unwrap();
        save_last_stereo_pair(&app,ids.clone(),PAIR.into(),receivers.clone()).await.unwrap();
        assert!(get_last_device(app.clone()).unwrap().is_none());
        let saved=get_last_stereo_pair(&app).unwrap().unwrap();
        assert_eq!(saved.pair_id,PAIR);
        assert_eq!(saved.member_ids,receivers);
        assert!(save_last_stereo_pair(&app,ids.clone(),PAIR.into(),
            vec![receivers[0].clone(),"hardware:020000000003".into()]).await.is_err());
        assert!(save_last_stereo_pair(&app,ids.clone(),OTHER.into(),receivers.clone()).await.is_err());
        assert_eq!(get_last_stereo_pair(&app).unwrap().unwrap().pair_id,PAIR);
        save_last_device(app.clone(),"192.0.2.3".into(),7000,"Example".into()).unwrap();
        assert!(get_last_stereo_pair(&app).unwrap().is_none());
        save_last_stereo_pair(&app,ids,PAIR.into(),receivers).await.unwrap();
        clear_last_device(app.clone()).unwrap();
        assert!(get_last_stereo_pair(&app).unwrap().is_none());
        assert!(get_last_device(app).unwrap().is_none());
    }
    #[tokio::test]
    async fn confirmed_pair_survives_disconnect_missing_discovery_and_restart() {
        let directory = tempfile::tempdir().unwrap();
        let id = format!("local:020000000001:020000000002:{PAIR}");
        let key = format!("confirmed_homepod_pair:{id}");
        let app = AppHandle::new(directory.path().into(), |_, _| {}).unwrap();
        app.store().set(key.clone(), serde_json::Value::Bool(true)).unwrap();
        app.store().set("confirmed_homepod_pair:local:invalid", serde_json::Value::Bool(true)).unwrap();
        app.store().set(format!("confirmed_homepod_pair:local:020000000003:020000000004:{PAIR}"),
            serde_json::Value::Bool(false)).unwrap();
        clear_last_device(app.clone()).unwrap();
        stop_streaming(app.clone(), app.streaming()).await.unwrap();
        assert_eq!(app.confirmed_homepod_pairs().len(), 1);
        assert!(app.stereo_snapshot().unwrap().0.is_empty());
        drop(app);
        let reopened = AppHandle::new(directory.path().into(), |_, _| {}).unwrap();
        let pairs = reopened.confirmed_homepod_pairs();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].id, id);
        assert_eq!(pairs[0].member_ids, vec!["hardware:020000000001", "hardware:020000000002"]);
        assert!(reopened.stereo_snapshot().unwrap().0.is_empty());
        reopened.confirm_homepod_pair(id, false).await.unwrap();
        assert!(reopened.confirmed_homepod_pairs().is_empty());
        assert!(reopened.store().get(key).is_none());
    }

    #[tokio::test]
    async fn explicit_recheck_ignores_fresh_failed_probe_and_skips_standby() {
        let directory = tempfile::tempdir().unwrap();
        let app = AppHandle::new(directory.path().into(), |_, _| {}).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut device = route("020000000001", "a", "127.0.0.1", PAIR);
        device.port = listener.local_addr().unwrap().port();
        app.discovery().cache.lock().unwrap().insert(device.id.clone(), device.clone());
        app.discovery().group_info.lock().unwrap().insert(device.id.clone(),
            GroupObservation { route: device, at: Instant::now(), info: None });
        assert!(!app.refresh_homepod_group_metadata().await.unwrap());
        let background = app.clone();
        let task = tokio::spawn(async move { background.recheck_homepod_group_metadata().await });
        let (socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept()).await.unwrap().unwrap();
        drop(socket);
        task.await.unwrap().unwrap();
        let state = app.streaming();
        let generation = state.control.begin().generation;
        *state.standby.lock().unwrap() = Some(PendingResume {
            generation, targets: Vec::new(), latency_ms: 3000, group_mode: true, group_binding: None,
        });
        assert!(!tokio::time::timeout(Duration::from_secs(1), app.recheck_homepod_group_metadata()).await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn forget_all_removes_only_local_pair_confirmations() {
        let directory=tempfile::tempdir().unwrap();
        let app=AppHandle::new(directory.path().into(),|_,_|{}).unwrap();
        app.store().set("confirmed_homepod_pair:local:example",serde_json::Value::Bool(true)).unwrap();
        app.store().set("receiver:example",serde_json::json!({"volume":0.5})).unwrap();
        app.forget_all_homepod_pairs().await.unwrap();
        assert!(app.store().get("confirmed_homepod_pair:local:example").is_none());
        assert!(app.store().get("receiver:example").is_some());
    }
}
