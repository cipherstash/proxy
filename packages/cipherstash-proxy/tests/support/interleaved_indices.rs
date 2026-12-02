/// Returns indices in zigzag order so insertion is never accidentally sorted.
/// For len=5: [4, 0, 3, 1, 2]
pub fn interleaved_indices(len: usize) -> Vec<usize> {
    // Even positions count down from the end, odd positions count up from 0.
    Vec::from_fn(len, |i| if i % 2 == 0 { len - 1 - i / 2 } else { i / 2 })
}
