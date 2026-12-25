//! Bytes of one input stream, read with the line semantics of upstream `strbuf_getline_lf`
//! and `strbuf_getwholeline`.

/// A cursor over the message, with the one byte of pushback that `fgetc`/`ungetc` give.
pub(super) struct Input<'a> {
    data: &'a [u8],
    at: usize,
    pushback: Option<u8>,
}

impl<'a> Input<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0, pushback: None }
    }

    /// Upstream `fgetc`: `None` is end of file.
    pub(super) fn getc(&mut self) -> Option<u8> {
        if let Some(byte) = self.pushback.take() {
            return Some(byte);
        }
        let byte = self.data.get(self.at).copied()?;
        self.at += 1;
        Some(byte)
    }

    /// Upstream `ungetc`, which also clears the end-of-file indicator.
    pub(super) fn ungetc(&mut self, byte: u8) {
        self.pushback = Some(byte);
    }

    /// Upstream `strbuf_getline_lf`: the newline is dropped, and `None` is end of file before
    /// any byte was read.
    pub(super) fn getline_lf(&mut self) -> Option<Vec<u8>> {
        let mut line = Vec::new();
        loop {
            match self.getc() {
                Some(b'\n') => return Some(line),
                Some(byte) => line.push(byte),
                None => return if line.is_empty() { None } else { Some(line) },
            }
        }
    }

    /// Upstream `strbuf_getwholeline(..., '\n')`: the newline stays, and `None` is end of file
    /// before any byte was read.
    pub(super) fn getwholeline(&mut self) -> Option<Vec<u8>> {
        let mut line = Vec::new();
        loop {
            match self.getc() {
                Some(b'\n') => {
                    line.push(b'\n');
                    return Some(line);
                }
                Some(byte) => line.push(byte),
                None => return if line.is_empty() { None } else { Some(line) },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn getline_drops_the_newline_and_keeps_other_bytes() {
        let mut input = Input::new(b"a\r\n\0b\nlast");
        assert_eq!(input.getline_lf(), Some(b"a\r".to_vec()));
        assert_eq!(input.getline_lf(), Some(b"\0b".to_vec()));
        assert_eq!(input.getline_lf(), Some(b"last".to_vec()));
        assert_eq!(input.getline_lf(), None);
    }

    #[test]
    fn getwholeline_keeps_the_newline() {
        let mut input = Input::new(b"one\ntwo");
        assert_eq!(input.getwholeline(), Some(b"one\n".to_vec()));
        assert_eq!(input.getwholeline(), Some(b"two".to_vec()));
        assert_eq!(input.getwholeline(), None);
    }

    #[test]
    fn pushback_serves_the_next_read() {
        let mut input = Input::new(b"xy");
        assert_eq!(input.getc(), Some(b'x'));
        input.ungetc(b'x');
        assert_eq!(input.getline_lf(), Some(b"xy".to_vec()));
        assert_eq!(input.getc(), None);
    }
}
