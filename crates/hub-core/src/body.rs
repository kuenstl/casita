//! Reading an answer from the network without trusting its size.

/// The answer is larger than anything the hub has a use for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooLarge;

/// Collects an answer chunk by chunk, up to a limit.
///
/// Devices on the home network are not trusted to send sensible amounts:
/// a broken or hijacked one must not be able to fill the hub's memory.
#[derive(Debug)]
pub struct LimitedBody {
    bytes: Vec<u8>,
    limit: usize,
}

impl LimitedBody {
    pub fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }

    /// Adds a chunk. On an error the caller should stop reading.
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), TooLarge> {
        if chunk.len() > self.limit - self.bytes.len() {
            return Err(TooLarge);
        }
        self.bytes.extend_from_slice(chunk);
        Ok(())
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// The answer as text; anything that is not UTF-8 is replaced.
    pub fn into_text(self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_up_to_the_limit_and_no_more() {
        let mut body = LimitedBody::new(4);
        assert_eq!(body.push(b"ab"), Ok(()));
        assert_eq!(body.push(b"cde"), Err(TooLarge));
        assert_eq!(body.push(b"cd"), Ok(()));
        assert_eq!(body.push(b""), Ok(()));
        assert_eq!(body.push(b"e"), Err(TooLarge));
        assert_eq!(body.into_text(), "abcd");
    }
}
