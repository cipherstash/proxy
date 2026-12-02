#[path = "support/interleaved_indices.rs"]
mod indices;

use indices::interleaved_indices;

#[test]
fn interleaved_indices_alternate_from_the_ends() {
    for (len, expected) in [
        (0, vec![]),
        (1, vec![0]),
        (2, vec![1, 0]),
        (5, vec![4, 0, 3, 1, 2]),
        (6, vec![5, 0, 4, 1, 3, 2]),
    ] {
        assert_eq!(
            interleaved_indices(len),
            expected,
            "zigzag order for {len} indices"
        );
    }
}
