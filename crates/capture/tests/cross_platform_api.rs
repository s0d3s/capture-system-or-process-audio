#![forbid(unsafe_code)]

use capture_system_or_process_audio::{
    AudioStream, ByteOrder, CapabilityError, CaptureManager, CaptureTarget, Channel, CombineMode,
    CombineResolution, DefaultDeviceMode, DefaultEndpointObserver, DefaultOutputObserver,
    Discovery, DiscoveryDedupe, DiscoveryFilter, DiscoveryOrder, DiscoveryQuery, DitherMode,
    Format, Layout, MixerConfig, OutputConverterConfig, Overflow, PartialReason, PermissionKind,
    PermissionPolicy, PlatformOs, SampleType, Stop, capture, capture_single,
    check_permission_kinds, check_permissions, check_request_permissions, discover, discover_query,
    open_stream, request, request_permissions, subscribe_discovery,
};
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn cross_platform_api_test_has_zero_cfg_attributes_and_forbids_unsafe() {
    let lib_src = include_str!("../src/lib.rs");
    assert!(
        lib_src.starts_with("#![forbid(unsafe_code)]"),
        "crates/capture/src/lib.rs must start with #![forbid(unsafe_code)]"
    );

    let self_src = include_str!("cross_platform_api.rs");
    assert!(
        self_src.starts_with("#![forbid(unsafe_code)]"),
        "cross_platform_api.rs must forbid unsafe code"
    );
    let outer_cfg = concat!("#[", "cfg");
    let inner_cfg = concat!("#![", "cfg");
    assert!(
        !self_src.contains(outer_cfg) && !self_src.contains(inner_cfg),
        "cross_platform_api.rs must contain 0 conditional compilation attributes"
    );
    for os_crate in [
        concat!("capture_system_or_process_audio_", "windows"),
        concat!("capture_system_or_process_audio_", "linux"),
        concat!("capture_system_or_process_audio_", "macos"),
    ] {
        assert!(
            !self_src.contains(os_crate),
            "cross_platform_api.rs must not import OS-specific crate {os_crate}"
        );
    }
}

#[test]
fn unified_facade_discovery_inspect_stream_manager_zero_alloc_hot_swap_and_drop()
-> Result<(), CapabilityError> {
    let disc = Discovery::new();
    assert!(!disc.is_watcher_running());

    let out_devs = disc.output_devices()?;
    assert!(
        !out_devs.is_empty(),
        "expected at least one output device on {:?}",
        PlatformOs::current()
    );
    let _in_devs = disc.input_devices()?;
    let default_out_id = disc.default_output_device_id()?;
    assert!(default_out_id.is_some());
    assert!(!disc.is_watcher_running());

    let snap = discover(DiscoveryFilter::all(false, false))?;
    assert!(!snap.targets.is_empty());

    let per_backend_q = DiscoveryQuery::default()
        .with_dedupe(DiscoveryDedupe::PerBackend)
        .with_order(DiscoveryOrder::BackendThenKind);
    let cat = discover_query(&per_backend_q)?;
    assert!(!cat.output_devices.is_empty());

    let sub = disc.subscribe_query(DiscoveryQuery::default(), 256)?;
    assert!(disc.is_watcher_running());
    let resnap = sub.resnapshot_catalog()?;
    assert!(!resnap.output_devices.is_empty());
    drop(sub);
    let wait_t0 = Instant::now();
    while disc.is_watcher_running() && wait_t0.elapsed() < Duration::from_millis(600) {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!disc.is_watcher_running());

    let sub2 = subscribe_discovery(DiscoveryQuery::default(), 128)?;
    assert!(!sub2.resnapshot_catalog()?.output_devices.is_empty());
    drop(sub2);

    let out_obs = DefaultOutputObserver::acquire();
    let cur_ep = out_obs.latest_endpoint_id();
    assert!(cur_ep.is_some());
    let _ = out_obs.changed_from(cur_ep.as_deref());
    let obs_allocs = allocation_counter::measure(|| {
        for _ in 0..200 {
            let _ = out_obs.changed_from(cur_ep.as_deref());
        }
    });
    assert_eq!(obs_allocs.count_total, 0);
    drop(out_obs);

    let t_follow = CaptureTarget::default_output(DefaultDeviceMode::Follow);
    let t_pin = CaptureTarget::default_output(DefaultDeviceMode::Pin);
    let first_dev_id = out_devs[0]
        .clean_device_id()
        .ok_or(CapabilityError::InvalidTarget)?
        .to_owned();
    let t_dev = CaptureTarget::device(first_dev_id.as_str())?;

    let pt_plan = request(vec![t_follow.clone()]).inspect()?;
    assert!(!pt_plan.uses_software_mixer);
    let mix_plan = request(vec![t_follow.clone(), t_dev.clone()]).inspect()?;
    assert!(mix_plan.uses_software_mixer);
    assert_eq!(mix_plan.combine_resolution, CombineResolution::CspaMixer);

    let all_perms = check_permissions(&[])?;
    assert_eq!(all_perms.os, PlatformOs::current());
    assert_eq!(all_perms.entries().len(), 3);
    assert_eq!(all_perms.microphone().kind, PermissionKind::Microphone);
    assert_eq!(all_perms.system_audio().kind, PermissionKind::SystemAudio);
    assert_eq!(
        all_perms.screen_recording().kind,
        PermissionKind::ScreenRecording
    );

    let out_req_check_only =
        request(vec![t_follow.clone()]).with_permission_policy(PermissionPolicy::CheckOnly);
    let out_perms = check_request_permissions(&out_req_check_only)?;
    assert!(out_perms.system_audio().required);
    assert!(!out_perms.microphone().required);
    assert!(!out_perms.has_denial());

    let mic_only_perms =
        check_permission_kinds(&[PermissionKind::Microphone], &Default::default())?;
    assert!(mic_only_perms.microphone().required);
    assert!(!mic_only_perms.system_audio().required);

    let req_out_perms =
        request_permissions(std::slice::from_ref(&t_follow), Duration::from_millis(500))?;
    assert!(!req_out_perms.has_denial());

    let mut stream = AudioStream::open(&t_pin, Overflow::DropOldest)?;
    assert!(stream.format().rate() >= 8_000);
    let s_bpf = stream.format().bytes_per_frame();
    let mut s_dst = vec![0u8; 128 * s_bpf];
    for _ in 0..2 {
        let _ = stream
            .read_into(&mut s_dst, 128, Duration::ZERO)
            .expect("warm AudioStream::read_into");
    }
    let stream_allocs = allocation_counter::measure(|| {
        for _ in 0..64 {
            let r = stream
                .read_into(&mut s_dst, 128, Duration::ZERO)
                .expect("steady AudioStream::read_into");
            if r.frames == 0 {
                assert_eq!(r.reason, PartialReason::WouldBlock);
            }
        }
    });
    assert_eq!(
        stream_allocs.count_total, 0,
        "AudioStream::read_into allocated {} times in steady state",
        stream_allocs.count_total
    );
    let stream_stop_t0 = Instant::now();
    stream.stop(Stop::Abort);
    assert!(stream.wait_cleanup(Duration::from_secs(2)));
    assert!(
        stream_stop_t0.elapsed() < Duration::from_millis(25),
        "expected < 25ms event-driven AudioStream::wait_cleanup, got {:?}",
        stream_stop_t0.elapsed()
    );

    let stream2 = open_stream(&t_pin, Overflow::DropOldest)?;
    stream2.stop(Stop::Abort);
    assert!(stream2.wait_cleanup(Duration::from_secs(2)));

    // PassThroughStage: single-target OutputConverter (16 kHz I16 + gain + silence_on_idle)
    // preserves PassThrough resolution, runs 0 steady-state allocations, and honors rational pacing.
    let i16_16k = Format::new(
        SampleType::I16,
        ByteOrder::Little,
        16_000,
        1,
        Layout::Known(std::sync::Arc::from([Channel::Mono])),
    )
    .map_err(|_| CapabilityError::UnsupportedFormat)?;
    let pt_conv_target = CaptureTarget::default_output(DefaultDeviceMode::Pin).with_gain(0.5)?;
    let pt_conv_req = request(vec![pt_conv_target])
        .with_output_converter(Some(OutputConverterConfig::new(i16_16k, DitherMode::None)))
        .with_mixer_config(MixerConfig {
            silence_on_idle: true,
            ..MixerConfig::default()
        });
    let pt_conv_plan = pt_conv_req.inspect()?;
    assert!(!pt_conv_plan.uses_software_mixer);
    let mut pt_conv_mgr = CaptureManager::open(pt_conv_req)?;
    assert!(!pt_conv_mgr.is_software_mix());
    assert_eq!(
        pt_conv_mgr
            .output_format()
            .ok_or(CapabilityError::UnsupportedFormat)?
            .rate(),
        16_000
    );
    let mut pt_i16_dst = [0u8; 160 * 2];
    for _ in 0..6 {
        let r = pt_conv_mgr
            .read_into(&mut pt_i16_dst, 160, Duration::from_millis(40))
            .expect("warm PassThroughStage::read_into");
        if r.reason == PartialReason::Boundary {
            assert_eq!(
                r.control.as_ref().map(|c| c.format.rate()),
                Some(16_000),
                "PassThroughStage boundary control must report converted output format"
            );
        } else {
            assert!(r.frames > 0);
        }
    }
    let mut pt_total_frames = 0usize;
    let pt_stage_allocs = allocation_counter::measure(|| {
        for _ in 0..32 {
            let r = pt_conv_mgr
                .read_into(&mut pt_i16_dst, 160, Duration::from_millis(40))
                .expect("steady PassThroughStage::read_into");
            if r.reason != PartialReason::Boundary {
                assert!(r.frames > 0 && r.frames <= 160);
                pt_total_frames += r.frames;
            }
        }
    });
    assert!(pt_total_frames >= 160 * 16);
    assert_eq!(
        pt_stage_allocs.count_total, 0,
        "PassThroughStage::read_into allocated {} times in steady state",
        pt_stage_allocs.count_total
    );
    let pt_stop_t0 = Instant::now();
    pt_conv_mgr.stop(Stop::Abort);
    assert!(pt_conv_mgr.wait_cleanup(Duration::from_secs(2)));
    assert!(
        pt_stop_t0.elapsed() < Duration::from_millis(25),
        "expected < 25ms event-driven PassThroughStage::wait_cleanup, got {:?}",
        pt_stop_t0.elapsed()
    );

    let mixer_cfg = MixerConfig {
        silence_on_idle: true,
        ..MixerConfig::default()
    };
    let mix_req = request(vec![t_follow.clone()])
        .with_combine_mode(CombineMode::CspaMixer)
        .with_mixer_config(mixer_cfg);
    let mut mgr = CaptureManager::open(mix_req)?;
    assert!(mgr.is_software_mix());

    let m_bpf = mgr
        .output_format()
        .ok_or(CapabilityError::UnsupportedFormat)?
        .bytes_per_frame();
    let mut m_dst = vec![0u8; 240 * m_bpf];
    for _ in 0..4 {
        let r = mgr
            .read_into(&mut m_dst, 240, Duration::from_millis(40))
            .expect("warm CaptureManager::read_into");
        assert_eq!(r.frames, 240);
    }

    let mut saw_zero_would_block = false;
    let mgr_allocs = allocation_counter::measure(|| {
        for _ in 0..32 {
            let r0 = mgr
                .read_into(&mut m_dst, 240, Duration::ZERO)
                .expect("nonblocking CaptureManager::read_into");
            if r0.frames == 0 {
                assert_eq!(r0.reason, PartialReason::WouldBlock);
                saw_zero_would_block = true;
            } else {
                assert_eq!(r0.frames, 240);
            }
        }
        for _ in 0..32 {
            let r = mgr
                .read_into(&mut m_dst, 240, Duration::from_millis(40))
                .expect("steady CaptureManager::read_into");
            assert_eq!(r.frames, 240);
        }
    });
    let _ = saw_zero_would_block;
    assert_eq!(
        mgr_allocs.count_total, 0,
        "CaptureManager::read_into allocated {} times in steady state",
        mgr_allocs.count_total
    );

    let seg2 = mgr.update_targets(vec![t_follow.clone(), t_dev])?;
    assert!(seg2 >= 2);
    assert_eq!(mgr.targets().len(), 2);
    assert_eq!(mgr.input_handles().len(), 2);
    let m_bpf2 = mgr
        .output_format()
        .ok_or(CapabilityError::UnsupportedFormat)?
        .bytes_per_frame();
    if m_dst.len() < 240 * m_bpf2 {
        m_dst.resize(240 * m_bpf2, 0);
    }
    for _ in 0..6 {
        let r = mgr
            .read_into(&mut m_dst, 240, Duration::from_millis(40))
            .expect("post-swap warm CaptureManager::read_into");
        if r.reason != PartialReason::Boundary {
            assert_eq!(r.frames, 240);
        }
    }
    let swap_allocs = allocation_counter::measure(|| {
        for _ in 0..16 {
            let r0 = mgr
                .read_into(&mut m_dst, 240, Duration::ZERO)
                .expect("post-swap nonblocking CaptureManager::read_into");
            if r0.frames == 0 {
                assert_eq!(r0.reason, PartialReason::WouldBlock);
            } else {
                assert_eq!(r0.frames, 240);
            }
        }
        for _ in 0..16 {
            let r = mgr
                .read_into(&mut m_dst, 240, Duration::from_millis(40))
                .expect("post-swap steady CaptureManager::read_into");
            assert_eq!(r.frames, 240);
        }
    });
    assert_eq!(
        swap_allocs.count_total, 0,
        "post-swap CaptureManager::read_into allocated {} times in steady state",
        swap_allocs.count_total
    );

    let seg3 = mgr.update_targets(vec![t_pin.clone()])?;
    assert!(seg3 > seg2);
    assert_eq!(mgr.targets().len(), 1);

    let drop_t0 = Instant::now();
    drop(mgr);
    let drop_ms = drop_t0.elapsed().as_millis() as u64;
    assert!(
        drop_ms <= 2_000,
        "CaptureManager Drop exceeded 2000ms budget ({drop_ms}ms)"
    );

    let pt1 = capture_single(t_pin.clone())?;
    assert!(!pt1.is_software_mix());
    drop(pt1);

    let pt2 = capture(vec![t_follow.clone()])?;
    assert!(!pt2.is_software_mix());
    drop(pt2);

    // Stop::Drain on both PassThroughStage and CspaMixer (with 16 kHz I16 OutputConverter and
    // silence_on_idle = true) flushes finite tail frames and terminates cleanly at Eof without
    // synthesizing unbounded post-stop silence.
    let drain_fmt = Format::new(
        SampleType::I16,
        ByteOrder::Little,
        16_000,
        1,
        Layout::Known(std::sync::Arc::from([Channel::Mono])),
    )
    .map_err(|_| CapabilityError::UnsupportedFormat)?;
    let drain_mixer_cfg = MixerConfig {
        silence_on_idle: true,
        idle_grace_ns: 30_000_000,
        ..MixerConfig::default()
    };
    for use_mixer in [false, true] {
        let mut req_builder = request(vec![t_pin.clone()])
            .with_output_converter(Some(OutputConverterConfig::new(
                drain_fmt.clone(),
                DitherMode::None,
            )))
            .with_mixer_config(drain_mixer_cfg);
        if use_mixer {
            req_builder = req_builder.with_combine_mode(CombineMode::CspaMixer);
        }
        let mut drain_mgr = CaptureManager::open(req_builder)?;
        assert_eq!(drain_mgr.is_software_mix(), use_mixer);
        let mut drain_dst = [0u8; 160 * 2];
        for _ in 0..4 {
            let r = drain_mgr
                .read_into(&mut drain_dst, 160, Duration::from_millis(50))
                .expect("pre-drain read_into");
            if r.reason != PartialReason::Boundary {
                assert!(r.frames > 0);
            }
        }
        assert!(drain_mgr.last_block_metadata().is_some());
        drain_mgr.stop(Stop::Drain);
        let drain_deadline = Instant::now() + Duration::from_millis(500);
        let mut reached_eof = false;
        while Instant::now() < drain_deadline {
            let r = drain_mgr
                .read_into(&mut drain_dst, 160, Duration::from_millis(50))
                .expect("post-Stop::Drain read_into");
            if r.reason == PartialReason::Eof {
                reached_eof = true;
                break;
            }
        }
        assert!(
            reached_eof,
            "Stop::Drain did not reach PartialReason::Eof within 500ms (use_mixer={use_mixer})"
        );
        assert!(drain_mgr.wait_cleanup(Duration::from_secs(2)));
    }

    println!(
        "{{\"event\":\"cross-platform-api\",\"os\":\"{:?}\",\"output_devices\":{},\"steady_state_obs_allocs\":{},\"steady_state_stream_read_into_allocs\":{},\"steady_state_mgr_read_into_allocs\":{},\"post_swap_mgr_read_into_allocs\":{},\"drop_cleanup_ms\":{},\"zero_cfg_verified\":true,\"pass\":true}}",
        PlatformOs::current(),
        out_devs.len(),
        obs_allocs.count_total,
        stream_allocs.count_total,
        mgr_allocs.count_total,
        swap_allocs.count_total,
        drop_ms
    );
    Ok(())
}
