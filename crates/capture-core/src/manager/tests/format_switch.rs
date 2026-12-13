use super::*;
use crate::{
    ordering::{Offer, Overflow},
    schema::MixerConfig,
};
use std::sync::atomic::AtomicU64;

#[test]
fn passthrough_stage_rate_and_channel_switches_rebuild_pool_within_single_budget() {
    let fmt_48k_2ch = Arc::new(
        Format::new(
            SampleType::F32,
            ByteOrder::Little,
            48_000,
            2,
            Layout::Known(Arc::from([Channel::FrontLeft, Channel::FrontRight])),
        )
        .unwrap(),
    );
    let fmt_44k_2ch = Arc::new(
        Format::new(
            SampleType::F32,
            ByteOrder::Little,
            44_100,
            2,
            Layout::Known(Arc::from([Channel::FrontLeft, Channel::FrontRight])),
        )
        .unwrap(),
    );
    let fmt_96k_2ch = Arc::new(
        Format::new(
            SampleType::F32,
            ByteOrder::Little,
            96_000,
            2,
            Layout::Known(Arc::from([Channel::FrontLeft, Channel::FrontRight])),
        )
        .unwrap(),
    );
    let fmt_48k_1ch = Arc::new(
        Format::new(
            SampleType::F32,
            ByteOrder::Little,
            48_000,
            1,
            Layout::Known(Arc::from([Channel::Mono])),
        )
        .unwrap(),
    );
    let fmt_48k_6ch = Arc::new(
        Format::new(
            SampleType::F32,
            ByteOrder::Little,
            48_000,
            6,
            Layout::Unknown,
        )
        .unwrap(),
    );
    let fmt_48k_8ch = Arc::new(
        Format::new(
            SampleType::F32,
            ByteOrder::Little,
            48_000,
            8,
            Layout::Unknown,
        )
        .unwrap(),
    );

    // Tight budget sized strictly for a single 6-channel `out_pool` (`4 * 512 * 24 = 49,152 B`).
    // Without releasing the old pool reservation before reserving the new pool, switching
    // `2ch -> 6ch` (`16,384 + 49,152 = 65,536 B`) or `6ch -> 2ch` would fail with `Capacity`.
    let max_frames = 512usize;
    let out_slots = 4usize;
    let max_6ch_pool_bytes = out_slots * max_frames * fmt_48k_6ch.bytes_per_frame();
    let tight_stage_budget = StorageBudget::new(4, max_6ch_pool_bytes).unwrap();
    let stream_budget = StorageBudget::new(8, 8 * 1024 * 1024).unwrap();

    let target = CaptureTarget::process(ROOT, ProcessScope::Exact, OnRootExit::Stop)
        .unwrap()
        .with_gain(0.5)
        .unwrap();
    let req = CaptureRequest::single(target).with_mixer_config(MixerConfig {
        output_queue_slots: out_slots,
        clamp_f32: true,
        silence_on_idle: false,
        ..MixerConfig::default()
    });
    let mut pt =
        PassThroughStage::new(&req, fmt_48k_2ch.clone(), max_frames, &tight_stage_budget).unwrap();
    assert_eq!(
        tight_stage_budget.reserved_bytes(),
        out_slots * max_frames * fmt_48k_2ch.bytes_per_frame()
    );

    let now_shared = Arc::new(AtomicU64::new(5_000_000));
    let mut clock = MockClock(Arc::clone(&now_shared));
    let cancel = Cancellation::default();

    for next_fmt in [
        fmt_44k_2ch,
        fmt_96k_2ch,
        fmt_48k_1ch,
        fmt_48k_6ch.clone(),
        fmt_48k_2ch.clone(),
    ] {
        let (mut prod, ready, mut stream) = pooled_stream(&stream_budget, &next_fmt, 4, max_frames);
        pt.reset_for_stream(next_fmt.clone(), &ready).unwrap();
        assert_eq!(pt.output_format(), &next_fmt);
        assert_eq!(
            tight_stage_budget.reserved_bytes(),
            out_slots * max_frames * next_fmt.bytes_per_frame()
        );

        let pkt_frames = 120usize;
        let ch = usize::from(next_fmt.channels());
        let mut in_bytes = Vec::with_capacity(pkt_frames * next_fmt.bytes_per_frame());
        for f in 0..pkt_frames {
            for c in 0..ch {
                let v = 0.5_f32 + ((f * ch + c) as f32) * 1e-4;
                in_bytes.extend_from_slice(&v.to_le_bytes());
            }
        }
        assert!(matches!(
            prod.offer(
                &in_bytes,
                Header {
                    sequence: 1,
                    segment: 1,
                    generation: 1,
                    frames: pkt_frames,
                    sample_position: None,
                    timestamp: None,
                },
                Overflow::Fail,
            ),
            Offer::Queued
        ));
        ready.notify();

        let (owned_res, _) = pt
            .read_owned_with_clock(
                Some(&mut stream),
                pkt_frames,
                CallerWait::Zero,
                &cancel,
                &mut clock,
                1,
                None,
            )
            .unwrap();
        assert_eq!(owned_res.frames, pkt_frames);
        assert_eq!(owned_res.chunks.len(), 1);
        // Critical check: emitted `OwnedBlock::format()` must match `next_fmt`, never a stale rate/channel!
        assert_eq!(owned_res.chunks[0].block.format(), next_fmt.as_ref());
        let first_sample =
            f32::from_le_bytes(owned_res.chunks[0].bytes()[0..4].try_into().unwrap());
        assert!((first_sample - 0.25_f32).abs() <= 1e-6);
    }

    // A retained block pins the old generation until the caller releases it.
    let mut meta = MixedBlockMetadata::default();
    pt.stage.process_raw_bytes(&[0; 16], &mut meta, 0).unwrap();
    let (retained, _) = pt.stage.finish_owned(2, 1, meta).unwrap();
    assert_eq!(
        pt.stage.reset_for_input_format(fmt_48k_6ch.clone()),
        Err(ManagerError::Capacity)
    );
    assert_eq!(retained.chunks[0].block.format(), fmt_48k_2ch.as_ref());
    assert!(pt.stage.has_pending_real_output());
    drop(retained);
    pt.stage.reset_for_input_format(fmt_48k_6ch).unwrap();
    assert_eq!(tight_stage_budget.reserved_bytes(), max_6ch_pool_bytes);
    pt.stage
        .reset_for_input_format(fmt_48k_2ch.clone())
        .unwrap();

    let ready_8ch = Arc::new(ReadySignal::new());
    assert_eq!(
        pt.reset_for_stream(fmt_48k_8ch, &ready_8ch),
        Err(ManagerError::Capacity)
    );
    assert_eq!(pt.output_format(), &fmt_48k_2ch);
    assert_eq!(
        tight_stage_budget.reserved_bytes(),
        out_slots * max_frames * fmt_48k_2ch.bytes_per_frame()
    );
}

#[test]
fn rejected_upsampling_preserves_identity_converter() {
    let format = |rate| {
        Arc::new(
            Format::new(
                SampleType::F32,
                ByteOrder::Little,
                rate,
                1,
                Layout::Known(Arc::from([Channel::Mono])),
            )
            .unwrap(),
        )
    };
    let original = format(48000);
    let budget = StorageBudget::new(1, 2 * 480 * 4).unwrap();
    let mut stage = OutputStage::new(
        OutputStageConfig {
            input_format: original.clone(),
            output_converter: Some(OutputConverterConfig::new(
                (*original).clone(),
                DitherMode::None,
            )),
            gain: 1.0,
            clamp_f32: false,
            silence_on_idle: false,
            idle_grace_ns: 0,
            output_queue_slots: 2,
            quantum_frames: 480,
            max_frames_per_block: 480,
        },
        &budget,
    )
    .unwrap();
    assert_eq!(
        stage.reset_for_input_format(format(16000)),
        Err(ManagerError::Capacity)
    );
    let bytes = 0.75f32.to_le_bytes();
    assert_eq!(
        stage
            .process_raw_bytes(&bytes, &mut MixedBlockMetadata::default(), 0)
            .unwrap(),
        1
    );
    assert_eq!(stage.out_bytes(), bytes);
}
