//! EWAH compressed bitmaps, compatible with Git's `ewah/` format.
//!
//! Ported from upstream Git `ewah/ewah_bitmap.c`, `ewah/ewok_rlw.h` and `ewah/ewah_io.c`.

const BITS_IN_EWORD: usize = 64;
const RLW_RUNNING_BITS: usize = 32;
const RLW_LITERAL_BITS: usize = BITS_IN_EWORD - 1 - RLW_RUNNING_BITS;
const RLW_LARGEST_RUNNING_COUNT: u64 = (1 << RLW_RUNNING_BITS) - 1;
const RLW_LARGEST_LITERAL_COUNT: u64 = (1 << RLW_LITERAL_BITS) - 1;
const RLW_RUNNING_LEN_PLUS_BIT: u64 = (1 << (RLW_RUNNING_BITS + 1)) - 1;

fn get_run_bit(word: u64) -> u64 {
    word & 1
}

fn set_run_bit(word: &mut u64, value: u64) {
    *word = (*word & !1) | (value & 1);
}

fn get_running_len(word: u64) -> u64 {
    (word >> 1) & RLW_LARGEST_RUNNING_COUNT
}

fn set_running_len(word: &mut u64, value: u64) {
    *word = (*word & !(RLW_LARGEST_RUNNING_COUNT << 1)) | (value << 1);
}

fn get_literal_words(word: u64) -> u64 {
    word >> (1 + RLW_RUNNING_BITS)
}

fn set_literal_words(word: &mut u64, value: u64) {
    *word = (*word & RLW_RUNNING_LEN_PLUS_BIT) | (value << (RLW_RUNNING_BITS + 1));
}

fn rlw_size(word: u64) -> u64 {
    get_running_len(word) + get_literal_words(word)
}

/// One compressed bitmap, holding the layout `ewah_serialize_to` writes.
#[derive(Clone, Debug)]
pub struct Ewah {
    buffer: Vec<u64>,
    rlw: usize,
    bit_size: usize,
}

impl Default for Ewah {
    fn default() -> Self {
        Self::new()
    }
}

impl Ewah {
    pub fn new() -> Self {
        Self { buffer: vec![0], rlw: 0, bit_size: 0 }
    }

    fn push(&mut self, value: u64) {
        self.buffer.push(value);
    }

    fn push_rlw(&mut self, value: u64) {
        self.buffer.push(value);
        self.rlw = self.buffer.len() - 1;
    }

    fn add_empty_words_raw(&mut self, value: bool, mut number: usize) {
        let v = u64::from(value);
        if get_run_bit(self.buffer[self.rlw]) != v && rlw_size(self.buffer[self.rlw]) == 0 {
            set_run_bit(&mut self.buffer[self.rlw], v);
        } else if get_literal_words(self.buffer[self.rlw]) != 0
            || get_run_bit(self.buffer[self.rlw]) != v
        {
            self.push_rlw(0);
            if v != 0 {
                set_run_bit(&mut self.buffer[self.rlw], v);
            }
        }
        let runlen = get_running_len(self.buffer[self.rlw]);
        let can_add = number.min((RLW_LARGEST_RUNNING_COUNT - runlen) as usize);
        set_running_len(&mut self.buffer[self.rlw], runlen + can_add as u64);
        number -= can_add;
        while number >= RLW_LARGEST_RUNNING_COUNT as usize {
            self.push_rlw(0);
            if v != 0 {
                set_run_bit(&mut self.buffer[self.rlw], v);
            }
            set_running_len(&mut self.buffer[self.rlw], RLW_LARGEST_RUNNING_COUNT);
            number -= RLW_LARGEST_RUNNING_COUNT as usize;
        }
        if number > 0 {
            self.push_rlw(0);
            if v != 0 {
                set_run_bit(&mut self.buffer[self.rlw], v);
            }
            set_running_len(&mut self.buffer[self.rlw], number as u64);
        }
    }

    pub fn add_empty_words(&mut self, value: bool, number: usize) {
        if number == 0 {
            return;
        }
        self.bit_size += number * BITS_IN_EWORD;
        self.add_empty_words_raw(value, number);
    }

    fn add_literal(&mut self, new_data: u64) {
        let current = get_literal_words(self.buffer[self.rlw]);
        if current >= RLW_LARGEST_LITERAL_COUNT {
            self.push_rlw(0);
            set_literal_words(&mut self.buffer[self.rlw], 1);
            self.push(new_data);
            return;
        }
        set_literal_words(&mut self.buffer[self.rlw], current + 1);
        self.push(new_data);
    }

    fn add_empty_word(&mut self, value: bool) {
        let v = u64::from(value);
        let no_literal = get_literal_words(self.buffer[self.rlw]) == 0;
        let run_len = get_running_len(self.buffer[self.rlw]);
        if no_literal && run_len == 0 {
            set_run_bit(&mut self.buffer[self.rlw], v);
        }
        if no_literal && get_run_bit(self.buffer[self.rlw]) == v && run_len < RLW_LARGEST_RUNNING_COUNT
        {
            set_running_len(&mut self.buffer[self.rlw], run_len + 1);
        } else {
            self.push_rlw(0);
            set_run_bit(&mut self.buffer[self.rlw], v);
            set_running_len(&mut self.buffer[self.rlw], 1);
        }
    }

    pub fn add(&mut self, word: u64) {
        self.bit_size += BITS_IN_EWORD;
        if word == 0 {
            self.add_empty_word(false);
        } else if word == u64::MAX {
            self.add_empty_word(true);
        } else {
            self.add_literal(word);
        }
    }

    pub fn set(&mut self, index: usize) {
        let dist = (index + 1).div_ceil(BITS_IN_EWORD) - self.bit_size.div_ceil(BITS_IN_EWORD);
        self.bit_size = index + 1;
        if dist > 0 {
            if dist > 1 {
                self.add_empty_words_raw(false, dist - 1);
            }
            self.add_literal(1u64 << (index % BITS_IN_EWORD));
            return;
        }
        if get_literal_words(self.buffer[self.rlw]) == 0 {
            let len = get_running_len(self.buffer[self.rlw]);
            set_running_len(&mut self.buffer[self.rlw], len - 1);
            self.add_literal(1u64 << (index % BITS_IN_EWORD));
            return;
        }
        let last = self.buffer.len() - 1;
        self.buffer[last] |= 1u64 << (index % BITS_IN_EWORD);
        if self.buffer[last] == u64::MAX {
            self.buffer.pop();
            let literals = get_literal_words(self.buffer[self.rlw]);
            set_literal_words(&mut self.buffer[self.rlw], literals - 1);
            self.add_empty_word(true);
        }
    }

    pub fn serialized_len(&self) -> usize {
        12 + self.buffer.len() * 8
    }

    pub fn serialize(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.bit_size as u32).to_be_bytes());
        out.extend_from_slice(&(self.buffer.len() as u32).to_be_bytes());
        for &word in &self.buffer {
            out.extend_from_slice(&word.to_be_bytes());
        }
        out.extend_from_slice(&(self.rlw as u32).to_be_bytes());
    }
}

/// An uncompressed bitmap, used to compute reachability before compressing it.
#[derive(Clone, Debug, Default)]
pub struct Words {
    words: Vec<u64>,
}

impl Words {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, pos: usize) {
        let block = pos / 64;
        if self.words.len() <= block {
            self.words.resize(block + 1, 0);
        }
        self.words[block] |= 1u64 << (pos % 64);
    }

    pub fn get(&self, pos: usize) -> bool {
        self.words.get(pos / 64).is_some_and(|word| word & (1u64 << (pos % 64)) != 0)
    }

    pub fn unset(&mut self, pos: usize) {
        if let Some(word) = self.words.get_mut(pos / 64) {
            *word &= !(1u64 << (pos % 64));
        }
    }

    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|&word| word == 0)
    }

    pub fn popcount(&self) -> u32 {
        self.words.iter().map(|word| word.count_ones()).sum()
    }

    pub fn and_not(&mut self, other: &Words) {
        for (at, word) in other.words.iter().enumerate() {
            if let Some(mine) = self.words.get_mut(at) {
                *mine &= !word;
            }
        }
        while self.words.last() == Some(&0) {
            self.words.pop();
        }
    }

    pub fn equals(&self, other: &Words) -> bool {
        let len = self.words.len().max(other.words.len());
        (0..len).all(|at| {
            self.words.get(at).copied().unwrap_or(0) == other.words.get(at).copied().unwrap_or(0)
        })
    }

    /// Whether every set bit of `self` is also set in `other`.
    pub fn is_subset_of(&self, other: &Words) -> bool {
        self.words
            .iter()
            .enumerate()
            .all(|(at, &word)| word & !other.words.get(at).copied().unwrap_or(0) == 0)
    }

    pub fn set_bits(&self) -> impl Iterator<Item = usize> + '_ {
        self.words.iter().enumerate().flat_map(|(block, &word)| {
            let mut word = word;
            std::iter::from_fn(move || {
                if word == 0 {
                    return None;
                }
                let offset = word.trailing_zeros() as usize;
                word &= word - 1;
                Some(block * 64 + offset)
            })
        })
    }

    pub fn raw_words(&self) -> &[u64] {
        &self.words
    }

    /// Deserializes one EWAH bitmap at `at`, reporting a truncated or malformed one as upstream
    /// `ewah_read_mmap` does.
    pub fn decode_checked(data: &[u8], at: &mut usize) -> Result<Words, &'static str> {
        let field = |at: &mut usize| -> Option<u32> {
            let bytes = data.get(*at..*at + 4)?;
            *at += 4;
            Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        };
        let Some(bit_size) = field(at) else {
            return Err("corrupt ewah bitmap: eof before bit size");
        };
        let Some(word_count) = field(at) else {
            return Err("corrupt ewah bitmap: eof before length");
        };
        let bit_size = bit_size as usize;
        let word_count = word_count as usize;
        let start = *at;
        let Some(end) = word_count.checked_mul(8).and_then(|bytes| bytes.checked_add(start)) else {
            return Err("corrupt ewah bitmap: eof in data");
        };
        if end > data.len() {
            return Err("corrupt ewah bitmap: eof in data");
        }
        let compressed: Vec<u64> = (0..word_count)
            .map(|index| {
                let offset = start + index * 8;
                Some(u64::from_be_bytes(data[offset..offset + 8].try_into().ok()?))
            })
            .collect::<Option<_>>()
            .ok_or("corrupt ewah bitmap: eof in data")?;
        *at = end;
        let Some(rlw) = field(at) else {
            return Err("corrupt ewah bitmap: eof before rlw");
        };
        let rlw = rlw as usize;
        if word_count != 0 && rlw >= word_count {
            return Err("corrupt ewah bitmap: invalid rlw");
        }
        let unstored = bit_size.div_ceil(64);
        let mut words = Vec::with_capacity(unstored);
        let mut cursor = 0usize;
        while cursor < word_count {
            let header = compressed[cursor];
            cursor += 1;
            let run_bit = header & 1 != 0;
            let running = ((header >> 1) & RLW_LARGEST_RUNNING_COUNT) as usize;
            let literals = ((header >> (1 + RLW_RUNNING_BITS)) & RLW_LARGEST_LITERAL_COUNT) as usize;
            if cursor + literals > word_count {
                return Err("corrupt ewah bitmap: truncated data");
            }
            let fill = if run_bit { u64::MAX } else { 0 };
            words.extend(std::iter::repeat_n(fill, running));
            words.extend_from_slice(&compressed[cursor..cursor + literals]);
            cursor += literals;
        }
        if words.len() < unstored {
            words.resize(unstored, 0);
        }
        if words.len() > unstored {
            words.truncate(unstored);
        }
        if unstored > 0 && bit_size % 64 != 0 {
            let mask = (1u64 << (bit_size % 64)) - 1;
            if let Some(last) = words.last_mut() {
                *last &= mask;
            }
        }
        Ok(Words { words })
    }

    pub fn or(&mut self, other: &Words) {
        if self.words.len() < other.words.len() {
            self.words.resize(other.words.len(), 0);
        }
        for (at, word) in other.words.iter().enumerate() {
            self.words[at] |= word;
        }
    }


    pub fn xor(&self, other: &Words) -> Words {
        let len = self.words.len().max(other.words.len());
        let mut result = Words { words: vec![0; len] };
        for at in 0..len {
            let a = self.words.get(at).copied().unwrap_or(0);
            let b = other.words.get(at).copied().unwrap_or(0);
            result.words[at] = a ^ b;
        }
        while result.words.last() == Some(&0) {
            result.words.pop();
        }
        result
    }



    /// Compresses with upstream `bitmap_to_ewah`.
    pub fn to_ewah(&self) -> Ewah {
        let mut ewah = Ewah::new();
        let mut running_empty_words = 0usize;
        let mut last_word = 0u64;
        for &word in &self.words {
            if word == 0 {
                running_empty_words += 1;
                continue;
            }
            if last_word != 0 {
                ewah.add(last_word);
            }
            if running_empty_words > 0 {
                ewah.add_empty_words(false, running_empty_words);
                running_empty_words = 0;
            }
            last_word = word;
        }
        if last_word != 0 {
            ewah.add(last_word);
        } else if !self.words.is_empty() {
            ewah.add(0);
        }
        ewah
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_round_trip_through_ewah() {
        let mut words = Words::new();
        for &bit in &[0usize, 1, 63, 64, 130, 500] {
            words.set(bit);
        }
        let mut serialized = Vec::new();
        words.to_ewah().serialize(&mut serialized);
        let mut at = 0usize;
        let decoded = Words::decode_checked(&serialized, &mut at).ok().unwrap();
        assert_eq!(at, serialized.len());
        assert!(decoded.equals(&words));
        assert_eq!(decoded.popcount(), 6);
        let collected: Vec<usize> = decoded.set_bits().collect();
        assert_eq!(collected, vec![0, 1, 63, 64, 130, 500]);
    }

    #[test]
    fn decode_rejects_truncated_bitmap() {
        let mut words = Words::new();
        words.set(200);
        let mut serialized = Vec::new();
        words.to_ewah().serialize(&mut serialized);
        for cut in 0..serialized.len() {
            let mut at = 0usize;
            let _ = Words::decode_checked(&serialized[..cut], &mut at);
        }
        let mut at = 0usize;
        assert!(Words::decode_checked(&serialized, &mut at).is_ok());
    }
}
