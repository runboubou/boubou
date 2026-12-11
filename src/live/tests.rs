use super::*;
use crate::voice::FRAME;

#[derive(Default)]
struct DeviceQueue(VecDeque<i16>);

impl Device for DeviceQueue {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<()> {
        assert!(pcm.len() <= PLAYBACK_CHUNK);
        assert!(self.0.len() + pcm.len() <= PLAYBACK_AHEAD);
        self.0.extend(pcm);
        Ok(())
    }

    fn clear(&mut self) -> Result<()> {
        self.0.clear();
        Ok(())
    }

    fn pending_samples(&self) -> usize {
        self.0.len()
    }

    fn check_error(&self) -> Result<()> {
        Ok(())
    }
}

#[test]
fn long_reply_drains_in_order_even_after_two_minutes_without_model_output() {
    let mut speaker = Speaker::new();
    let mut device = DeviceQueue::default();
    let mut panel = Panel::new(false);
    let total = 24_000 * 131;
    for range in [0..17, 17..24_000 * 70, 24_000 * 70..total] {
        speaker.chunks.push_back(range.map(|i| i as i16).collect());
    }
    let start = Instant::now();
    let mut played = 0;
    while speaker.playing(&device) {
        let now = start + Duration::from_secs_f64(played as f64 / 24_000.0);
        speaker.refill(&mut device, &mut panel, now).unwrap();
        let count = device.0.len().min(24_123);
        assert!(count > 0);
        assert!(
            device
                .0
                .drain(..count)
                .eq((played..played + count).map(|i| i as i16))
        );
        played += count;
    }
    assert_eq!(played, total);
}

#[test]
fn interruption_drops_both_the_scheduled_audio_and_the_unscheduled_tail() {
    let mut speaker = Speaker::new();
    let mut device = DeviceQueue::default();
    let mut panel = Panel::new(false);
    speaker.chunks.push_back(vec![1; 24_000 * 31]);
    speaker.chunks.push_back(vec![2; 300]);
    speaker
        .refill(&mut device, &mut panel, Instant::now())
        .unwrap();
    assert_eq!(device.pending_samples(), PLAYBACK_AHEAD);
    speaker.clear(&mut device, &mut panel).unwrap();
    speaker.chunks.push_back(vec![3, -4]);
    speaker
        .refill(&mut device, &mut panel, Instant::now())
        .unwrap();
    assert_eq!(device.0, [3, -4]);
}

fn frame(captured_at: Instant, sample: i16) -> CapturedAudio {
    CapturedAudio {
        samples: vec![sample; FRAME],
        captured_at,
        near_end_speech: true,
    }
}

fn recording(since: Instant, submit_at: Option<Instant>) -> Input {
    Input::Manual(Some(Recording {
        since,
        submit_at,
        samples: 0,
    }))
}

#[test]
fn manual_limit_includes_the_last_frame_and_does_not_open_another_turn() {
    let now = Instant::now();
    let mut input = recording(now, None);
    let mut panel = Panel::new(true);
    for i in 0..MAX_TURN_SAMPLES / FRAME - 1 {
        let at = now + Duration::from_millis(20 * i as u64);
        assert!(matches!(
            input.frame(frame(at, 1), &mut panel).unwrap(),
            Some(Segment::Continue(_))
        ));
    }
    let at = now + Duration::from_millis(29_980);
    assert!(
        matches!(input.frame(frame(at, 2), &mut panel).unwrap(), Some(Segment::End(pcm)) if pcm == [2; FRAME])
    );
    assert!(!input.active());
    assert!(
        input
            .frame(frame(at + Duration::from_millis(20), 3), &mut panel)
            .unwrap()
            .is_none()
    );
}

#[test]
fn enter_submits_only_audio_captured_during_the_recording() {
    let start = Instant::now();
    let end = start + Duration::from_millis(40);
    let mut input = recording(start, Some(end));
    let mut panel = Panel::new(true);
    assert!(
        input
            .frame(frame(start - Duration::from_millis(20), 1), &mut panel)
            .unwrap()
            .is_none()
    );
    assert!(
        matches!(input.frame(frame(end, 2), &mut panel).unwrap(), Some(Segment::Continue(pcm)) if pcm == [2; FRAME])
    );
    assert!(
        matches!(input.frame(frame(end + Duration::from_millis(20), 3), &mut panel).unwrap(), Some(Segment::End(pcm)) if pcm.is_empty())
    );
}

#[test]
fn a_route_change_ends_captured_speech_but_never_submits_an_empty_turn() {
    let now = Instant::now();
    let mut panel = Panel::new(false);
    for mut input in [Input::new(false), recording(now, None)] {
        assert!(!input.device_changed());
        for _ in 0..5 {
            input.frame(frame(now, 1), &mut panel).unwrap();
        }
        assert!(input.device_changed());
        assert!(!input.active());
        assert!(!input.device_changed());
    }
    let mut input = Input::new(false);
    for _ in 0..4 {
        input.frame(frame(now, 7), &mut panel).unwrap();
    }
    assert!(!input.device_changed());
    for _ in 0..4 {
        assert!(input.frame(frame(now, 3), &mut panel).unwrap().is_none());
    }
    assert!(
        matches!(input.frame(frame(now, 3), &mut panel).unwrap(), Some(Segment::Start(pcm)) if pcm == [3; 5 * FRAME])
    );
}
