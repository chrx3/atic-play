//! The hand-off between the decoder and the audio callback.
//!
//! The decoder pushes blocks of interleaved samples; the callback takes them out. The queue
//! never hands more than a couple of seconds of audio to the decoder, so a slow network cannot
//! fill the memory.
//!
//! Locking: the device callback takes the queue lock on every round, so nothing here wakes
//! anyone while holding it (the woken thread would try to take it right away). Every method
//! that signals drops the lock first.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// A chunk of audio, interleaved, at the device's rate and channel count.
#[derive(Debug)]
pub struct Block {
    /// Interleaved samples.
    pub samples: Vec<f32>,
    /// How many frames (samples / channels) this block holds.
    pub frames: usize,
    /// How many channels each frame has.
    pub channels: usize,
    /// Song time skipped right before this block (shortened silence): the device jumps the
    /// clock by it when the block starts playing, so the position stays on the song.
    pub skip: Duration,
}

/// A FIFO of decoded audio between the decoder thread and the device callback.
#[derive(Debug)]
pub struct Queue {
    inner: Mutex<Inner>,
    /// Signalled when the callback frees room.
    space: Condvar,
}

#[derive(Debug)]
struct Inner {
    blocks: VecDeque<Block>,
    /// Frames waiting in the queue.
    frames: usize,
    /// The most frames we keep around.
    capacity: usize,
    /// Bumped on every reset; blocks from an older epoch are dropped.
    epoch: u64,
    /// Whether the decoder is done producing.
    finished: bool,
}

impl Queue {
    /// A queue that holds at most `capacity_frames` frames.
    pub fn new(capacity_frames: usize) -> Self {
        Queue {
            inner: Mutex::new(Inner {
                blocks: VecDeque::new(),
                frames: 0,
                capacity: capacity_frames.max(1),
                epoch: 0,
                finished: false,
            }),
            space: Condvar::new(),
        }
    }

    /// Throws away whatever is queued and starts a new epoch. Returns the new epoch.
    pub fn reset(&self) -> u64 {
        let epoch = {
            let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
            inner.epoch = inner.epoch.wrapping_add(1);
            inner.blocks.clear();
            inner.frames = 0;
            inner.finished = false;
            inner.epoch
        };
        self.space.notify_all();
        epoch
    }

    /// Pushes a block, waiting for room if the queue is full.
    ///
    /// Returns `false` when the block belongs to an older epoch and was thrown away.
    pub fn push(&self, epoch: u64, block: Block) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        while inner.epoch == epoch
            && inner.frames + block.frames > inner.capacity
            && !inner.finished
        {
            inner = self.space.wait(inner).unwrap_or_else(|err| err.into_inner());
        }
        if inner.epoch != epoch {
            return false;
        }
        inner.frames += block.frames;
        inner.blocks.push_back(block);
        true
    }

    /// Pushes a block without waiting: `false` when it did not fit or the epoch is old.
    ///
    /// The engine uses it for a preloaded track: the head waits in the engine instead of
    /// blocking the loop while the device catches up.
    pub fn try_push(&self, epoch: u64, block: Block) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        if inner.epoch != epoch {
            return false;
        }
        if inner.frames + block.frames > inner.capacity {
            return false;
        }
        inner.frames += block.frames;
        inner.blocks.push_back(block);
        true
    }

    /// Takes everything that waits in the queue (for mixing a crossfade) and leaves it empty.
    /// Blocks of another channel count are dropped, like in [`Queue::take_into`]. Returns the
    /// interleaved audio, how many frames it holds, and the song time skipped inside it (the
    /// engine jumps the clock by it, so the fade still ends on time).
    pub fn drain_all(&self, channels: usize) -> (Vec<f32>, usize, Duration) {
        let mut out = Vec::new();
        let mut frames = 0;
        let mut skip = Duration::ZERO;
        let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        while let Some(block) = inner.blocks.pop_front() {
            if block.channels != channels {
                inner.frames = inner.frames.saturating_sub(block.frames);
                continue;
            }
            out.extend_from_slice(&block.samples);
            frames += block.frames;
            skip += block.skip;
        }
        inner.frames = 0;
        drop(inner);
        self.space.notify_all();
        (out, frames, skip)
    }

    /// Changes how many frames the queue holds (the device changed its rate).
    pub fn set_capacity(&self, capacity_frames: usize) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
            inner.capacity = capacity_frames.max(1);
        }
        self.space.notify_all();
    }

    /// Takes frames out of the queue and writes them straight into `out`, which holds
    /// `out.len() / channels` frames. Nothing is allocated, so the device callback can call it.
    ///
    /// A block that does not fit is split, so no audio is ever thrown away. A block with another
    /// channel count (left over from a device that is gone) is dropped: it cannot be played.
    /// Returns how many frames were written and the song time skipped right before them (the
    /// clock jumps by it, so the position stays on the song).
    pub fn take_into(&self, out: &mut [f32], channels: usize) -> (usize, Duration) {
        let max_frames = out.len() / channels.max(1);
        let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        let mut frames = 0;
        let mut skip = Duration::ZERO;
        while frames < max_frames {
            let room = max_frames - frames;
            let Some(block) = inner.blocks.front_mut() else { break };
            if block.channels != channels {
                let dropped = inner.blocks.pop_front().expect("the block was there");
                inner.frames = inner.frames.saturating_sub(dropped.frames);
                continue;
            }
            // The block starts playing: its skipped silence counts now.
            skip += block.skip;
            block.skip = Duration::ZERO;
            let at = frames * channels;
            if block.frames > room {
                // The block does not fit: take what fits and keep the rest.
                let wanted = room * channels;
                out[at..at + wanted].copy_from_slice(&block.samples[..wanted]);
                block.samples.drain(..wanted);
                block.frames -= room;
                frames += room;
                break;
            }
            let block = inner.blocks.pop_front().expect("the block was there");
            out[at..at + block.samples.len()].copy_from_slice(&block.samples);
            frames += block.frames;
        }
        inner.frames = inner.frames.saturating_sub(frames);
        let freed = frames > 0;
        drop(inner);
        if freed {
            self.space.notify_all();
        }
        (frames, skip)
    }

    /// Starts a new epoch but keeps the queued blocks: the next track takes over audio that is
    /// already waiting (a crossfade melting into it). Returns the new epoch. The old decoder
    /// (finished) can no longer end the new track. Does not allocate.
    pub fn next_epoch_keep(&self) -> u64 {
        let epoch = {
            let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
            inner.epoch = inner.epoch.wrapping_add(1);
            inner.finished = false;
            inner.epoch
        };
        self.space.notify_all();
        epoch
    }

    /// How many frames wait in the queue (for the stats view).
    pub fn buffered_frames(&self) -> u64 {
        self.inner.lock().unwrap_or_else(|err| err.into_inner()).frames as u64
    }

    /// Takes up to `max_frames` stereo frames out of the queue (a test helper).
    #[cfg(test)]
    pub fn take(&self, max_frames: usize) -> (Vec<f32>, usize) {
        let mut samples = vec![0.0; max_frames * 2];
        let (frames, _) = self.take_into(&mut samples, 2);
        samples.truncate(frames * 2);
        (samples, frames)
    }

    /// Whether the decoder is done and everything it produced has been played.
    pub fn is_drained(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        inner.finished && inner.blocks.is_empty()
    }

    /// Says the decoder of `epoch` will not produce anything else. A decoder from an older epoch
    /// (a track that was replaced) is ignored, so it cannot end the new track.
    pub fn finish(&self, epoch: u64) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
            if inner.epoch != epoch {
                return;
            }
            inner.finished = true;
        }
        self.space.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(frames: usize) -> Block {
        Block { samples: vec![0.5; frames * 2], frames, channels: 2, skip: Duration::ZERO }
    }

    #[test]
    fn blocks_come_back_in_order() {
        let queue = Queue::new(1000);
        let epoch = queue.reset();
        queue.push(epoch, block(10));
        queue.push(epoch, block(20));
        let (samples, frames) = queue.take(100);
        assert_eq!(frames, 30);
        assert_eq!(samples.len(), 60);
    }

    #[test]
    fn take_respects_the_limit_and_keeps_the_rest() {
        let queue = Queue::new(1000);
        let epoch = queue.reset();
        queue.push(epoch, block(10));
        queue.push(epoch, block(20));
        let (samples, frames) = queue.take(15);
        assert_eq!(frames, 15);
        assert_eq!(samples.len(), 30);
        // The rest is still there.
        let (_, frames) = queue.take(100);
        assert_eq!(frames, 15);
    }

    #[test]
    fn take_into_fills_the_slice_without_allocating_and_splits_blocks() {
        let queue = Queue::new(1000);
        let epoch = queue.reset();
        queue.push(epoch, Block { samples: vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0], frames: 3, channels: 2, skip: Duration::ZERO });
        let mut out = [0.0f32; 4];
        assert_eq!(queue.take_into(&mut out, 2), (2, Duration::ZERO));
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
        let mut out = [0.0f32; 8];
        assert_eq!(queue.take_into(&mut out, 2), (1, Duration::ZERO));
        assert_eq!(&out[..2], &[5.0, 6.0]);
    }

    #[test]
    fn a_block_of_another_channel_count_is_dropped() {
        let queue = Queue::new(1000);
        let epoch = queue.reset();
        queue.push(epoch, Block { samples: vec![0.5; 10], frames: 10, channels: 1, skip: Duration::ZERO });
        queue.push(epoch, block(4));
        let mut out = [0.0f32; 16];
        assert_eq!(queue.take_into(&mut out, 2), (4, Duration::ZERO));
    }

    #[test]
    fn an_old_epoch_is_dropped() {
        let queue = Queue::new(1000);
        let old = queue.reset();
        let new = queue.reset();
        assert!(!queue.push(old, block(10)));
        assert!(queue.push(new, block(10)));
        assert_eq!(queue.take(100).1, 10);
    }

    #[test]
    fn reset_throws_the_queue_away() {
        let queue = Queue::new(1000);
        let epoch = queue.reset();
        queue.push(epoch, block(10));
        queue.reset();
        assert_eq!(queue.take(100).1, 0);
    }

    #[test]
    fn drained_needs_both_the_end_and_an_empty_queue() {
        let queue = Queue::new(1000);
        let epoch = queue.reset();
        queue.push(epoch, block(10));
        queue.finish(epoch);
        assert!(!queue.is_drained());
        queue.take(100);
        assert!(queue.is_drained());
    }

    #[test]
    fn an_old_decoder_cannot_end_the_new_track() {
        let queue = Queue::new(100);
        let old = queue.reset();
        let new = queue.reset();
        queue.finish(old);
        assert!(!queue.is_drained());
        queue.finish(new);
        assert!(queue.is_drained());
    }

    /// The queue reports how much it holds, and the skips come out with the audio.
    #[test]
    fn skipped_song_time_comes_out_with_its_block() {
        use std::time::Duration;
        let queue = Queue::new(1000);
        let epoch = queue.reset();
        queue.push(
            epoch,
            Block {
                samples: vec![0.5; 20],
                frames: 10,
                channels: 2,
                skip: Duration::from_millis(300),
            },
        );
        assert_eq!(queue.buffered_frames(), 10);
        let mut out = [0.0f32; 8];
        // A split block reports its skip once, when it starts playing.
        assert_eq!(queue.take_into(&mut out, 2), (4, Duration::from_millis(300)));
        assert_eq!(queue.buffered_frames(), 6);
        assert_eq!(queue.take_into(&mut out, 2), (4, Duration::ZERO));
        assert_eq!(queue.buffered_frames(), 2);
    }

    #[test]
    fn the_queue_does_not_grow_without_bound() {
        let queue = std::sync::Arc::new(Queue::new(100));
        let epoch = queue.reset();
        // Pushing more than the capacity would block forever, so use a thread.
        let producer = {
            let queue = std::sync::Arc::clone(&queue);
            std::thread::spawn(move || {
                for _ in 0..10 {
                    queue.push(epoch, block(40));
                }
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!producer.is_finished(), "the producer should be waiting for room");
        while !producer.is_finished() {
            queue.take(1000);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        producer.join().unwrap();
    }
}
