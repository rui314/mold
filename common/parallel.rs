use rayon::prelude::*;

/// An owned Rayon job whose result is needed by a later linker pass.
pub struct Background<T> {
    receiver: std::sync::mpsc::Receiver<T>,
    name: &'static str,
}

impl<T: Send + 'static> Background<T> {
    pub fn spawn(name: &'static str, run: impl FnOnce() -> T + Send + 'static) -> Self {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        rayon::spawn(move || {
            let _ = sender.send(run());
        });
        Self { receiver, name }
    }

    pub fn join(self) -> T {
        use std::sync::mpsc::TryRecvError;
        loop {
            match self.receiver.try_recv() {
                Ok(value) => return value,
                Err(TryRecvError::Disconnected) => panic!("{} task failed", self.name),
                Err(TryRecvError::Empty) => {
                    // A blocking receive would deadlock a one-worker pool.
                    if !matches!(rayon::yield_now(), Some(rayon::Yield::Executed)) {
                        std::thread::yield_now();
                    }
                }
            }
        }
    }
}

/// Append batches in input order, filling each batch's range in parallel.
/// This avoids both a serial copy and a zero-fill of the destination.
pub fn extend_batches<T: Send, I: IntoIterator<Item = T>>(
    dst: &mut Vec<T>,
    batches: impl IntoIterator<Item = I>,
) where
    I::IntoIter: ExactSizeIterator + Send,
{
    // Read each length once. ExactSizeIterator is a safe trait, so we
    // still check the number of items written before setting the length.
    let batches: Vec<_> =
        batches.into_iter().map(IntoIterator::into_iter).map(|iter| (iter.len(), iter)).collect();
    let len = batches
        .iter()
        .try_fold(dst.len(), |len, (n, _)| len.checked_add(*n))
        .expect("capacity overflow");
    dst.reserve(len - dst.len());
    let mut spare = dst.spare_capacity_mut();
    let ranges: Vec<_> = batches.iter().map(|(n, _)| spare.split_off_mut(..*n).unwrap()).collect();
    batches.into_par_iter().zip_eq(ranges).for_each(|((_, batch), mut slots)| {
        for item in batch {
            slots.split_off_first_mut().expect("too many items in batch").write(item);
        }
        assert!(slots.is_empty(), "too few items in batch");
    });
    // SAFETY: The disjoint ranges cover the slots from the old length
    // to len. Each worker checked that it initialized its whole range.
    unsafe { dst.set_len(len) };
}

/// Applies `f` to each item and its part of `buf` in parallel. Offsets
/// start at zero and are in nondecreasing order. Each range extends to
/// the next offset or to the end of the buffer.
///
/// Split the buffer as Rayon divides the work so we don't have to
/// allocate a separate array of mutable slices.
pub fn for_each_range_mut<T: Sync>(
    items: &[T],
    buf: &mut [u8],
    get_offset: impl Fn(&T) -> usize + Sync,
    f: impl Fn(usize, &T, &mut [u8]) + Sync,
) {
    let size = buf.len();
    let offset = |i| items.get(i).map_or(size, &get_offset);

    rayon::iter::split((0..items.len(), buf), |(range, buf)| {
        if range.len() <= 1 {
            return ((range, buf), None);
        }
        let mid = range.start + range.len() / 2;
        let (left, right) = buf.split_at_mut(offset(mid) - offset(range.start));
        ((range.start..mid, left), Some((mid..range.end, right)))
    })
    .for_each(|(range, mut buf)| {
        let mut pos = offset(range.start);
        for i in range {
            let end = offset(i + 1);
            let slice = buf.split_off_mut(..end - pos).unwrap();
            pos = end;
            f(i, &items[i], slice);
        }
    });
}

/// Stably partitions a slice, returning the number of matching elements.
/// Each block scatters into disjoint ranges computed from its match count.
pub fn stable_partition<T: Copy + Send + Sync>(
    values: &mut [T],
    pred: impl Fn(&T) -> bool + Sync,
) -> usize {
    const BLOCK: usize = 16384;
    let matches: Vec<bool> = if values.len() <= BLOCK {
        values.iter().map(&pred).collect()
    } else {
        values.par_iter().map(&pred).collect()
    };
    let counts: Vec<usize> =
        matches.par_chunks(BLOCK).map(|chunk| chunk.iter().filter(|&&v| v).count()).collect();
    let num_matches = counts.iter().sum();
    if num_matches == 0 || num_matches == values.len() {
        return num_matches;
    }

    let mut output = values.to_vec();
    let (mut yes, mut no) = output.split_at_mut(num_matches);
    let parts: Vec<_> = counts
        .iter()
        .zip(matches.chunks(BLOCK))
        .map(|(&count, flags)| {
            let matched = yes.split_off_mut(..count).unwrap();

            let unmatched = no.split_off_mut(..flags.len() - count).unwrap();

            (matched, unmatched)
        })
        .collect();
    parts.into_par_iter().zip(values.par_chunks(BLOCK)).zip(matches.par_chunks(BLOCK)).for_each(
        |(((yes, no), input), flags)| {
            let (mut y, mut n) = (0, 0);
            for (&value, &matched) in input.iter().zip(flags) {
                if matched {
                    yes[y] = value;
                    y += 1;
                } else {
                    no[n] = value;
                    n += 1;
                }
            }
        },
    );
    values
        .par_chunks_mut(BLOCK)
        .zip(output.par_chunks(BLOCK))
        .for_each(|(dst, src)| dst.copy_from_slice(src));
    num_matches
}

/// An `UnsafeCell` that may be shared between threads, like std's unstable
/// type of the same name. A parallel pass views a slice as cells so that
/// each task can write the elements it owns through a shared reference,
/// with the slice's bounds checks still applied to every access.
#[repr(transparent)]
pub struct SyncUnsafeCell<T>(std::cell::UnsafeCell<T>);

// SAFETY: the unsafe methods below require callers to keep concurrent
// accesses to one cell disjoint, which is what `Sync` promises.
unsafe impl<T: Send + Sync> Sync for SyncUnsafeCell<T> {}

impl<T> SyncUnsafeCell<T> {
    pub fn new(value: T) -> Self {
        Self(std::cell::UnsafeCell::new(value))
    }

    /// Views an exclusively borrowed slice as shared cells.
    pub fn from_mut(slice: &mut [T]) -> &[Self] {
        // SAFETY: a cell has the same layout as its content, and the
        // exclusive borrow of the slice is given up for the shared view.
        unsafe { &*(std::ptr::from_mut(slice) as *const [Self]) }
    }

    /// A raw pointer to the content.
    pub fn get(&self) -> *mut T {
        self.0.get()
    }

    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }

    /// Views cells as their contents.
    ///
    /// # Safety
    ///
    /// No cell in `cells` may be written while the returned slice is alive.
    pub(crate) unsafe fn as_slice(cells: &[Self]) -> &[T] {
        // SAFETY: a cell has the same layout as its content; the caller
        // guarantees that the contents do not change.
        unsafe { &*(std::ptr::from_ref(cells) as *const [T]) }
    }

    /// Views cells as their exclusively borrowed contents.
    ///
    /// # Safety
    ///
    /// No cell in `cells` may be accessed otherwise while the returned slice
    /// is alive.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn as_mut_slice(cells: &[Self]) -> &mut [T] {
        let ptr = std::cell::UnsafeCell::raw_get(cells.as_ptr().cast());
        // SAFETY: a cell has the same layout as its content; the caller
        // guarantees exclusive access.
        unsafe { std::slice::from_raw_parts_mut(ptr, cells.len()) }
    }
}

impl<T> std::fmt::Debug for SyncUnsafeCell<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncUnsafeCell").finish_non_exhaustive()
    }
}

/// Sets flag bits without taking exclusive ownership of a cache line when
/// all requested bits are already set. Callers needing the previous value
/// must use `fetch_or` directly.
#[inline]
pub fn atomic_or(atomic: &std::sync::atomic::AtomicU8, bits: u8) {
    use std::sync::atomic::Ordering::Relaxed;
    if atomic.load(Relaxed) & bits != bits {
        atomic.fetch_or(bits, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_batches() {
        let mut dst = vec![String::from("a")];
        let batches = [vec!["b", "c"], vec![], vec!["d"]];
        extend_batches(&mut dst, batches.map(|b| b.into_iter().map(String::from)));
        assert_eq!(dst, ["a", "b", "c", "d"]);

        let mut empty = vec![()];
        extend_batches(&mut empty, [vec![], vec![(), ()]]);
        assert_eq!(empty.len(), 3);
    }

    struct WrongLen(usize, Option<u32>);

    impl Iterator for WrongLen {
        type Item = u32;

        fn next(&mut self) -> Option<u32> {
            self.1.take()
        }
    }

    impl ExactSizeIterator for WrongLen {
        fn len(&self) -> usize {
            self.0
        }
    }

    #[test]
    #[should_panic(expected = "too few items in batch")]
    fn short_batch() {
        extend_batches(&mut Vec::new(), [WrongLen(2, Some(1))]);
    }

    #[test]
    #[should_panic(expected = "too many items in batch")]
    fn long_batch() {
        extend_batches(&mut Vec::new(), [WrongLen(0, Some(1))]);
    }

    #[test]
    #[should_panic(expected = "capacity overflow")]
    fn batch_length_overflow() {
        extend_batches(&mut vec![()], [std::iter::repeat_n((), usize::MAX)]);
    }

    #[test]
    fn range_slices() {
        // Adjacent zero-sized ranges may share an offset.
        let offsets = [0, 0, 3, 3, 3, 5, 8];
        let mut buf = [0; 8];
        for_each_range_mut(
            &offsets,
            &mut buf,
            |&off| off,
            |i, &off, slice| {
                assert_eq!(slice.len(), offsets.get(i + 1).copied().unwrap_or(8) - off);
                slice.fill(i as u8);
            },
        );
        assert_eq!(buf, [1, 1, 1, 4, 4, 5, 5, 5]);
    }

    #[test]
    fn background_job_joins_on_one_worker() {
        rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap().install(|| {
            let job = Background::spawn("test", || (0..100usize).into_par_iter().sum::<usize>());
            assert_eq!(job.join(), 4950);
        });
    }

    #[test]
    fn preserves_both_groups_across_blocks() {
        for len in [0, 1, 16383, 16384, 16385, 65539] {
            for divisor in [1, 2, 7, 100000] {
                let mut values: Vec<_> = (0..len).collect();
                let (yes, no): (Vec<_>, Vec<_>) =
                    values.iter().copied().partition(|v| v % divisor == 0);
                let count = stable_partition(&mut values, |v| v % divisor == 0);
                assert_eq!(count, yes.len());
                assert_eq!(&values[..count], yes);
                assert_eq!(&values[count..], no);
                assert_eq!(stable_partition(&mut values, |_| false), 0);
            }
        }
    }
}
