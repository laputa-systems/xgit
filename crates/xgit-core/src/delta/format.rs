//! Pack delta instruction format, as upstream `diff-delta.c` writes it.

pub const WINDOW: usize = 16;
pub const MIN_COPY: usize = 4;
pub const COPY_CHUNK: usize = 0x10000;

pub fn write_delta_varint(out: &mut Vec<u8>, mut value: usize) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Emits one copy instruction for `size` bytes at `offset` of the base.
pub fn push_copy(out: &mut Vec<u8>, mut offset: usize, mut size: usize) -> Result<(), ()> {
    while size > 0 {
        let chunk = size.min(COPY_CHUNK);
        if offset > i64::from(u32::MAX) as usize {
            return Err(());
        }
        let mut op = 0x80_u8;
        if offset & 0xff != 0 {
            op |= 0x01;
        }
        if offset & 0xff00 != 0 {
            op |= 0x02;
        }
        if offset & 0xff_0000 != 0 {
            op |= 0x04;
        }
        if offset & 0xff00_0000 != 0 {
            op |= 0x08;
        }
        if chunk != COPY_CHUNK {
            if chunk & 0xff != 0 {
                op |= 0x10;
            }
            if chunk & 0xff00 != 0 {
                op |= 0x20;
            }
        }
        out.push(op);
        for shift in [0, 8, 16, 24] {
            if op & (1 << (shift / 8)) != 0 {
                out.push((offset >> shift) as u8);
            }
        }
        if chunk != COPY_CHUNK {
            if op & 0x10 != 0 {
                out.push(chunk as u8);
            }
            if op & 0x20 != 0 {
                out.push((chunk >> 8) as u8);
            }
        }
        offset += chunk;
        size -= chunk;
    }
    Ok(())
}
