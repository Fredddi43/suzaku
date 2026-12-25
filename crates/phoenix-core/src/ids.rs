//! Item and folder ids in Eagle's own format, so what Suzaku creates sits in an Eagle library
//! like anything Eagle made: 13 characters `[0-9A-Z]`, the first eight the base-36 import time in
//! milliseconds (ids sort by import time), the last five random.

const BASE36: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";

/// `now_ms` as eight base-36 characters plus five characters drawn from `entropy` (any bytes;
/// fewer than five are cycled, none gives zeros).
pub fn eagle_style_id(now_ms: u64, entropy: &[u8]) -> String {
    let mut stamp = [b'0'; 8];
    let mut n = now_ms;
    for slot in stamp.iter_mut().rev() {
        *slot = BASE36[(n % 36) as usize];
        n /= 36;
    }
    let mut id = String::with_capacity(13);
    id.extend(stamp.iter().map(|b| *b as char));
    for i in 0..5 {
        let byte = if entropy.is_empty() {
            0
        } else {
            entropy[i % entropy.len()]
        };
        id.push(BASE36[usize::from(byte) % 36] as char);
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_thirteen_base36_characters_that_sort_by_time() {
        let a = eagle_style_id(1_795_979_626_638, &[1, 2, 3, 4, 5]);
        let b = eagle_style_id(1_795_979_626_639, &[9, 9, 9, 9, 9]);
        assert_eq!(a.len(), 13);
        assert!(
            a.chars()
                .all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
        );
        // The sample Eagle id `MX27WCY6…` decodes to the same millisecond.
        assert_eq!(&a[..8], "MX27WCY6");
        assert!(a < b);
        assert_eq!(eagle_style_id(0, &[]).len(), 13);
    }
}
