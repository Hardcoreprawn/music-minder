//! Device-free render policy. The callback only touches ring slices and atomics.

use std::time::Instant;

use rtrb::Consumer;

use super::PlayerError;
use super::audio::{write_full_i16_output, write_full_output};
use super::state::{AudioSharedState, BufferingState};

/// Smoothness-first software buffering, measured in output audio milliseconds.
///
/// Defaults: 500 ms capacity, 100 ms startup, 200 ms recovery. The ring holds
/// interleaved, resampled output, so sizing uses the device rate/channel count,
/// not the source rate. This does not configure the hardware callback size or
/// promise immunity to scheduler/driver stalls. No samples are repeated/dropped
/// to hide starvation; recovery waits in silence without advancing position.
#[derive(Debug, Clone, Copy)]
pub struct BufferConfig {
    /// Ring capacity, 20..=2000 ms, additionally capped at 4,194,304 samples.
    pub capacity_ms: u32,
    /// Startup watermark, 1..=capacity_ms.
    pub startup_ms: u32,
    /// Recovery watermark, 1..=capacity_ms.
    pub recovery_ms: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtrb::{Producer, RingBuffer};
    use std::time::Duration;

    fn setup() -> (Renderer, Producer<f32>, Consumer<f32>, AudioSharedState) {
        let layout = BufferConfig {
            capacity_ms: 20,
            startup_ms: 4,
            recovery_ms: 6,
        }
        .layout(1000, 2)
        .unwrap();
        let (producer, consumer) = RingBuffer::new(layout.capacity);
        let shared = AudioSharedState::default();
        shared.set_playing(true);
        (Renderer::new(layout), producer, consumer, shared)
    }

    fn push(producer: &mut Producer<f32>, samples: impl IntoIterator<Item = f32>) {
        for sample in samples {
            producer.push(sample).unwrap();
        }
    }

    #[test]
    fn controlled_stall_recovers_without_skips_repeats_or_position_advance_in_silence() {
        let (mut render, mut producer, mut consumer, shared) = setup();
        let mut output = [99.0; 4];
        push(&mut producer, (1..=4).map(|n| n as f32));
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [0.0; 4]);
        assert_eq!(consumer.slots(), 4);
        assert_eq!(shared.position(), Duration::ZERO);
        assert_eq!(shared.buffer_fill(), 10);
        push(&mut producer, (5..=8).map(|n| n as f32));
        let mut heard = Vec::new();
        for expected in [[1.0, 2.0, 3.0, 4.0], [5.0, 6.0, 7.0, 8.0]] {
            render.render(&mut output, &mut consumer, &shared);
            assert_eq!(output, expected);
            heard.extend(output);
        }
        push(&mut producer, [9.0, 10.0]);
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [9.0, 10.0, 0.0, 0.0]);
        heard.extend_from_slice(&output[..2]);
        let stalled_position = shared.position();
        for _ in 0..2 {
            render.render(&mut output, &mut consumer, &shared);
            assert_eq!(output, [0.0; 4]);
            assert_eq!(shared.position(), stalled_position);
        }
        push(&mut producer, (11..=14).map(|n| n as f32));
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [0.0; 4]);
        assert_eq!(consumer.slots(), 4);
        assert_eq!(shared.buffering_state(), BufferingState::Buffering);
        push(&mut producer, (15..=22).map(|n| n as f32));
        for expected in [
            [11.0, 12.0, 13.0, 14.0],
            [15.0, 16.0, 17.0, 18.0],
            [19.0, 20.0, 21.0, 22.0],
        ] {
            render.render(&mut output, &mut consumer, &shared);
            assert_eq!(output, expected);
            heard.extend(output);
        }
        assert_eq!(heard, (1..=22).map(|n| n as f32).collect::<Vec<_>>());
        assert_eq!(shared.position(), Duration::from_millis(11));
        assert_eq!(shared.samples_processed(), 22);
        assert_eq!(shared.underruns(), 1);
        assert_eq!(shared.missing_samples(), 14);
        assert_eq!(shared.buffer_fill(), 0);
    }

    #[test]
    fn pause_retains_audio_and_flush_acknowledges_only_after_stale_audio_is_discarded() {
        let (mut render, mut producer, mut consumer, shared) = setup();
        push(&mut producer, (1..=8).map(|n| n as f32));
        let mut output = [99.0; 4];
        shared.set_playing(false);
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [0.0; 4]);
        assert_eq!(consumer.slots(), 8);
        shared.set_playing(true);
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [1.0, 2.0, 3.0, 4.0]);
        shared.set_playing(false);
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [0.0; 4]);
        assert_eq!(consumer.slots(), 4);
        assert_eq!(shared.position(), Duration::from_millis(2));
        shared.set_playing(true);
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [5.0, 6.0, 7.0, 8.0]);
        push(&mut producer, [9.0, 10.0, 11.0, 12.0]);
        shared.set_playing(false);
        shared.start_flush();
        shared.stop_flush(); // Cannot clear an unacknowledged request.
        assert!(shared.is_flushing());
        assert!(!shared.flush_complete());
        shared.start_flush(); // Supersede the first request before a callback.
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [0.0; 4]);
        assert_eq!(consumer.slots(), 0);
        assert!(shared.flush_complete());
        // A delayed callback seeing an already-acknowledged flush must never
        // drain samples enqueued after the producer has observed that ack.
        push(&mut producer, (21..=28).map(|n| n as f32));
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(consumer.slots(), 8);
        shared.stop_flush();
        shared.set_position(Duration::from_secs(1));
        shared.set_playing(true);
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [21.0, 22.0, 23.0, 24.0]);
        assert_eq!(shared.position(), Duration::from_millis(1002));
        assert_eq!(shared.callback_count(), 7);
        assert_eq!(shared.underruns(), 0);
    }

    #[test]
    fn eof_drains_short_tracks_and_recovery_tails_below_watermarks() {
        for recovery in [false, true] {
            let (mut render, mut producer, mut consumer, shared) = setup();
            let mut output = [99.0; 4];
            if recovery {
                push(&mut producer, (1..=8).map(|n| n as f32));
                for _ in 0..3 {
                    render.render(&mut output, &mut consumer, &shared);
                }
                assert_eq!(shared.underruns(), 1);
            }
            push(&mut producer, [0.25, -0.25]);
            shared.set_producer_finished(true);
            let previous_position = shared.position();
            let previous_underruns = shared.underruns();
            render.render(&mut output, &mut consumer, &shared);
            assert_eq!(output, [0.25, -0.25, 0.0, 0.0]);
            assert_eq!(
                shared.position(),
                previous_position + Duration::from_millis(1)
            );
            render.render(&mut output, &mut consumer, &shared);
            assert_eq!(output, [0.0; 4]);
            assert_eq!(shared.buffering_state(), BufferingState::Drained);
            assert_eq!(shared.underruns(), previous_underruns);
        }
        let (mut render, _producer, mut consumer, shared) = setup();
        shared.set_producer_finished(true);
        let mut output = [99.0; 4];
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [0.0; 4]);
        assert_eq!(shared.buffering_state(), BufferingState::Drained);
    }

    #[test]
    fn rate_channel_variants_wrap_and_drain_in_exact_frame_order() {
        for rate in [44_100, 48_000, 88_200, 96_000, 176_400, 192_000] {
            for channels in [1, 2, 6] {
                let layout = BufferConfig {
                    capacity_ms: 20,
                    startup_ms: 1,
                    recovery_ms: 2,
                }
                .layout(rate, channels)
                .unwrap();
                assert_eq!(
                    layout.capacity,
                    (u64::from(rate) * 20).div_ceil(1000) as usize * channels as usize
                );
                let (mut producer, mut consumer) = RingBuffer::new(layout.capacity);
                let shared = AudioSharedState::default();
                shared.set_playing(true);
                let mut render = Renderer::new(layout);
                let count = channels as usize * 7;
                let mut output = vec![0.0; count];
                let total = layout.capacity + count * 3;
                let expected: Vec<f32> = (1..=total).map(|n| n as f32).collect();
                push(&mut producer, expected[..layout.capacity].iter().copied());
                let mut heard = Vec::new();
                for i in 0..3 {
                    render.render(&mut output, &mut consumer, &shared);
                    heard.extend_from_slice(&output);
                    let offset = layout.capacity + i * count;
                    push(
                        &mut producer,
                        expected[offset..offset + count].iter().copied(),
                    );
                }
                shared.set_producer_finished(true);
                while consumer.slots() > 0 {
                    let available = consumer.slots().min(count);
                    render.render(&mut output, &mut consumer, &shared);
                    heard.extend_from_slice(&output[..available]);
                    assert!(output[available..].iter().all(|sample| *sample == 0.0));
                }
                assert_eq!(heard, expected, "{rate} Hz / {channels} channels");
                assert_eq!(
                    shared.position().as_nanos(),
                    (total / channels as usize) as u128 * 1_000_000_000 / u128::from(rate)
                );
                assert_eq!(shared.underruns(), 0);
            }
        }
    }

    #[test]
    fn invalid_or_excessive_buffers_are_rejected_and_oversized_callbacks_progress() {
        for config in [
            BufferConfig {
                capacity_ms: 19,
                ..BufferConfig::default()
            },
            BufferConfig {
                capacity_ms: 2001,
                ..BufferConfig::default()
            },
            BufferConfig {
                startup_ms: 0,
                ..BufferConfig::default()
            },
            BufferConfig {
                recovery_ms: 501,
                ..BufferConfig::default()
            },
        ] {
            assert!(config.capacity_samples(48_000, 2).is_err());
        }
        assert!(BufferConfig::default().capacity_samples(0, 2).is_err());
        assert!(BufferConfig::default().capacity_samples(48_000, 0).is_err());
        assert!(
            BufferConfig::default()
                .capacity_samples(192_000, 64)
                .is_err()
        );
        let (mut render, mut producer, mut consumer, shared) = setup();
        push(&mut producer, (1..=40).map(|n| n as f32));
        let mut output = [99.0; 48];
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output[..40], (1..=40).map(|n| n as f32).collect::<Vec<_>>());
        assert_eq!(output[40..], [0.0; 8]);
        assert_eq!(consumer.slots(), 0);
        assert_eq!(shared.underruns(), 1);
    }

    #[test]
    fn i16_partial_eof_and_device_loss_never_reuse_previous_output() {
        let (mut render, mut producer, mut consumer, shared) = setup();
        push(&mut producer, [0.5, -0.5]);
        shared.set_producer_finished(true);
        let mut output = [99_i16; 4];
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [16_384, -16_384, 0, 0]);
        push(&mut producer, [1.0, 1.0]);
        shared.mark_device_lost();
        render.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [0; 4]);
        assert_eq!(consumer.slots(), 2);
    }

    #[test]
    fn native_i32_wraps_and_drains_in_frame_order_across_rate_channel_matrix() {
        for rate in [44_100, 48_000, 88_200, 96_000, 176_400, 192_000] {
            for channels in [1, 2, 6] {
                let layout = BufferConfig {
                    capacity_ms: 20,
                    startup_ms: 1,
                    recovery_ms: 2,
                }
                .layout(rate, channels)
                .unwrap();
                let (mut producer, mut consumer) = RingBuffer::new(layout.capacity);
                let shared = AudioSharedState::default();
                shared.require_unity_volume();
                shared.set_playing(true);
                let mut renderer = Renderer::new(layout);
                let count = usize::from(channels) * 7;
                let expected: Vec<i32> = [i32::MIN, i32::MIN + 1, -1, 0, 1, i32::MAX - 1, i32::MAX]
                    .into_iter()
                    .cycle()
                    .take(layout.capacity + count * 3)
                    .collect();
                for sample in &expected[..layout.capacity] {
                    producer.push(*sample).unwrap();
                }
                let mut output = vec![99_i32; count];
                let mut heard = Vec::new();
                for i in 0..3 {
                    renderer.render(&mut output, &mut consumer, &shared);
                    heard.extend_from_slice(&output);
                    let offset = layout.capacity + i * count;
                    for sample in &expected[offset..offset + count] {
                        producer.push(*sample).unwrap();
                    }
                }
                shared.set_producer_finished(true);
                while consumer.slots() != 0 {
                    let available = consumer.slots().min(count);
                    renderer.render(&mut output, &mut consumer, &shared);
                    heard.extend_from_slice(&output[..available]);
                    assert!(output[available..].iter().all(|sample| *sample == 0));
                }
                assert_eq!(heard, expected);
                assert_eq!(shared.underruns(), 0);
            }
        }
    }

    #[test]
    fn native_i32_pause_flush_recovery_and_device_loss_keep_existing_render_guarantees() {
        let layout = BufferConfig {
            capacity_ms: 20,
            startup_ms: 4,
            recovery_ms: 6,
        }
        .layout(1000, 1)
        .unwrap();
        let (mut producer, mut consumer) = RingBuffer::new(layout.capacity);
        let shared = AudioSharedState::default();
        shared.require_unity_volume();
        shared.set_volume(0.5);
        assert_eq!(shared.volume(), 1.0);
        let mut renderer = Renderer::new(layout);
        for sample in [i32::MIN + 1, -1, 1, i32::MAX] {
            producer.push(sample).unwrap();
        }
        let mut output = [99_i32; 4];
        renderer.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [0; 4]);
        assert_eq!(consumer.slots(), 4);
        shared.set_playing(true);
        renderer.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [i32::MIN + 1, -1, 1, i32::MAX]);
        renderer.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [0; 4]);
        assert_eq!(shared.underruns(), 1);
        let position = shared.position();
        producer.push(i32::MAX - 1).unwrap();
        renderer.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [0; 4]);
        assert_eq!(shared.position(), position);
        shared.start_flush();
        renderer.render(&mut output, &mut consumer, &shared);
        assert!(shared.flush_complete());
        assert_eq!(consumer.slots(), 0);
        shared.stop_flush();
        producer.push(i32::MIN + 1).unwrap();
        shared.set_producer_finished(true);
        renderer.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [i32::MIN + 1, 0, 0, 0]);
        renderer.render(&mut output, &mut consumer, &shared);
        assert_eq!(shared.buffering_state(), BufferingState::Drained);
        producer.push(i32::MAX).unwrap();
        shared.mark_device_lost();
        renderer.render(&mut output, &mut consumer, &shared);
        assert_eq!(output, [0; 4]);
        assert_eq!(consumer.slots(), 1);
    }
}

impl Default for BufferConfig {
    fn default() -> Self {
        Self {
            capacity_ms: 500,
            startup_ms: 100,
            recovery_ms: 200,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct BufferLayout {
    pub capacity: usize,
    startup: usize,
    recovery: usize,
    sample_rate: u32,
    channels: usize,
}

impl BufferConfig {
    /// Validate and return the frame-aligned ring capacity for an output format.
    pub fn capacity_samples(self, sample_rate: u32, channels: u16) -> Result<usize, PlayerError> {
        Ok(self.layout(sample_rate, channels)?.capacity)
    }

    pub(super) fn layout(
        self,
        sample_rate: u32,
        channels: u16,
    ) -> Result<BufferLayout, PlayerError> {
        if !(20..=2000).contains(&self.capacity_ms)
            || self.startup_ms == 0
            || self.startup_ms > self.capacity_ms
            || self.recovery_ms == 0
            || self.recovery_ms > self.capacity_ms
            || sample_rate == 0
            || channels == 0
        {
            return Err(PlayerError::AudioInit(
                "Invalid software buffer configuration".into(),
            ));
        }
        let samples =
            |ms: u32| (u64::from(sample_rate) * u64::from(ms)).div_ceil(1000) * u64::from(channels);
        let capacity = samples(self.capacity_ms);
        if capacity > 4_194_304 {
            return Err(PlayerError::AudioInit(
                "Software buffer exceeds sample limit".into(),
            ));
        }
        Ok(BufferLayout {
            capacity: capacity as usize,
            startup: samples(self.startup_ms) as usize,
            recovery: samples(self.recovery_ms) as usize,
            sample_rate,
            channels: channels as usize,
        })
    }
}

pub(super) trait OutputSample<S = f32>: Copy {
    const SILENCE: Self;
    fn write(output: &mut [Self], first: &[S], second: &[S], volume: f32);
}

impl OutputSample for f32 {
    const SILENCE: Self = 0.0;
    fn write(output: &mut [Self], first: &[f32], second: &[f32], volume: f32) {
        write_full_output(output, first, second, volume);
    }
}

impl OutputSample for i16 {
    const SILENCE: Self = 0;
    fn write(output: &mut [Self], first: &[f32], second: &[f32], volume: f32) {
        write_full_i16_output(output, first, second, volume);
    }
}

impl OutputSample<i32> for i32 {
    const SILENCE: Self = 0;
    fn write(output: &mut [Self], first: &[i32], second: &[i32], volume: f32) {
        if volume != 1.0 {
            return;
        }
        let first_len = first.len().min(output.len());
        let second_len = output.len() - first_len;
        output[..first_len].copy_from_slice(&first[..first_len]);
        output[first_len..].copy_from_slice(&second[..second_len]);
    }
}

pub(super) struct Renderer {
    layout: BufferLayout,
    generation: u64,
    waiting: bool,
    recovering: bool,
    position_remainder: u64,
}

impl Renderer {
    pub fn new(layout: BufferLayout) -> Self {
        Self {
            layout,
            generation: 0,
            waiting: true,
            recovering: false,
            position_remainder: 0,
        }
    }

    pub fn render<T: OutputSample<S>, S: Copy>(
        &mut self,
        output: &mut [T],
        consumer: &mut Consumer<S>,
        shared: &AudioSharedState,
    ) {
        let start = Instant::now();
        output.fill(T::SILENCE);
        let rendered = self.render_inner(output, consumer, shared);
        let duration_us = start.elapsed().as_micros().min(u32::MAX as u128) as u32;
        shared.record_callback(rendered as u32, duration_us);
        // Consumer::slots() is the number of readable samples, not free space.
        shared.set_buffer_fill((consumer.slots() * 100 / self.layout.capacity) as u32);
        let budget_us = output.len() as u64 * 1_000_000
            / (u64::from(self.layout.sample_rate) * self.layout.channels as u64);
        if !output.is_empty() && u64::from(duration_us) > budget_us {
            shared.record_deadline_miss();
        }
    }

    fn render_inner<T: OutputSample<S>, S: Copy>(
        &mut self,
        output: &mut [T],
        consumer: &mut Consumer<S>,
        shared: &AudioSharedState,
    ) -> usize {
        if shared.is_flushing() {
            let generation = shared.flush_generation();
            if generation != self.generation {
                let available = consumer.slots();
                if let Ok(chunk) = consumer.read_chunk(available) {
                    chunk.commit_all();
                }
                self.generation = generation;
                self.waiting = true;
                self.recovering = false;
                self.position_remainder = 0;
                shared.acknowledge_flush(generation);
            }
            shared.set_buffering_state(BufferingState::Buffering);
            return 0;
        }
        if !shared.is_playing() || shared.device_lost() {
            shared.set_buffering_state(BufferingState::Idle);
            return 0;
        }
        // Acquire EOF before reading slots: seeing EOF guarantees the final push
        // is visible. A short track must drain even below either watermark.
        let finished = shared.producer_finished();
        let available = consumer.slots();
        let requested = output.len() / self.layout.channels * self.layout.channels;
        if requested == 0 {
            return 0;
        }
        if available < self.layout.recovery && !finished {
            shared.record_low_water();
        }
        if available == 0 && finished {
            shared.set_buffering_state(BufferingState::Drained);
            return 0;
        }
        let watermark = if self.recovering {
            self.layout.recovery
        } else {
            self.layout.startup
        };
        // A callback larger than the ring must still progress once the ring is
        // full. Never consume a partial channel frame.
        let required = watermark.max(requested.min(self.layout.capacity));
        if self.waiting && available < required && !finished {
            shared.set_buffering_state(BufferingState::Buffering);
            if self.recovering {
                shared.record_missing_samples(requested);
            }
            return 0;
        }
        self.waiting = false;
        let count = available.min(requested) / self.layout.channels * self.layout.channels;
        if let Ok(chunk) = consumer.read_chunk(count) {
            let (first, second) = chunk.as_slices();
            T::write(&mut output[..count], first, second, shared.volume());
            chunk.commit_all();
        } else {
            return 0;
        }
        // An in-flight callback can overlap a control request. Silence its
        // output; the next callback acknowledges the flush before new pushes.
        if shared.is_flushing() || self.generation != shared.flush_generation() {
            output.fill(T::SILENCE);
            return 0;
        }
        let frames = count / self.layout.channels;
        let numerator = frames as u64 * 1_000_000_000 + self.position_remainder;
        shared.advance_position(numerator / u64::from(self.layout.sample_rate));
        self.position_remainder = numerator % u64::from(self.layout.sample_rate);
        if count < requested && !finished {
            self.waiting = true;
            self.recovering = true;
            shared.increment_underruns();
            shared.record_missing_samples(requested - count);
            shared.set_buffering_state(BufferingState::Buffering);
        } else {
            shared.set_buffering_state(BufferingState::Rendering);
        }
        count
    }
}
