//! Bounds-checked big-endian field readers shared by TCP and UDP layouts.

use super::Ss2022Error;

pub(crate) fn get_u8(buf: &[u8], pos: &mut usize) -> Result<u8, Ss2022Error> {
    let value = *buf.get(*pos).ok_or(Ss2022Error::PacketTooShort)?;
    *pos += 1;
    Ok(value)
}

pub(crate) fn get_u16(buf: &[u8], pos: &mut usize) -> Result<u16, Ss2022Error> {
    let bytes = get_bytes(buf, pos, 2)?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

pub(crate) fn get_u64(buf: &[u8], pos: &mut usize) -> Result<u64, Ss2022Error> {
    let bytes = get_bytes(buf, pos, 8)?;
    let mut value = [0u8; 8];
    value.copy_from_slice(bytes);
    Ok(u64::from_be_bytes(value))
}

pub(crate) fn get_bytes<'a>(
    buf: &'a [u8],
    pos: &mut usize,
    len: usize,
) -> Result<&'a [u8], Ss2022Error> {
    let end = pos.checked_add(len).ok_or(Ss2022Error::PacketTooShort)?;
    let bytes = buf.get(*pos..end).ok_or(Ss2022Error::PacketTooShort)?;
    *pos = end;
    Ok(bytes)
}
