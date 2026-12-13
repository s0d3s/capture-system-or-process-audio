use super::*;
use crate::{
    ordering::{self, Offer, Overflow},
    schema::MixerConfig,
};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

fn stereo_format() -> Arc<Format> {
    Arc::new(
        Format::new(
            SampleType::F32,
            ByteOrder::Little,
            48_000,
            2,
            Layout::Known(Arc::from([Channel::FrontLeft, Channel::FrontRight])),
        )
        .unwrap(),
    )
}

#[test]
fn passthrough_exact_read_preserves_remainders_and_boundary() {
    let budget = StorageBudget::new(8, 8 * 1024 * 1024).unwrap();
    let stereo_48k = stereo_format();
    let (mut prod, ready, mut stream) = pooled_stream(&budget, &stereo_48k, 16, 2048);
    let t_proc = CaptureTarget::process(ROOT, ProcessScope::Tree, OnRootExit::Stop).unwrap();
    let req = CaptureRequest::single(t_proc).with_mixer_config(MixerConfig {
        silence_on_idle: false,
        ..MixerConfig::default()
    });
    let mut pt = PassThroughStage::new(&req, stereo_48k.clone(), 480, &budget).unwrap();
    pt.bind_stream_ready(&ready).unwrap();

    let now_shared = Arc::new(AtomicU64::new(10_000_000));
    let mut clock = MockClock(Arc::clone(&now_shared));
    let cancel = Cancellation::default();
    let mut seq = 0u64;
    let offer_ramp = |prod: &mut ordering::Producer,
                      ready: &ReadySignal,
                      seq: &mut u64,
                      generation: u64,
                      segment: u64,
                      start_frame: usize,
                      frames: usize| {
        *seq += 1;
        let mut bytes = Vec::with_capacity(frames * 8);
        for i in 0..frames {
            let s = ((start_frame + i) as f32) / 16_384.0;
            bytes.extend_from_slice(&s.to_le_bytes());
            bytes.extend_from_slice(&(-s).to_le_bytes());
        }
        let offer = prod.offer(
            &bytes,
            Header {
                sequence: *seq,
                segment,
                generation,
                frames,
                sample_position: None,
                timestamp: None,
            },
            Overflow::Fail,
        );
        assert!(matches!(offer, Offer::Queued));
        ready.notify();
    };

    // 1. Four 256-frame packets fill a 960-frame exact block in 1 single `read_into` call
    //    and leave 64 remainder frames seamlessly stitched into the next partial/complete read.
    for q in 0..4usize {
        offer_ramp(&mut prod, &ready, &mut seq, 1, 1, q * 256, 256);
    }
    let mut dst_960 = [0u8; 960 * 8];
    let (r1, m1) = pt
        .read_into_with_clock(
            Some(&mut stream),
            &mut dst_960,
            960,
            CallerWait::Bounded(Duration::from_millis(50)),
            &cancel,
            &mut clock,
            1,
            None,
        )
        .unwrap();
    assert_eq!(r1.frames, 960);
    assert_eq!(r1.reason, PartialReason::Complete);
    assert_eq!(r1.first_packet.unwrap().output_offset, 0);
    assert_eq!(r1.last_packet.unwrap().output_offset, 768);
    assert_eq!(r1.last_packet.unwrap().frames, 192);
    assert!(!m1.synthesized_silence);
    for i in 0..960usize {
        let l = f32::from_le_bytes(dst_960[i * 8..i * 8 + 4].try_into().unwrap());
        let expected = (i as f32) / 16_384.0;
        assert!(
            (l - expected).abs() <= 1e-7,
            "frame {i} seam mismatch: {l} vs {expected}"
        );
    }

    // Remaining 64 frames + WouldBlock on non-blocking read preserves the 64-frame prefix.
    let (r_rem, _) = pt
        .read_into_with_clock(
            Some(&mut stream),
            &mut dst_960,
            960,
            CallerWait::Zero,
            &cancel,
            &mut clock,
            1,
            None,
        )
        .unwrap();
    assert_eq!(r_rem.frames, 64);
    assert_eq!(r_rem.reason, PartialReason::WouldBlock);
    let l_64 = f32::from_le_bytes(dst_960[0..4].try_into().unwrap());
    assert!((l_64 - (960.0 / 16_384.0)).abs() <= 1e-7);

    // 2. Stream boundary (`reconfigure`) after 480 frames returns `(480, Boundary)` with `control.is_some()`,
    //    never discarding the copied prefix or dropping the boundary control!
    offer_ramp(&mut prod, &ready, &mut seq, 1, 1, 1024, 480);
    seq += 1;
    let gen2 = prod.prepare_format(seq, 2, stereo_48k.clone(), 8).unwrap();
    offer_ramp(&mut prod, &ready, &mut seq, gen2, 2, 1504, 480);
    let (r_bnd, _) = pt
        .read_into_with_clock(
            Some(&mut stream),
            &mut dst_960,
            960,
            CallerWait::Zero,
            &cancel,
            &mut clock,
            1,
            None,
        )
        .unwrap();
    assert_eq!(r_bnd.frames, 480);
    assert_eq!(r_bnd.reason, PartialReason::Boundary);
    assert!(r_bnd.control.is_some());

    // Drain the generation-2 packet cleanly (`480` frames + `WouldBlock`).
    let (r_g2, _) = pt
        .read_into_with_clock(
            Some(&mut stream),
            &mut dst_960,
            960,
            CallerWait::Zero,
            &cancel,
            &mut clock,
            1,
            None,
        )
        .unwrap();
    assert_eq!(r_g2.frames, 480);
    assert_eq!(r_g2.reason, PartialReason::WouldBlock);
}

#[test]
fn mixed_exact_read_accumulates_without_allocating() {
    let stereo_48k = stereo_format();
    let mut dst_960 = [0u8; 960 * 8];
    let t_proc = CaptureTarget::process(ROOT, ProcessScope::Tree, OnRootExit::Stop).unwrap();
    let now_shared = Arc::new(AtomicU64::new(10_000_000));
    let mut clock = MockClock(Arc::clone(&now_shared));
    let cancel = Cancellation::default();
    let t_other = CaptureTarget::process(CHILD, ProcessScope::Exact, OnRootExit::Stop).unwrap();
    let mix_req = CaptureRequest::new(vec![t_proc, t_other]).with_mixer_config(MixerConfig {
        silence_on_idle: false,
        ..MixerConfig::default()
    });
    let mut multi = MultiInputManager::new_heterogeneous(
        mix_req,
        vec![
            (BackendId::PipeWire, stereo_48k.clone()),
            (BackendId::PipeWire, stereo_48k),
        ],
        480,
        1024,
    )
    .unwrap();
    let mut raw_480 = vec![0u8; 480 * 8];
    for i in 0..480usize {
        let v = (0.125_f32 + (i as f32) * 1e-4).to_le_bytes();
        raw_480[i * 8..i * 8 + 4].copy_from_slice(&v);
        raw_480[i * 8 + 4..i * 8 + 8].copy_from_slice(&v);
    }

    // Warmup 1 full 960-frame block:
    for q in 0..2u64 {
        let t_ns = (q + 1) * 10_000_000;
        multi.push_raw_input_bytes(0, &raw_480, None, t_ns).unwrap();
        multi.push_raw_input_bytes(1, &raw_480, None, t_ns).unwrap();
    }
    now_shared.store(25_000_000, Relaxed);
    let (warm_r, _) = multi
        .schedule_mixed_into_with_clock(
            &mut dst_960,
            960,
            CallerWait::Bounded(Duration::from_millis(50)),
            &cancel,
            &mut clock,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(warm_r.frames, 960);
    assert_eq!(warm_r.reason, PartialReason::Complete);

    for i in 0..2 {
        multi
            .push_raw_input_bytes(i, &raw_480, None, 30_000_000)
            .unwrap();
    }
    now_shared.store(35_000_000, Relaxed);
    let (partial, meta) = multi
        .schedule_mixed_into_with_clock(
            &mut dst_960,
            960,
            CallerWait::Zero,
            &cancel,
            &mut clock,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(partial.frames, 480);
    assert_eq!(partial.reason, PartialReason::WouldBlock);
    assert_eq!(meta.contributing_mask, 3);
    assert_eq!(multi.last_block_metadata(), Some(meta));

    let mut step_idx = 3u64;
    let allocs = allocation_counter::measure(|| {
        for _ in 0..32usize {
            for _ in 0..2usize {
                step_idx += 1;
                let t_ns = step_idx * 10_000_000;
                multi.push_raw_input_bytes(0, &raw_480, None, t_ns).unwrap();
                multi.push_raw_input_bytes(1, &raw_480, None, t_ns).unwrap();
            }
            now_shared.store(step_idx * 10_000_000 + 1_000_000, Relaxed);
            let (r, m) = multi
                .schedule_mixed_into_with_clock(
                    &mut dst_960,
                    960,
                    CallerWait::Bounded(Duration::from_millis(50)),
                    &cancel,
                    &mut clock,
                    |_, _| {},
                )
                .unwrap();
            assert_eq!(r.frames, 960);
            assert_eq!(r.reason, PartialReason::Complete);
            assert_eq!(m.contributing_mask, 0b11);
        }
    });
    assert_eq!(
        allocs.count_total, 0,
        "MultiInputManager exact 960-frame read_into allocated {} times",
        allocs.count_total
    );
}
