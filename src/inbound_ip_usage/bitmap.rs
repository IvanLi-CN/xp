use super::{BITMAP_BYTES, MINUTES_WINDOW};

pub(super) fn zero_bitmap() -> Vec<u8> {
    vec![0; BITMAP_BYTES]
}

pub(super) fn normalize_bitmap(bitmap: &mut Vec<u8>) -> bool {
    if bitmap.len() < BITMAP_BYTES {
        bitmap.resize(BITMAP_BYTES, 0);
        true
    } else if bitmap.len() > BITMAP_BYTES {
        bitmap.truncate(BITMAP_BYTES);
        true
    } else {
        false
    }
}

pub(super) fn get_bit(bitmap: &[u8], index: usize) -> bool {
    let byte_index = index / 8;
    let bit_index = index % 8;
    bitmap
        .get(byte_index)
        .map(|value| value & (1 << bit_index) != 0)
        .unwrap_or(false)
}

pub(super) fn set_bit(bitmap: &mut [u8], index: usize, value: bool) {
    let byte_index = index / 8;
    let bit_index = index % 8;
    if let Some(byte) = bitmap.get_mut(byte_index) {
        if value {
            *byte |= 1 << bit_index;
        } else {
            *byte &= !(1 << bit_index);
        }
    }
}

pub(super) fn count_bitmap_bits(bitmap: &[u8]) -> usize {
    bitmap.iter().map(|byte| byte.count_ones() as usize).sum()
}

pub(super) fn bitmap_has_any_bit_after_shift(bitmap: &[u8], shift: usize) -> bool {
    if shift == 0 {
        return bitmap.iter().any(|byte| *byte != 0);
    }
    if shift >= MINUTES_WINDOW {
        return false;
    }
    let start_byte = shift / 8;
    let start_bit = shift % 8;
    for (index, byte) in bitmap.iter().enumerate().skip(start_byte) {
        let mut value = *byte;
        if index == start_byte && start_bit != 0 {
            value &= !((1u8 << start_bit) - 1);
        }
        if value != 0 {
            return true;
        }
    }
    false
}

pub(super) fn shift_bitmap(bitmap: &mut Vec<u8>, shift: usize) {
    normalize_bitmap(bitmap);
    if shift == 0 {
        return;
    }
    if shift >= MINUTES_WINDOW {
        bitmap.fill(0);
        return;
    }

    let old = bitmap.clone();
    bitmap.fill(0);
    for index in shift..MINUTES_WINDOW {
        if get_bit(&old, index) {
            set_bit(bitmap, index - shift, true);
        }
    }
}

pub(super) fn extract_window_flags(bitmap: &[u8], start_index: usize, len: usize) -> Vec<bool> {
    (0..len)
        .map(|offset| get_bit(bitmap, start_index + offset))
        .collect()
}

pub(super) fn union_flags(target: &mut [bool], source: &[bool]) {
    for (target_bit, source_bit) in target.iter_mut().zip(source.iter()) {
        *target_bit = *target_bit || *source_bit;
    }
}
