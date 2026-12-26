//! A big-endian reader that never reads outside its slice.

/// The data ended before the value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ended;

#[derive(Clone, Copy)]
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data, at: 0 }
    }

    /// A reader of the same data at an absolute offset.
    pub fn at(data: &'a [u8], at: usize) -> Result<Self, Ended> {
        if at > data.len() { Err(Ended) } else { Ok(Reader { data, at }) }
    }

    pub fn position(&self) -> usize {
        self.at
    }

    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.at)
    }

    pub fn take(&mut self, count: usize) -> Result<&'a [u8], Ended> {
        let end = self.at.checked_add(count).ok_or(Ended)?;
        let out = self.data.get(self.at..end).ok_or(Ended)?;
        self.at = end;
        Ok(out)
    }

    pub fn skip(&mut self, count: usize) -> Result<(), Ended> {
        self.take(count).map(|_| ())
    }

    pub fn u8(&mut self) -> Result<u8, Ended> {
        self.take(1)?.first().copied().ok_or(Ended)
    }

    pub fn u16(&mut self) -> Result<u16, Ended> {
        self.take(2)?.try_into().map(u16::from_be_bytes).map_err(|_| Ended)
    }

    pub fn u32(&mut self) -> Result<u32, Ended> {
        self.take(4)?.try_into().map(u32::from_be_bytes).map_err(|_| Ended)
    }

    pub fn u64(&mut self) -> Result<u64, Ended> {
        self.take(8)?.try_into().map(u64::from_be_bytes).map_err(|_| Ended)
    }

    pub fn u16_le(&mut self) -> Result<u16, Ended> {
        self.take(2)?.try_into().map(u16::from_le_bytes).map_err(|_| Ended)
    }

    pub fn u32_le(&mut self) -> Result<u32, Ended> {
        self.take(4)?.try_into().map(u32::from_le_bytes).map_err(|_| Ended)
    }
}
