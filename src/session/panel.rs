use super::*;
mod nvml;
#[derive(Default)]
pub(super) struct PanelStats {
    sample: Option<(Instant, HashMap<Vec<u8>, (u8, u64, u64)>)>,
    monitor: Option<Arc<nvml::Monitor>>,
    pub(super) vr_codec: Option<VideoCodecConfig>,
}

impl PeerSession {
    pub(super) fn publish_stream_statistics(&mut self) -> anyhow::Result<()> {
        use crate::proto::ps_rpc::pico_connect::VideoStreamStatisticData;
        let now = Instant::now();
        if !self.app_connected || (self.active_vr.is_none() && self.active_desktop.is_empty()) {
            self.panel.sample = None;
            self.panel.monitor = None;
            return Ok(());
        }
        if self.panel.sample.is_none() {
            self.panel.monitor = nvml::Monitor::for_sole_nvidia_gpu();
        }
        let encoder_nvml = self.panel.monitor.as_ref().and_then(|m| m.snapshot());
        let encoder_nvml = encoder_nvml.as_ref();
        let current: HashMap<_, _> = self
            .video_tx_channels
            .iter()
            .filter_map(|(id, (ch, _))| {
                let ch = ch.load(Ordering::Relaxed);
                if ch == 0 {
                    return None;
                }
                let (frames, bytes) = self.sender.video_counts(ch);
                Some((id.clone(), (ch, frames, bytes)))
            })
            .collect();
        let Some((previous_at, previous)) = self.panel.sample.replace((now, current.clone()))
        else {
            return Ok(());
        };
        let seconds = now.saturating_duration_since(previous_at).as_secs_f64();
        if seconds < 0.25 || seconds > 5.0 {
            return Ok(());
        }
        let mut reports = Vec::new();
        for (id, (ch, frames, bytes)) in current {
            let Some(&(old_ch, old_frames, old_bytes)) = previous.get(&id) else {
                continue;
            };
            if old_ch != ch {
                continue;
            }
            let (fps, kbps) = sampled_video_rate(old_frames, old_bytes, frames, bytes, seconds);
            let (description, codec) = if let Some((name, stream)) = self
                .desktop_video_streams
                .iter()
                .find(|(_, v)| v.stream_id == id)
            {
                (
                    format!("Desktop {name}"),
                    stream.video_codec_config.as_ref(),
                )
            } else if let Some(i) = self.vr_video_stream_ids.iter().position(|v| v == &id) {
                (format!("VR eye {}", i + 1), self.panel.vr_codec.as_ref())
            } else {
                (format!("Video channel {ch}"), None)
            };
            let mut report = VideoStreamStatisticData {
                description: description.into_bytes(),
                frame_rate: fps,
                bitrate_kbps: kbps,
                ..Default::default()
            };
            apply_stream_codec_statistics(&mut report, codec);
            reports.push(report);
        }
        reports.sort_by(|a, b| a.description.cmp(&b.description));
        if reports.is_empty() {
            return Ok(());
        }
        let payload = UpdateStreamingStatisticsEvent {
            timestamp_ms: now_ms(),
            auto_bitrate: self.cfg.auto_bitrate,
            enable_interpolated_frame: self.cfg.asw_enabled,
            use_wire_network_flag: self.sender.is_usb() || is_wired(self.sender.local_addr),
            power_cable_plug_flag: host_ac_power_connected(),
            video_stream_stats: reports,
            gpu_total_usage: encoder_nvml.and_then(|g| g.gpu_percent).unwrap_or(0) as i32,
            gpu_encode_usage: encoder_nvml.and_then(|g| g.encoder_percent).unwrap_or(0) as i32,
            gpu_memory_usage: encoder_nvml.and_then(|g| g.vram_percent).unwrap_or(0) as i32,
            gpu_device_type: encoder_nvml.map(|g| g.name.clone()).unwrap_or_default(),
            ..Default::default()
        };
        // APK ProcessPeerUpdateStreamingStatisticsEvent is the verified network handler.
        // UpdatePerformancePanelDataEvent is handled by a local client interface instead.
        if let Some(ch) = self.remote_switch_channel {
            let em = make_event_message(event_types::UPDATE_STREAMING_STATISTICS, &payload);
            let _ = self
                .sender
                .try_send_ctrl(ch, Bytes::from(em.encode_to_vec()))?;
        }
        Ok(())
    }
}
use std::net::SocketAddr;
fn wired_interfaces() -> impl Iterator<Item = if_addrs::Interface> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| {
            let sys = std::path::Path::new("/sys/class/net").join(&i.name);
            !i.is_loopback()
                && !sys.join("wireless").exists()
                && !sys.join("phy80211").exists()
                && std::fs::read_to_string(sys.join("type")).is_ok_and(|s| s.trim() == "1")
        })
}

pub(crate) fn is_wired(local: Option<SocketAddr>) -> bool {
    local.is_some_and(|addr| wired_interfaces().any(|i| i.ip() == addr.ip().to_canonical()))
}
fn apply_stream_codec_statistics(
    report: &mut crate::proto::ps_rpc::pico_connect::VideoStreamStatisticData,
    codec: Option<&VideoCodecConfig>,
) {
    if let Some(codec) = codec {
        report.width = i64::from(codec.width.max(0));
        report.height = i64::from(codec.height.max(0));
        report.video_codec_type = codec.video_codec_type;
    }
}

#[cfg(test)]
#[test]
fn sdk_1067_statistics_use_negotiated_coded_size_and_codec() {
    let mut report = crate::proto::ps_rpc::pico_connect::VideoStreamStatisticData {
        frame_rate: 83,
        bitrate_kbps: 29100,
        ..Default::default()
    };
    apply_stream_codec_statistics(&mut report, None);
    assert_eq!(
        (report.width, report.height, report.video_codec_type),
        (0, 0, 0)
    );
    apply_stream_codec_statistics(
        &mut report,
        Some(&VideoCodecConfig {
            width: 1216,
            height: 1920,
            video_codec_type: VideoCodecType::KH265 as i32,
            fps: 90,
            ..Default::default()
        }),
    );
    assert_eq!((report.width, report.height), (1216, 1920));
    assert_eq!(report.video_codec_type, VideoCodecType::KH265 as i32);
    assert_eq!((report.frame_rate, report.bitrate_kbps), (83, 29100));
    assert_eq!(report.total_delay, 0);
}

fn sampled_video_rate(
    old_frames: u64,
    old_bytes: u64,
    frames: u64,
    bytes: u64,
    seconds: f64,
) -> (i64, i64) {
    if !seconds.is_finite() || seconds <= 0.0 {
        return (0, 0);
    }
    (
        (frames.saturating_sub(old_frames) as f64 / seconds).round() as i64,
        (bytes.saturating_sub(old_bytes) as f64 * 0.008 / seconds).round() as i64,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PowerSupplyEntry {
    kind: String,
    scope: String,
    online: Option<bool>,
}

fn classify_ac_power(entries: &[PowerSupplyEntry]) -> bool {
    let mut has_system_battery = false;
    for e in entries {
        if e.scope.eq_ignore_ascii_case("Device") {
            continue;
        }
        if matches!(
            e.kind.as_str(),
            "Mains" | "USB" | "USB_DCP" | "USB_CDP" | "USB_ACA" | "USB_C" | "USB_PD" | "USB_PD_DRP"
        ) {
            if e.online == Some(true) {
                return true;
            }
        } else if e.kind.eq_ignore_ascii_case("Battery") {
            has_system_battery = true;
        }
    }
    !has_system_battery
}

#[cfg(target_os = "linux")]
fn host_ac_power_connected() -> bool {
    let Ok(rd) = std::fs::read_dir("/sys/class/power_supply") else {
        return true;
    };
    let mut entries = Vec::new();
    for item in rd.flatten() {
        let p = item.path();
        let kind = std::fs::read_to_string(p.join("type"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        if kind.is_empty() {
            continue;
        }
        let scope = std::fs::read_to_string(p.join("scope"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let online = std::fs::read_to_string(p.join("online"))
            .ok()
            .and_then(|s| match s.trim() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            });
        entries.push(PowerSupplyEntry {
            kind,
            scope,
            online,
        });
    }
    classify_ac_power(&entries)
}

#[cfg(not(target_os = "linux"))]
fn host_ac_power_connected() -> bool {
    true
}

#[cfg(test)]
#[test]
fn measured_video_rate_is_delta_not_configured_target() {
    assert_eq!(
        sampled_video_rate(100, 1000, 190, 15_001_000, 1.0),
        (90, 120000)
    );
    assert_eq!(sampled_video_rate(100, 1000, 100, 1000, 1.0), (0, 0));
    assert_eq!(sampled_video_rate(100, 1000, 1, 1, 1.0), (0, 0));
}

#[cfg(test)]
#[test]
fn ac_power_classification_distinguishes_mains_battery_and_peripherals() {
    let e = |kind: &str, scope: &str, online: Option<bool>| PowerSupplyEntry {
        kind: kind.into(),
        scope: scope.into(),
        online,
    };
    // Desktop PC with no system battery (only a wireless mouse battery)
    assert!(classify_ac_power(&[e("Battery", "Device", Some(true))]));
    assert!(classify_ac_power(&[]));
    // Laptop on AC power
    assert!(classify_ac_power(&[
        e("Mains", "", Some(true)),
        e("Battery", "System", None),
        e("Battery", "Device", Some(true)),
    ]));
    // Laptop on battery power
    assert!(!classify_ac_power(&[
        e("Mains", "", Some(false)),
        e("Battery", "System", None),
        e("Battery", "Device", Some(true)),
    ]));
}

#[cfg(test)]
#[tokio::test]
async fn publishes_measured_vr_stats_on_remote_control_channel() {
    let (ctrl, mut rx) = mpsc::channel(1);
    let (video, _video_rx) = mpsc::channel(1);
    let tx = PeerSender::new(ctrl, video, "test".into(), false);
    let mut session = PeerSession::new(ServerConfig::default(), tx.clone(), VrTrackingHub::new());
    session.app_connected = true;
    session.remote_switch_channel = Some(7);
    session.active_vr = Some(ActiveStreamGroup {
        stop_tx: watch::channel(false).0,
        channels: vec![3],
    });
    let id = b"left_eye".to_vec();
    session.vr_video_stream_ids.push(id.clone());
    session
        .video_tx_channels
        .insert(id.clone(), (Arc::new(AtomicU8::new(3)), mpsc::channel(1).0));
    session.panel.sample = Some((
        Instant::now() - Duration::from_secs(1),
        HashMap::from([(id, (3, 0, 0))]),
    ));
    assert!(tx.try_send_video(3, Bytes::from(vec![0; 1000])));
    assert!(!tx.try_send_video(3, Bytes::from(vec![0; 1000])));
    session.publish_stream_statistics().unwrap();
    let packet = rx.try_recv().unwrap();
    assert_eq!(packet.channel, 7);
    let event = crate::proto::ps_rpc::EventMessage::decode(packet.payload).unwrap();
    assert_eq!(
        event.event_type,
        event_types::UPDATE_STREAMING_STATISTICS.as_bytes()
    );
    let stats = UpdateStreamingStatisticsEvent::decode(event.contents.as_slice()).unwrap();
    let stream = &stats.video_stream_stats[0];
    assert_eq!(stream.description, b"VR eye 1");
    assert_eq!((stream.frame_rate, stream.bitrate_kbps), (1, 8));
}
