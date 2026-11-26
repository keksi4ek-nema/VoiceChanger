use std::sync::atomic::Ordering;

use crate::layout::{RingCursors, RING_CAPACITY_MASK, RING_CAPACITY_SAMPLES};

/// Неблокирующий SPSC-кольцевой буфер поверх разделяемой памяти.
pub struct SpscRingView<'a> {
    cursors: &'a RingCursors,
    buffer: &'a mut [f32; RING_CAPACITY_SAMPLES],
}

impl<'a> SpscRingView<'a> {
    #[inline]
    pub unsafe fn new(
        cursors: &'a RingCursors,
        buffer: &'a mut [f32; RING_CAPACITY_SAMPLES],
    ) -> Self {
        Self { cursors, buffer }
    }

    #[inline]
    pub fn available_read(&self) -> usize {
        let w = self.cursors.write_idx.load(Ordering::Acquire);
        let r = self.cursors.read_idx.load(Ordering::Relaxed);
        w.wrapping_sub(r) as usize
    }

    #[inline]
    pub fn available_write(&self) -> usize {
        RING_CAPACITY_SAMPLES.saturating_sub(self.available_read())
    }

    #[inline]
    pub fn reset(&self) {
        self.cursors.write_idx.store(0, Ordering::Release);
        self.cursors.read_idx.store(0, Ordering::Release);
    }

    pub fn push(&mut self, input: &[f32]) -> usize {
        let w = self.cursors.write_idx.load(Ordering::Relaxed);
        let r = self.cursors.read_idx.load(Ordering::Acquire);

        let used = w.wrapping_sub(r) as usize;
        if used > RING_CAPACITY_SAMPLES {
            return 0;
        }
        let free = RING_CAPACITY_SAMPLES - used;
        let to_write = input.len().min(free);

        for (i, &sample) in input.iter().take(to_write).enumerate() {
            let slot = (w.wrapping_add(i as u32) & RING_CAPACITY_MASK) as usize;
            self.buffer[slot] = sample;
        }

        self.cursors
            .write_idx
            .store(w.wrapping_add(to_write as u32), Ordering::Release);

        to_write
    }

    pub fn pop(&self, output: &mut [f32]) -> usize {
        let r = self.cursors.read_idx.load(Ordering::Relaxed);
        let w = self.cursors.write_idx.load(Ordering::Acquire);

        let avail = w.wrapping_sub(r) as usize;
        if avail > RING_CAPACITY_SAMPLES {
            return 0;
        }
        let to_read = output.len().min(avail);

        for (i, dst) in output.iter_mut().take(to_read).enumerate() {
            let slot = (r.wrapping_add(i as u32) & RING_CAPACITY_MASK) as usize;
            *dst = self.buffer[slot];
        }

        self.cursors
            .read_idx
            .store(r.wrapping_add(to_read as u32), Ordering::Release);

        to_read
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spsc_wrap_around() {
        let cursors = RingCursors::new(u32::MAX - 5, u32::MAX - 5);
        let mut buf = [0.0f32; RING_CAPACITY_SAMPLES];
        let mut ring = unsafe { SpscRingView::new(&cursors, &mut buf) };

        let src = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        assert_eq!(ring.push(&src), 8);
        assert_eq!(ring.available_read(), 8);

        let mut dst = [0.0f32; 8];
        assert_eq!(ring.pop(&mut dst), 8);
        assert_eq!(src, dst);
        assert_eq!(ring.available_read(), 0);
    }
}
