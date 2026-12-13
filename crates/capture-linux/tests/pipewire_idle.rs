#![cfg(all(target_os = "linux", feature = "native-tests"))]

use capture_system_or_process_audio_linux::{
    CaptureManager,
    core::{
        ordering::Stop,
        planner::CaptureRequest,
        schema::{BackendId, Backends, CaptureTarget, OnRootExit, ProcessScope, SampleType},
        traits::CapabilityError,
    },
    inspect_process,
};
use std::{
    io::Write,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Player(Child);

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires an explicitly unavailable PipeWire remote"]
fn unavailable_pipewire_remote_fails_closed() {
    assert_eq!(
        std::env::var("PIPEWIRE_REMOTE").as_deref(),
        Ok("cspa-test-missing-remote")
    );
    let identity = inspect_process(std::process::id()).unwrap();
    let target = CaptureTarget::process(identity, ProcessScope::Tree, OnRootExit::Stop).unwrap();
    let backends = Backends::new(None, Some(vec![BackendId::PipeWire]), None).unwrap();
    let request = CaptureRequest::single(target).with_backends(backends);
    match CaptureManager::open(request) {
        Err(CapabilityError::ServerUnavailable) => {}
        Err(error) => panic!("unexpected error: {error:?}"),
        Ok(_) => panic!("unavailable remote unexpectedly opened"),
    }
}

#[test]
#[ignore = "requires an isolated synthetic PipeWire server and pacat"]
fn idle_target_opens_without_waiting_for_audio_and_captures_late_child() {
    assert_eq!(
        std::env::var("CSPA_TEST_ISOLATED_PIPEWIRE").as_deref(),
        Ok("1")
    );
    let identity = inspect_process(std::process::id()).unwrap();
    let target = CaptureTarget::process(identity, ProcessScope::Tree, OnRootExit::Stop).unwrap();
    let backends = Backends::new(None, Some(vec![BackendId::PipeWire]), None).unwrap();
    let request = CaptureRequest::single(target).with_backends(backends);
    let mut opens = Vec::new();
    for _ in 0..12 {
        let start = Instant::now();
        let mut manager = CaptureManager::open(request.clone()).unwrap();
        opens.push(start.elapsed());
        manager.stop(Stop::Abort);
        assert!(manager.wait_cleanup(Duration::from_secs(2)));
    }
    opens.sort();
    let median = (opens[5] + opens[6]) / 2;
    eprintln!("idle open p50={median:?} p95={:?}", opens[11]);
    assert!(median < Duration::from_millis(250), "{opens:?}");
    assert!(opens[11] < Duration::from_millis(400), "{opens:?}");

    for already_playing in [false, true] {
        let mut manager = if already_playing {
            None
        } else {
            Some(CaptureManager::open(request.clone()).unwrap())
        };
        let mut player = Player(
            Command::new("pacat")
                .args([
                    "--playback",
                    "--format=float32le",
                    "--rate=48000",
                    "--channels=2",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut stdin = player.0.stdin.take().unwrap();
        let writer = thread::spawn(move || {
            let mut pcm = Vec::with_capacity(48_000 * 3 * 8);
            for _ in 0..48_000 * 3 {
                pcm.extend_from_slice(&0.125_f32.to_le_bytes());
                pcm.extend_from_slice(&(-0.25_f32).to_le_bytes());
            }
            stdin.write_all(&pcm)
        });
        if already_playing {
            thread::sleep(Duration::from_millis(100));
            manager = Some(CaptureManager::open(request.clone()).unwrap());
        }
        let mut manager = manager.unwrap();
        let format = manager
            .output_format()
            .or_else(|| manager.working_format())
            .unwrap();
        assert_eq!(format.sample(), SampleType::F32);
        assert_eq!(format.channels(), 2);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut samples = [0u8; 480 * 8];
        let mut matching_frames = 0usize;
        while Instant::now() < deadline && matching_frames < 960 {
            let read = manager
                .read_into(&mut samples, 480, Duration::from_millis(100))
                .unwrap();
            for frame in samples[..read.frames * 8].chunks_exact(8) {
                let left = f32::from_le_bytes(frame[..4].try_into().unwrap());
                let right = f32::from_le_bytes(frame[4..].try_into().unwrap());
                if (left - 0.125).abs() < 1.0e-4 && (right + 0.25).abs() < 1.0e-4 {
                    matching_frames += 1;
                } else {
                    matching_frames = 0;
                }
            }
        }
        assert!(
            matching_frames >= 960,
            "child audio did not match the stereo fixture (already_playing={already_playing})"
        );
        manager.stop(Stop::Abort);
        assert!(manager.wait_cleanup(Duration::from_secs(2)));
        drop(player);
        if let Err(error) = writer.join().expect("player writer panicked") {
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        }
    }
}
