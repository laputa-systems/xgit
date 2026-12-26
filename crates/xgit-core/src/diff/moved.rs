//! Moved-line detection for `--color-moved`, ported from upstream `diff.c`
//! (`add_lines_to_move_detection`, `mark_color_as_moved`, `dim_moved_lines`).

use std::collections::HashMap;

use crate::xdiff;

use super::{
    Options, COLOR_SLOTS, SLOT_NEW, SLOT_NEW_MOVED, SLOT_NEW_MOVED_ALT, SLOT_NEW_MOVED_ALT_DIM,
    SLOT_NEW_MOVED_DIM, SLOT_OLD, SLOT_OLD_MOVED, SLOT_OLD_MOVED_ALT, SLOT_OLD_MOVED_ALT_DIM,
    SLOT_OLD_MOVED_DIM,
};

pub const MOVED_LINE: u32 = 1 << 20;
pub const MOVED_LINE_ALT: u32 = 1 << 21;
pub const MOVED_LINE_UNINTERESTING: u32 = 1 << 22;
const MOVED_ZEBRA_MASK: u32 = MOVED_LINE | MOVED_LINE_ALT;
const MIN_ALNUM_COUNT: usize = 20;
const INDENT_BLANKLINE: i32 = -1;
const ALLOW_INDENTATION_CHANGE: u32 = 1 << 5;

pub const COLOR_MOVED_ERROR: &[u8] =
    b"color moved setting must be one of 'no', 'default', 'blocks', 'zebra', 'dimmed-zebra', 'plain'";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ColorMoved {
    #[default]
    No,
    Plain,
    Blocks,
    Zebra,
    ZebraDim,
}

fn maybe_bool(arg: &[u8]) -> Option<bool> {
    crate::config::parse_bool(arg)
}

/// Upstream `parse_color_moved`. `None` when the value is unknown.
pub fn parse_color_moved(arg: &[u8]) -> Option<ColorMoved> {
    if let Some(flag) = maybe_bool(arg) {
        return Some(if flag { ColorMoved::Zebra } else { ColorMoved::No });
    }
    match arg {
        b"no" => Some(ColorMoved::No),
        b"plain" => Some(ColorMoved::Plain),
        b"blocks" => Some(ColorMoved::Blocks),
        b"zebra" | b"default" => Some(ColorMoved::Zebra),
        b"dimmed-zebra" | b"dimmed_zebra" => Some(ColorMoved::ZebraDim),
        _ => None,
    }
}

/// Free text for a `color_moved` value that did not parse.
pub fn color_moved_ws_error(arg: &[u8]) -> Vec<u8> {
    let mut text = b"unknown color-moved-ws mode '".to_vec();
    text.extend_from_slice(arg);
    text.extend_from_slice(
        b"', possible values are 'ignore-space-change', 'ignore-space-at-eol', 'ignore-all-space', 'allow-indentation-change'",
    );
    text
}

/// Upstream `parse_color_moved_ws`, with the diagnostic upstream prints on failure.
pub fn parse_color_moved_ws_detailed(arg: &[u8]) -> std::result::Result<u32, Vec<u8>> {
    let mut ret = 0u32;
    for word in arg
        .split(|&byte| byte == b',')
        .map(|word| {
            let mut word = word;
            while let Some((&first, rest)) = word.split_first()
                && first.is_ascii_whitespace()
            {
                word = rest;
            }
            while let Some((&last, rest)) = word.split_last()
                && last.is_ascii_whitespace()
            {
                word = rest;
            }
            word
        })
        .filter(|word| !word.is_empty())
    {
        match word {
            b"no" => ret = 0,
            b"ignore-space-change" => ret |= xdiff::XDF_IGNORE_WHITESPACE_CHANGE,
            b"ignore-space-at-eol" => ret |= xdiff::XDF_IGNORE_WHITESPACE_AT_EOL,
            b"ignore-all-space" => ret |= xdiff::XDF_IGNORE_WHITESPACE,
            b"allow-indentation-change" => ret |= ALLOW_INDENTATION_CHANGE,
            other => {
                let mut text = b"unknown color-moved-ws mode '".to_vec();
                text.extend_from_slice(other);
                text.extend_from_slice(
                    b"', possible values are 'ignore-space-change', 'ignore-space-at-eol', 'ignore-all-space', 'allow-indentation-change'",
                );
                return Err(text);
            }
        }
    }
    if ret & ALLOW_INDENTATION_CHANGE != 0 && ret & xdiff::XDF_WHITESPACE_FLAGS != 0 {
        return Err(
            b"color-moved-ws: allow-indentation-change cannot be combined with other whitespace modes"
                .to_vec(),
        );
    }
    Ok(ret)
}

/// Upstream `parse_color_moved_ws`. `None` when a mode is unknown or two conflict.
pub fn parse_color_moved_ws(arg: &[u8]) -> Option<u32> {
    parse_color_moved_ws_detailed(arg).ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Symbol {
    Other,
    Plus,
    Minus,
}

#[derive(Clone, Debug)]
pub struct Record {
    pub symbol: Symbol,
    pub content: Vec<u8>,
    /// Byte range of the emitted line in the flush buffer.
    pub range: (usize, usize),
    pub orig_slot: usize,
    pub ws_rule: u32,
    pub id: u32,
    pub indent_off: usize,
    pub indent_width: i32,
    pub flags: u32,
}

impl Record {
    pub fn other() -> Self {
        Self {
            symbol: Symbol::Other,
            content: Vec::new(),
            range: (0, 0),
            orig_slot: 0,
            ws_rule: 0,
            id: 0,
            indent_off: 0,
            indent_width: 0,
            flags: 0,
        }
    }
}

#[derive(Debug, Default)]
pub struct MovedState {
    pub records: Vec<Record>,
}

impl MovedState {
    pub fn other(&mut self) {
        self.records.push(Record::other());
    }

    #[allow(clippy::too_many_arguments)]
    pub fn line(
        &mut self,
        plus: bool,
        content: &[u8],
        range: (usize, usize),
        orig_slot: usize,
        ws_rule: u32,
    ) {
        self.records.push(Record {
            symbol: if plus { Symbol::Plus } else { Symbol::Minus },
            content: content.to_vec(),
            range,
            orig_slot,
            ws_rule,
            id: 0,
            indent_off: 0,
            indent_width: 0,
            flags: 0,
        });
    }
}

struct Node {
    record: usize,
    next_line: Option<usize>,
    next_match: Option<usize>,
}

struct EntryList {
    add: Option<usize>,
    del: Option<usize>,
}

struct MovedBlock {
    node: usize,
    wsd: i32,
}

fn is_c_space(byte: u8) -> bool {
    crate::ctype::is_space(byte)
}

fn fill_indent(record: &mut Record) {
    let tab_width = (record.ws_rule & super::whitespace::WS_TAB_WIDTH_MASK) as usize;
    let len = record.content.len();
    let mut off = 0usize;
    while off < len
        && (record.content[off] == 0x0c
            || record.content[off] == 0x0b
            || (off + 1 < len && record.content[off] == b'\r'))
    {
        off += 1;
    }
    let mut width = 0usize;
    loop {
        if off >= len {
            break;
        }
        if record.content[off] == b' ' {
            width += 1;
            off += 1;
        } else if record.content[off] == b'\t' && tab_width > 0 {
            width += tab_width - (width % tab_width);
            off += 1;
            while off < len && record.content[off] == b'\t' {
                width += tab_width;
                off += 1;
            }
        } else {
            break;
        }
    }
    let mut blank = true;
    for &byte in &record.content[off..] {
        if !is_c_space(byte) {
            blank = false;
            break;
        }
    }
    if blank {
        record.indent_width = INDENT_BLANKLINE;
        record.indent_off = len;
    } else {
        record.indent_off = off;
        record.indent_width = width as i32;
    }
}

fn compare_ws<'a>(records: &'a [Record], index: usize, _flags: u32) -> &'a [u8] {
    let record = &records[index];
    let start = record.indent_off.min(record.content.len());
    &record.content[start..]
}

fn compute_ws_delta(records: &[Record], a: usize, b: usize) -> i32 {
    let a_width = records[a].indent_width;
    let b_width = records[b].indent_width;
    if a_width == INDENT_BLANKLINE && b_width == INDENT_BLANKLINE {
        return INDENT_BLANKLINE;
    }
    a_width - b_width
}

fn cmp_in_block_with_wsd(
    records: &[Record],
    cur_record: usize,
    line_record: usize,
    block: &mut MovedBlock,
) -> bool {
    let a_width = records[cur_record].indent_width;
    let b_width = records[line_record].indent_width;
    if records[cur_record].id != records[line_record].id {
        return true;
    }
    if a_width == INDENT_BLANKLINE {
        return false;
    }
    let delta = b_width - a_width;
    if block.wsd == INDENT_BLANKLINE {
        block.wsd = delta;
    }
    delta != block.wsd
}

fn adjust_last_block(
    options: &Options,
    records: &mut [Record],
    n: i64,
    block_length: usize,
) -> bool {
    if block_length == 0 {
        return false;
    }
    if options.color_moved == ColorMoved::Plain {
        return true;
    }
    let mut alnum_count = 0usize;
    for i in 1..=block_length {
        let index = n - i as i64;
        if index < 0 || index as usize >= records.len() {
            continue;
        }
        for &byte in &records[index as usize].content {
            if !byte.is_ascii_alphanumeric() {
                continue;
            }
            alnum_count += 1;
            if alnum_count >= MIN_ALNUM_COUNT {
                return true;
            }
        }
    }
    for i in 1..=block_length {
        let index = n - i as i64;
        if index >= 0 && (index as usize) < records.len() {
            records[index as usize].flags &= !MOVED_ZEBRA_MASK;
        }
    }
    false
}

fn dim_moved_lines(records: &mut [Record]) {
    for n in 0..records.len() {
        let symbol = records[n].symbol;
        if symbol != Symbol::Plus && symbol != Symbol::Minus {
            continue;
        }
        if records[n].flags & MOVED_LINE == 0 {
            continue;
        }
        let mut prev_index = n.checked_sub(1);
        if let Some(p) = prev_index
            && records[p].symbol != Symbol::Plus
            && records[p].symbol != Symbol::Minus
        {
            prev_index = None;
        }
        let mut next_index = (n + 1 < records.len()).then_some(n + 1);
        if let Some(next) = next_index
            && records[next].symbol != Symbol::Plus
            && records[next].symbol != Symbol::Minus
        {
            next_index = None;
        }
        let flags = records[n].flags;
        let inside = prev_index.is_some_and(|p| {
            (records[p].flags & MOVED_ZEBRA_MASK) == (flags & MOVED_ZEBRA_MASK)
        }) && next_index.is_some_and(|x| {
            (records[x].flags & MOVED_ZEBRA_MASK) == (flags & MOVED_ZEBRA_MASK)
        });
        if inside {
            records[n].flags |= MOVED_LINE_UNINTERESTING;
            continue;
        }
        if let Some(p) = prev_index
            && records[p].flags & MOVED_LINE != 0
            && (records[p].flags & MOVED_LINE_ALT) != (flags & MOVED_LINE_ALT)
        {
            continue;
        }
        if let Some(x) = next_index
            && records[x].flags & MOVED_LINE != 0
            && (records[x].flags & MOVED_LINE_ALT) != (flags & MOVED_LINE_ALT)
        {
            continue;
        }
        records[n].flags |= MOVED_LINE_UNINTERESTING;
    }
}

fn mark_color_as_moved(options: &Options, records: &mut [Record]) {
    let flags_ws = options.color_moved_ws & xdiff::XDF_WHITESPACE_FLAGS;
    let allow_indent = options.color_moved_ws & ALLOW_INDENTATION_CHANGE != 0;
    let mut intern: HashMap<u64, Vec<u32>> = HashMap::new();
    let mut interned_lines: Vec<usize> = Vec::new();
    let mut entry_list: Vec<EntryList> = Vec::new();
    let mut nodes: Vec<Node> = Vec::new();
    let mut node_of_record: Vec<Option<usize>> = vec![None; records.len()];
    let mut prev_line: Option<usize> = None;
    let mut next_id = 0u32;

    for index in 0..records.len() {
        let symbol = records[index].symbol;
        if symbol != Symbol::Plus && symbol != Symbol::Minus {
            prev_line = None;
            continue;
        }
        if allow_indent {
            fill_indent(&mut records[index]);
        }
        let slice = compare_ws(records, index, flags_ws);
        let hash = xdiff::hash_string(slice, flags_ws);
        let bucket = intern.entry(hash).or_default();
        let mut found = None;
        for &candidate in bucket.iter() {
            let other = interned_lines[candidate as usize];
            if xdiff::compare_lines(compare_ws(records, other, flags_ws), slice, flags_ws) {
                found = Some(candidate);
                break;
            }
        }
        let id = match found {
            Some(id) => id,
            None => {
                let id = next_id;
                next_id += 1;
                interned_lines.push(index);
                bucket.push(id);
                entry_list.push(EntryList { add: None, del: None });
                id
            }
        };
        records[index].id = id;
        let node = nodes.len();
        nodes.push(Node { record: index, next_line: None, next_match: None });
        node_of_record[index] = Some(node);
        if let Some(prev) = prev_line
            && records[nodes[prev].record].symbol == symbol
        {
            nodes[prev].next_line = Some(node);
        }
        prev_line = Some(node);
        if symbol == Symbol::Plus {
            nodes[node].next_match = entry_list[id as usize].add;
            entry_list[id as usize].add = Some(node);
        } else {
            nodes[node].next_match = entry_list[id as usize].del;
            entry_list[id as usize].del = Some(node);
        }
    }

    let mut pmb: Vec<MovedBlock> = Vec::new();
    let mut flipped_block = 0i32;
    let mut block_length = 0usize;
    let mut moved_symbol = Symbol::Other;
    let mut n: i64 = 0;
    let len = records.len() as i64;
    while n < len {
        let index = n as usize;
        let symbol = records[index].symbol;
        let mut matched = match symbol {
            Symbol::Plus => node_of_record[index]
                .and_then(|_| entry_list[records[index].id as usize].del),
            Symbol::Minus => node_of_record[index]
                .and_then(|_| entry_list[records[index].id as usize].add),
            Symbol::Other => {
                flipped_block = 0;
                None
            }
        };
        if !pmb.is_empty() && (matched.is_none() || symbol != moved_symbol) {
            if !adjust_last_block(options, records, n, block_length) && block_length > 1 {
                matched = None;
                n -= block_length as i64;
            }
            pmb.clear();
            block_length = 0;
            flipped_block = 0;
        }
        if matched.is_none() {
            moved_symbol = Symbol::Other;
            n += 1;
            continue;
        }
        if options.color_moved == ColorMoved::Plain {
            records[index].flags |= MOVED_LINE;
            n += 1;
            continue;
        }
        {
            let mut i = 0usize;
            let mut j = 0usize;
            while i < pmb.len() {
                let prev = pmb[i].node;
                let cur = nodes[prev].next_line;
                let good = match cur {
                    Some(cur) => {
                        if allow_indent {
                            let cur_record = nodes[cur].record;
                            !cmp_in_block_with_wsd(records, cur_record, index, &mut pmb[i])
                        } else {
                            records[nodes[cur].record].id == records[index].id
                        }
                    }
                    None => false,
                };
                if let (true, Some(cur)) = (good, cur) {
                    let wsd = pmb[i].wsd;
                    pmb[j] = MovedBlock { node: cur, wsd };
                    j += 1;
                }
                i += 1;
            }
            pmb.truncate(j);
        }
        if pmb.is_empty() {
            let contiguous = adjust_last_block(options, records, n, block_length);
            if !contiguous && block_length > 1 {
                n -= block_length as i64;
            } else {
                let mut cursor = matched;
                while let Some(m) = cursor {
                    let wsd = if allow_indent {
                        compute_ws_delta(records, index, nodes[m].record)
                    } else {
                        0
                    };
                    pmb.push(MovedBlock { node: m, wsd });
                    cursor = nodes[m].next_match;
                }
            }
            if contiguous && !pmb.is_empty() && moved_symbol == symbol {
                flipped_block = (flipped_block + 1) % 2;
            } else {
                flipped_block = 0;
            }
            if !pmb.is_empty() {
                moved_symbol = symbol;
            } else {
                moved_symbol = Symbol::Other;
            }
            block_length = 0;
        }
        if !pmb.is_empty() {
            block_length += 1;
            records[index].flags |= MOVED_LINE;
            if flipped_block != 0 && options.color_moved != ColorMoved::Blocks {
                records[index].flags |= MOVED_LINE_ALT;
            }
        }
        n += 1;
    }
    adjust_last_block(options, records, n, block_length);
}

fn replace_color(out: &mut Vec<u8>, record: &Record, from: &[u8], to: &[u8], prefix_len: usize) {
    if from == to || record.range.1 <= record.range.0 {
        return;
    }
    if from.is_empty() {
        if to.is_empty() {
            return;
        }
        let at = (record.range.0 + prefix_len).min(record.range.1).min(out.len());
        out.splice(at..at, to.iter().copied());
        return;
    }
    let mut search = record.range.0 + prefix_len;
    let mut end = record.range.1.min(out.len());
    while search + from.len() <= end {
        let Some(found) = find(&out[search..end], from) else { break };
        let at = search + found;
        out.splice(at..at + from.len(), to.iter().copied());
        end = end + to.len() - from.len();
        search = at + to.len();
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// Upstream `diff_flush_patch_all_file_pairs`' color-moved pass: mark moved lines and recolor
/// them in place.
pub fn apply(options: &Options, state: &MovedState, out: &mut Vec<u8>) {
    let mut records = state.records.clone();
    mark_color_as_moved(options, &mut records);
    if options.color_moved == ColorMoved::ZebraDim {
        dim_moved_lines(&mut records);
    }
    let colors: Vec<Vec<u8>> = (0..COLOR_SLOTS).map(|slot| options.colors[slot].clone()).collect();
    // Recolor from the end so earlier ranges keep their offsets.
    let mut order: Vec<usize> = (0..records.len()).collect();
    order.sort_by_key(|&index| std::cmp::Reverse(records[index].range.0));
    for index in order {
        let record = &records[index];
        if record.flags & MOVED_LINE == 0 {
            continue;
        }
        let alt = record.flags & MOVED_LINE_ALT != 0;
        let uninteresting = record.flags & MOVED_LINE_UNINTERESTING != 0;
        let slot = match (record.symbol, alt, uninteresting) {
            (Symbol::Plus, true, true) => SLOT_NEW_MOVED_ALT_DIM,
            (Symbol::Plus, true, false) => SLOT_NEW_MOVED_ALT,
            (Symbol::Plus, false, true) => SLOT_NEW_MOVED_DIM,
            (Symbol::Plus, false, false) => SLOT_NEW_MOVED,
            (Symbol::Minus, true, true) => SLOT_OLD_MOVED_ALT_DIM,
            (Symbol::Minus, true, false) => SLOT_OLD_MOVED_ALT,
            (Symbol::Minus, false, true) => SLOT_OLD_MOVED_DIM,
            (Symbol::Minus, false, false) => SLOT_OLD_MOVED,
            (Symbol::Other, _, _) => continue,
        };
        let orig_slot = if record.orig_slot == SLOT_NEW { SLOT_NEW } else { SLOT_OLD };
        replace_color(
            out,
            record,
            &colors[orig_slot],
            &colors[slot],
            options.line_prefix.len(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_color_moved_values() {
        assert_eq!(parse_color_moved(b"no"), Some(ColorMoved::No));
        assert_eq!(parse_color_moved(b"false"), Some(ColorMoved::No));
        assert_eq!(parse_color_moved(b"plain"), Some(ColorMoved::Plain));
        assert_eq!(parse_color_moved(b"blocks"), Some(ColorMoved::Blocks));
        assert_eq!(parse_color_moved(b"zebra"), Some(ColorMoved::Zebra));
        assert_eq!(parse_color_moved(b"default"), Some(ColorMoved::Zebra));
        assert_eq!(parse_color_moved(b"true"), Some(ColorMoved::Zebra));
        assert_eq!(parse_color_moved(b"dimmed-zebra"), Some(ColorMoved::ZebraDim));
        assert_eq!(parse_color_moved(b"dimmed_zebra"), Some(ColorMoved::ZebraDim));
        assert_eq!(parse_color_moved(b"bogus"), None);
    }

    #[test]
    fn parses_color_moved_ws_modes() {
        assert_eq!(parse_color_moved_ws(b"no"), Some(0));
        assert_eq!(
            parse_color_moved_ws(b"ignore-all-space"),
            Some(xdiff::XDF_IGNORE_WHITESPACE)
        );
        assert_eq!(
            parse_color_moved_ws(b"ignore-space-change, ignore-space-at-eol"),
            Some(xdiff::XDF_IGNORE_WHITESPACE_CHANGE | xdiff::XDF_IGNORE_WHITESPACE_AT_EOL)
        );
        assert_eq!(parse_color_moved_ws(b"allow-indentation-change"), Some(ALLOW_INDENTATION_CHANGE));
        assert_eq!(parse_color_moved_ws(b"ignore-all-space,allow-indentation-change"), None);
        assert_eq!(parse_color_moved_ws(b"bogus"), None);
    }

    fn line(state: &mut MovedState, plus: bool, content: &str) {
        state.line(plus, content.as_bytes(), (0, 0), if plus { SLOT_NEW } else { SLOT_OLD }, 0);
    }

    #[test]
    fn plain_marks_matched_moved_lines() {
        let mut state = MovedState::default();
        line(&mut state, false, "the quick brown fox jumps over the lazy dog\n");
        state.other();
        line(&mut state, true, "the quick brown fox jumps over the lazy dog\n");
        let mut options = Options::new();
        options.color_moved = ColorMoved::Plain;
        let mut records = state.records.clone();
        mark_color_as_moved(&options, &mut records);
        assert_eq!(records[0].flags & MOVED_LINE, MOVED_LINE);
        assert_eq!(records[2].flags & MOVED_LINE, MOVED_LINE);
    }

    #[test]
    fn zebra_drops_short_blocks() {
        let mut state = MovedState::default();
        line(&mut state, false, "short\n");
        state.other();
        line(&mut state, true, "short\n");
        let mut options = Options::new();
        options.color_moved = ColorMoved::Zebra;
        let mut records = state.records.clone();
        mark_color_as_moved(&options, &mut records);
        assert_eq!(records[0].flags & MOVED_LINE, 0);
        assert_eq!(records[2].flags & MOVED_LINE, 0);
    }

    #[test]
    fn zebra_alternates_moved_blocks() {
        let long = "the quick brown fox jumps over the lazy dog\n";
        let other = "a totally different paragraph of words and more words\n";
        let mut state = MovedState::default();
        line(&mut state, true, long);
        state.other();
        line(&mut state, true, other);
        state.other();
        line(&mut state, false, long);
        state.other();
        line(&mut state, false, other);
        let mut options = Options::new();
        options.color_moved = ColorMoved::Zebra;
        let mut records = state.records.clone();
        mark_color_as_moved(&options, &mut records);
        for index in [0usize, 2, 4, 6] {
            assert_eq!(records[index].flags & MOVED_LINE, MOVED_LINE, "line {index}");
        }
    }
}
