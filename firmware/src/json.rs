/// Minimal reader for flat JSON objects whose values are strings or scalars.
pub struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    /// Parses an object that makes up the whole input, calling `member` with each key and the reader
    /// positioned at its value. `member` must consume the value. Keys longer than 16 bytes are passed as empty.
    pub fn object(&mut self, mut member: impl FnMut(&[u8], &mut Self) -> Option<()>) -> Option<()> {
        self.expect(b'{')?;
        if self.peek()? == b'}' {
            self.position += 1;
        } else {
            loop {
                let mut key = [0u8; 16];
                let key_len = self.string(&mut key)?;
                let key = key.get(..key_len).unwrap_or(&[]);
                self.expect(b':')?;
                member(key, self)?;
                match self.next()? {
                    b',' => continue,
                    b'}' => break,
                    _ => return None,
                }
            }
        }
        self.skip_whitespace();
        (self.position == self.bytes.len()).then_some(())
    }

    fn skip_whitespace(&mut self) {
        while self
            .bytes
            .get(self.position)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        {
            self.position += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_whitespace();
        self.bytes.get(self.position).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.position += 1;
        Some(byte)
    }

    fn expect(&mut self, expected: u8) -> Option<()> {
        (self.next()? == expected).then_some(())
    }

    /// Decodes a JSON string into `output` and returns its full decoded length,
    /// which exceeds `output.len()` if the string did not fit.
    pub fn string(&mut self, output: &mut [u8]) -> Option<usize> {
        self.expect(b'"')?;
        let mut len = 0;
        loop {
            let byte = *self.bytes.get(self.position)?;
            self.position += 1;
            let mut utf8 = [0u8; 4];
            let utf8_len = match byte {
                b'"' => return Some(len),
                b'\\' => {
                    let escape = *self.bytes.get(self.position)?;
                    self.position += 1;
                    let character = match escape {
                        b'"' | b'\\' | b'/' => escape as char,
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let digits = self.bytes.get(self.position..self.position + 4)?;
                            self.position += 4;
                            let code = digits
                                .iter()
                                .try_fold(0u32, |code, digit| Some(code << 4 | hex_value(*digit)? as u32))?;
                            // Surrogate pairs are rejected; file names outside the BMP are not supported.
                            char::from_u32(code)?
                        }
                        _ => return None,
                    };
                    character.encode_utf8(&mut utf8).len()
                }
                0x00..=0x1f => return None,
                _ => {
                    utf8[0] = byte;
                    1
                }
            };
            for byte in &utf8[..utf8_len] {
                if let Some(slot) = output.get_mut(len) {
                    *slot = *byte;
                }
                len += 1;
            }
        }
    }

    /// Reads a non-negative integer. Fractions, exponents and signs are rejected by the caller's
    /// next `,` or `}` check, because they are left unread.
    pub fn unsigned(&mut self) -> Option<u64> {
        if !self.peek()?.is_ascii_digit() {
            return None;
        }
        let mut value = 0u64;
        while let Some(digit) = self.bytes.get(self.position).filter(|byte| byte.is_ascii_digit()) {
            value = value.checked_mul(10)?.checked_add(u64::from(digit - b'0'))?;
            self.position += 1;
        }
        Some(value)
    }

    pub fn skip_value(&mut self) -> Option<()> {
        if self.peek()? == b'"' {
            self.string(&mut [])?;
            return Some(());
        }
        let start = self.position;
        while self
            .bytes
            .get(self.position)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'+' | b'.'))
        {
            self.position += 1;
        }
        (self.position != start).then_some(())
    }
}

pub fn hex_value(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}
