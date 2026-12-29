//! Differential tests for `find_str_special` against a scalar oracle.

use super::find_str_special;

/// Cover the word prefix, multiple NEON blocks, and every tail length.
const MAX_LEN: usize = 224;
const ALIGNMENTS: usize = 16;
const SPECIALS: [u8; 5] = [b'"', b'\\', 0x00, b'\n', 0x1F];

/// Fixes the base address so each start offset is a known alignment.
#[repr(align(64))]
struct Aligned([u8; MAX_LEN + ALIGNMENTS]);

fn oracle(b: &[u8], start: usize) -> Option<usize> {
    (start..b.len()).find(|&k| matches!(b[k], b'"' | b'\\' | 0x00..=0x1F))
}

#[track_caller]
fn check(b: &[u8], start: usize) {
    assert_eq!(
        find_str_special(b, start),
        oracle(b, start),
        "start={start} len={} bytes={b:02X?}",
        b.len()
    );
}

#[test]
fn every_byte_value_at_every_lane() {
    for fill in [b'a', 0x80, 0xFF] {
        let mut buf = [fill; MAX_LEN - 1];
        for pos in 0..buf.len() {
            for byte in 0..=u8::MAX {
                buf[pos] = byte;
                check(&buf, 0);
            }
            buf[pos] = fill;
        }
    }
}

/// Markers sit just outside the scanned range, so reading before `start` or
/// past the end of the slice changes the answer.
#[test]
fn alignments_lengths_and_hit_positions() {
    let mut buf = Aligned([b'"'; MAX_LEN + ALIGNMENTS]);
    for start in 1..=ALIGNMENTS {
        for len in 0..=MAX_LEN {
            let end = start + len;
            buf.0.fill(b'"');
            buf.0[start..end].fill(b'a');
            assert_eq!(find_str_special(&buf.0[..end], start), None);
            // The same bytes with a shifted slice base rather than an index.
            assert_eq!(find_str_special(&buf.0[start..end], 0), None);
            for pos in start..end {
                buf.0[pos] = SPECIALS[pos % SPECIALS.len()];
                assert_eq!(find_str_special(&buf.0[..end], start), Some(pos));
                assert_eq!(find_str_special(&buf.0[start..end], 0), Some(pos - start));
                buf.0[pos] = b'a';
            }
        }
    }
}

#[test]
fn earliest_of_two_hits_wins() {
    let mut buf = [b'a'; MAX_LEN - 1];
    for first in 0..buf.len() {
        for second in first + 1..buf.len() {
            buf[first] = SPECIALS[first % SPECIALS.len()];
            buf[second] = SPECIALS[second % SPECIALS.len()];
            assert_eq!(find_str_special(&buf, 0), Some(first));
            // Resuming past a hit must find the next one.
            assert_eq!(find_str_special(&buf, first + 1), Some(second));
            assert_eq!(find_str_special(&buf, second + 1), None);
            buf[first] = b'a';
            buf[second] = b'a';
        }
    }
}

#[test]
fn start_at_or_past_end_is_none() {
    for b in [&b""[..], &b"\""[..], &[b'"'; 16][..], &[b'"'; 33][..]] {
        for start in [b.len(), b.len() + 1, b.len() + 64, usize::MAX] {
            assert_eq!(find_str_special(b, start), None);
        }
    }
}

#[test]
fn compact_keys_match_only_the_complete_name_quote_and_colon() {
    use super::CompactKey;

    for len in 0..=14 {
        let name = "x".repeat(len);
        let key = CompactKey::new(&name).expect("short plain name");
        let mut input = format!("{name}\":0123456789abcdef").into_bytes();
        assert_eq!(key.match_prefix(&input), Some(len + 2));
        for i in 0..16 {
            input[i] ^= 1;
            assert_eq!(key.match_prefix(&input).is_some(), i >= len + 2);
            input[i] ^= 1;
        }
        assert_eq!(key.match_prefix(&input[..15]), None);
    }
    for name in ["123456789abcdef", "a\"b", "a\\b", "\0", "a\nb"] {
        assert!(CompactKey::new(name).is_none());
    }
}
