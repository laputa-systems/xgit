//! Hunks and images: matching and applying fragments, ported from upstream `apply.c`.

use crate::object::ObjectKind;
use crate::oid::Oid;

use super::parse::{Fragment, Patch, BINARY_DELTA_DEFLATED, BINARY_LITERAL_DEFLATED};
use super::whitespace::{
    self, ws_blank_line, WS_BLANK_AT_EOF,
};
use super::{State, WsErrorAction, WsIgnoreAction};

pub(crate) const LINE_COMMON: u8 = 1;
pub(crate) const LINE_PATCHED: u8 = 2;

#[derive(Clone, Debug)]
pub(crate) struct ImageLine {
    pub(crate) len: usize,
    pub(crate) hash: u32,
    pub(crate) flag: u8,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Image {
    pub(crate) buf: Vec<u8>,
    pub(crate) lines: Vec<ImageLine>,
}

fn hash_line(line: &[u8]) -> u32 {
    let mut hash: u32 = 0;
    for &byte in line {
        if !crate::ctype::is_space(byte) {
            hash = hash.wrapping_mul(3).wrapping_add(u32::from(byte));
        }
    }
    hash
}

impl Image {
    pub(crate) fn prepare(&mut self, buf: Vec<u8>, linetable: bool) {
        self.buf = buf;
        self.lines.clear();
        if linetable {
            let mut pos = 0usize;
            while pos < self.buf.len() {
                let len = match self.buf[pos..].iter().position(|&byte| byte == b'\n') {
                    Some(at) => at + 1,
                    None => self.buf.len() - pos,
                };
                let slice = self.buf[pos..pos + len].to_vec();
                self.add_line(&slice, 0);
                pos += len;
            }
        }
    }

    pub(crate) fn add_line(&mut self, line: &[u8], flag: u8) {
        self.lines.push(ImageLine { len: line.len(), hash: hash_line(line), flag });
    }

    pub(crate) fn remove_first_line(&mut self) {
        if let Some(first) = self.lines.first() {
            let len = first.len;
            self.buf.drain(..len);
            self.lines.remove(0);
        }
    }

    pub(crate) fn remove_last_line(&mut self) {
        if let Some(last) = self.lines.pop() {
            let len = self.buf.len().saturating_sub(last.len);
            self.buf.truncate(len);
        }
    }
}

fn update_pre_post_images(
    preimage: &mut Image,
    postimage: &mut Image,
    buf: &[u8],
) {
    let mut fixed = Image::default();
    fixed.prepare(buf.to_vec(), true);
    for (i, line) in fixed.lines.iter_mut().enumerate() {
        if let Some(old) = preimage.lines.get(i) {
            line.flag = old.flag;
        }
    }
    *preimage = fixed;
    let fixed_buf = preimage.buf.clone();
    let mut fixed_pos = 0usize;
    let mut insert_pos = 0usize;
    let mut ctx = 0usize;
    let mut reduced = 0usize;
    let mut i = 0usize;
    while i < postimage.lines.len() {
        let l_len = postimage.lines[i].len;
        if postimage.lines[i].flag & LINE_COMMON == 0 {
            insert_pos += l_len;
            i += 1;
            continue;
        }
        while ctx < preimage.lines.len() && preimage.lines[ctx].flag & LINE_COMMON == 0 {
            fixed_pos += preimage.lines[ctx].len;
            ctx += 1;
        }
        if preimage.lines.len() <= ctx {
            reduced += 1;
            i += 1;
            continue;
        }
        let new_len = preimage.lines[ctx].len;
        let replacement = &fixed_buf[fixed_pos..fixed_pos + new_len];
        postimage
            .buf
            .splice(insert_pos..insert_pos + postimage.lines[i].len, replacement.iter().copied());
        insert_pos += new_len;
        fixed_pos += new_len;
        postimage.lines[i].len = new_len;
        ctx += 1;
        i += 1;
    }
    postimage.lines.truncate(postimage.lines.len().saturating_sub(reduced));
}

fn fuzzy_matchlines(mut s1: &[u8], mut s2: &[u8]) -> bool {
    while s1.last().is_some_and(|&byte| byte == b'\r' || byte == b'\n') {
        s1 = &s1[..s1.len() - 1];
    }
    while s2.last().is_some_and(|&byte| byte == b'\r' || byte == b'\n') {
        s2 = &s2[..s2.len() - 1];
    }
    let (mut i, mut j) = (0usize, 0usize);
    while i < s1.len() && j < s2.len() {
        if crate::ctype::is_space(s1[i]) {
            if !crate::ctype::is_space(s2[j]) {
                return false;
            }
            while i < s1.len() && crate::ctype::is_space(s1[i]) {
                i += 1;
            }
            while j < s2.len() && crate::ctype::is_space(s2[j]) {
                j += 1;
            }
        } else {
            if s1[i] != s2[j] {
                return false;
            }
            i += 1;
            j += 1;
        }
    }
    i == s1.len() && j == s2.len()
}

fn line_by_line_fuzzy_match(
    img: &Image,
    preimage: &mut Image,
    postimage: &mut Image,
    current: usize,
    current_lno: usize,
    preimage_limit: usize,
) -> bool {
    let mut imgoff = 0usize;
    let mut preoff = 0usize;
    for i in 0..preimage_limit {
        let prelen = preimage.lines[i].len;
        let imglen = img.lines[current_lno + i].len;
        let img_line = &img.buf[current + imgoff..current + imgoff + imglen];
        let pre_line = &preimage.buf[preoff..preoff + prelen];
        if !fuzzy_matchlines(img_line, pre_line) {
            return false;
        }
        imgoff += imglen;
        preoff += prelen;
    }
    let preimage_eof = preoff;
    let mut i = preimage_limit;
    while i < preimage.lines.len() {
        preoff += preimage.lines[i].len;
        i += 1;
    }
    let preimage_end = preoff;
    if preimage.buf[preimage_eof..preimage_end]
        .iter()
        .any(|&byte| !crate::ctype::is_space(byte))
    {
        return false;
    }
    let extra_chars = preimage_end - preimage_eof;
    let mut fixed = Vec::with_capacity(imgoff + extra_chars);
    fixed.extend_from_slice(&img.buf[current..current + imgoff]);
    fixed.extend_from_slice(&preimage.buf[preimage_eof..preimage_end]);
    update_pre_post_images(preimage, postimage, &fixed);
    true
}

fn match_fragment(
    state: &State<'_>,
    img: &Image,
    preimage: &mut Image,
    postimage: &mut Image,
    current: usize,
    current_lno: usize,
    ws_rule: u32,
    match_beginning: bool,
    match_end: bool,
) -> bool {
    let preimage_limit;
    if preimage.lines.len() + current_lno <= img.lines.len() {
        preimage_limit = preimage.lines.len();
        if match_end && preimage.lines.len() + current_lno != img.lines.len() {
            return false;
        }
    } else if state.ws_error_action == WsErrorAction::Correct
        && ws_rule & WS_BLANK_AT_EOF != 0
    {
        preimage_limit = img.lines.len() - current_lno;
    } else {
        return false;
    }
    if match_beginning && current_lno != 0 {
        return false;
    }
    for i in 0..preimage_limit {
        if img.lines[current_lno + i].flag & LINE_PATCHED != 0
            || preimage.lines[i].hash != img.lines[current_lno + i].hash
        {
            return false;
        }
    }
    if preimage_limit == preimage.lines.len() {
        let range_ok = if match_end {
            current + preimage.buf.len() == img.buf.len()
        } else {
            current + preimage.buf.len() <= img.buf.len()
        };
        if range_ok
            && current + preimage.buf.len() <= img.buf.len()
            && img.buf[current..current + preimage.buf.len()] == preimage.buf[..]
        {
            return true;
        }
    } else {
        let buf_end: usize = preimage.lines[..preimage_limit].iter().map(|line| line.len).sum();
        if preimage.buf[..buf_end.min(preimage.buf.len())]
            .iter()
            .all(|&byte| crate::ctype::is_space(byte))
        {
            return false;
        }
    }
    if state.ws_ignore_action == WsIgnoreAction::Change {
        return line_by_line_fuzzy_match(
            img,
            preimage,
            postimage,
            current,
            current_lno,
            preimage_limit,
        );
    }
    if state.ws_error_action != WsErrorAction::Correct {
        return false;
    }
    let mut fixed = Vec::with_capacity(preimage.buf.len() + 1);
    let mut orig = 0usize;
    let mut target = current;
    let mut i = 0usize;
    while i < preimage_limit {
        let oldlen = preimage.lines[i].len;
        let tgtlen = img.lines[current_lno + i].len;
        let fixstart = fixed.len();
        whitespace::ws_fix_copy(
            &mut fixed,
            &preimage.buf[orig..orig + oldlen],
            ws_rule,
        );
        let mut tgtfix = Vec::with_capacity(tgtlen);
        whitespace::ws_fix_copy(&mut tgtfix, &img.buf[target..target + tgtlen], ws_rule);
        let fixed_part = &fixed[fixstart..];
        if tgtfix.len() != fixed_part.len() || tgtfix[..] != fixed_part[..] {
            return false;
        }
        orig += oldlen;
        target += tgtlen;
        i += 1;
    }
    while i < preimage.lines.len() {
        let fixstart = fixed.len();
        let oldlen = preimage.lines[i].len;
        whitespace::ws_fix_copy(&mut fixed, &preimage.buf[orig..orig + oldlen], ws_rule);
        if fixed[fixstart..].iter().any(|&byte| !crate::ctype::is_space(byte)) {
            return false;
        }
        orig += oldlen;
        i += 1;
    }
    update_pre_post_images(preimage, postimage, &fixed);
    true
}

#[allow(clippy::too_many_arguments)]
fn find_pos(
    state: &State<'_>,
    img: &Image,
    preimage: &mut Image,
    postimage: &mut Image,
    mut line: isize,
    ws_rule: u32,
    mut match_beginning: bool,
    match_end: bool,
) -> isize {
    if state.allow_overlap
        && match_beginning
        && match_end
        && img.lines.len() as isize - preimage.lines.len() as isize != 0
    {
        match_beginning = false;
    }
    if match_beginning {
        line = 0;
    } else if match_end {
        line = img.lines.len() as isize - preimage.lines.len() as isize;
    }
    if line < 0 || line > img.lines.len() as isize {
        line = img.lines.len() as isize;
    }
    let mut current = 0usize;
    for i in 0..line as usize {
        current += img.lines[i].len;
    }
    let mut backwards = current;
    let mut forwards = current;
    let mut backwards_lno = line as usize;
    let mut forwards_lno = line as usize;
    let mut current_lno = line as usize;
    let mut i: u32 = 0;
    loop {
        if match_fragment(
            state,
            img,
            preimage,
            postimage,
            current,
            current_lno,
            ws_rule,
            match_beginning,
            match_end,
        ) {
            return current_lno as isize;
        }
        loop {
            if backwards_lno == 0 && forwards_lno == img.lines.len() {
                return -1;
            }
            if i % 2 == 1 {
                if backwards_lno == 0 {
                    i += 1;
                    continue;
                }
                backwards_lno -= 1;
                backwards -= img.lines[backwards_lno].len;
                current = backwards;
                current_lno = backwards_lno;
            } else {
                if forwards_lno == img.lines.len() {
                    i += 1;
                    continue;
                }
                forwards += img.lines[forwards_lno].len;
                forwards_lno += 1;
                current = forwards;
                current_lno = forwards_lno;
            }
            break;
        }
        i += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn update_image(
    state: &State<'_>,
    img: &mut Image,
    applied_pos: usize,
    preimage: &Image,
    postimage: &Image,
) {
    let preimage_limit = preimage.lines.len().min(img.lines.len() - applied_pos);
    let applied_at: usize = img.lines[..applied_pos].iter().map(|line| line.len).sum();
    let remove_count: usize =
        img.lines[applied_pos..applied_pos + preimage_limit].iter().map(|line| line.len).sum();
    img.buf.splice(
        applied_at..applied_at + remove_count,
        postimage.buf.iter().copied(),
    );
    let new_lines = postimage.lines.clone();
    img.lines.splice(applied_pos..applied_pos + preimage_limit, new_lines);
    if !state.allow_overlap {
        for i in 0..postimage.lines.len() {
            img.lines[applied_pos + i].flag |= LINE_PATCHED;
        }
    }
}

pub(crate) fn apply_one_fragment(
    state: &mut State<'_>,
    img: &mut Image,
    frag: &Fragment,
    inaccurate_eof: bool,
    ws_rule: u32,
    nth_fragment: usize,
) -> bool {
    let patch = &frag.patch;
    let mut size = patch.len();
    let mut pos = 0usize;
    let mut old: Vec<u8> = Vec::with_capacity(size);
    let mut newlines: Vec<u8> = Vec::with_capacity(size);
    let mut preimage = Image::default();
    let mut postimage = Image::default();
    let mut new_blank_lines_at_end = 0usize;
    let mut found_new_blank_lines_at_end = 0usize;
    let mut hunk_linenr = frag.linenr;
    let mut invalid = false;

    while size > 0 {
        let remaining = &patch[pos..];
        let len = super::parse::linelen(remaining, size);
        if len == 0 {
            break;
        }
        let mut plen = len as isize - 1;
        if len < size && remaining.get(len) == Some(&b'\\') {
            plen -= 1;
        }
        let mut first = remaining[0];
        if state.apply_in_reverse {
            if first == b'-' {
                first = b'+';
            } else if first == b'+' {
                first = b'-';
            }
        }
        let mut added_blank_line = false;
        let mut is_blank_context = false;
        let content_len = if plen > 0 { plen as usize } else { 0 };
        let content = &remaining[1..1 + content_len];
        match first {
            b'\n' => {
                if plen >= 0 {
                    old.push(b'\n');
                    newlines.push(b'\n');
                    preimage.add_line(b"\n", LINE_COMMON);
                    postimage.add_line(b"\n", LINE_COMMON);
                    is_blank_context = true;
                }
            }
            b' ' | b'-' => {
                if first == b' ' {
                    if plen > 0
                        && ws_rule & WS_BLANK_AT_EOF != 0
                        && ws_blank_line(content)
                    {
                        is_blank_context = true;
                    }
                }
                let flag = if first == b' ' { LINE_COMMON } else { 0 };
                old.extend_from_slice(content);
                preimage.add_line(content, flag);
                if first != b'-' {
                    let start = newlines.len();
                    if state.whitespace_error == 0
                        || state.ws_error_action != WsErrorAction::Correct
                    {
                        newlines.extend_from_slice(content);
                    } else {
                        let fixed = whitespace::ws_fix_copy(&mut newlines, content, ws_rule);
                        if fixed {
                            state.applied_after_fixing_ws += 1;
                        }
                    }
                    let added = newlines[start..].to_vec();
                    postimage.add_line(&added, if first == b'+' { 0 } else { LINE_COMMON });
                    if first == b'+'
                        && ws_rule & WS_BLANK_AT_EOF != 0
                        && ws_blank_line(content)
                    {
                        added_blank_line = true;
                    }
                }
            }
            b'+' => {
                if !state.no_add {
                    let start = newlines.len();
                    if state.whitespace_error == 0
                        || state.ws_error_action != WsErrorAction::Correct
                    {
                        newlines.extend_from_slice(content);
                    } else {
                        let fixed = whitespace::ws_fix_copy(&mut newlines, content, ws_rule);
                        if fixed {
                            state.applied_after_fixing_ws += 1;
                        }
                    }
                    let added = newlines[start..].to_vec();
                    postimage.add_line(&added, 0);
                    if ws_rule & WS_BLANK_AT_EOF != 0 && ws_blank_line(content) {
                        added_blank_line = true;
                    }
                }
            }
            b'@' | b'\\' => {}
            _ => {
                if state.verbosity > 0 {
                    let msg = format!("invalid start of line: '{}'", first as char);
                    state.error(msg.as_bytes());
                }
                invalid = true;
                break;
            }
        }
        if added_blank_line {
            if new_blank_lines_at_end == 0 {
                found_new_blank_lines_at_end = hunk_linenr;
            }
            new_blank_lines_at_end += 1;
        } else if is_blank_context {
            // keep counting
        } else {
            new_blank_lines_at_end = 0;
        }
        pos += len;
        size -= len;
        hunk_linenr += 1;
    }
    if invalid {
        return true;
    }
    if inaccurate_eof
        && !old.is_empty()
        && old.last() == Some(&b'\n')
        && !newlines.is_empty()
        && newlines.last() == Some(&b'\n')
    {
        old.pop();
        newlines.pop();
        if let Some(line) = preimage.lines.last_mut() {
            line.len = line.len.saturating_sub(1);
        }
        if let Some(line) = postimage.lines.last_mut() {
            line.len = line.len.saturating_sub(1);
        }
    }
    let mut leading = frag.leading;
    let mut trailing = frag.trailing;
    let mut match_beginning = frag.oldpos == 0 || (frag.oldpos == 1 && !state.unidiff_zero);
    let mut match_end = !state.unidiff_zero && trailing == 0;
    let mut start_pos = if frag.newpos != 0 { frag.newpos as isize - 1 } else { 0 };
    preimage.buf = old;
    postimage.buf = newlines;

    let mut applied_pos: isize;
    loop {
        applied_pos = find_pos(
            state,
            img,
            &mut preimage,
            &mut postimage,
            start_pos,
            ws_rule,
            match_beginning,
            match_end,
        );
        if applied_pos >= 0 {
            break;
        }
        if (leading as u64) <= u64::from(state.p_context)
            && (trailing as u64) <= u64::from(state.p_context)
        {
            break;
        }
        if match_beginning || match_end {
            match_beginning = false;
            match_end = false;
            continue;
        }
        if leading >= trailing {
            preimage.remove_first_line();
            postimage.remove_first_line();
            start_pos -= 1;
            leading = leading.saturating_sub(1);
        }
        if trailing > leading {
            preimage.remove_last_line();
            postimage.remove_last_line();
            trailing = trailing.saturating_sub(1);
        }
    }

    if applied_pos >= 0 {
        let applied = applied_pos as usize;
        if new_blank_lines_at_end != 0
            && preimage.lines.len() + applied >= img.lines.len()
            && ws_rule & WS_BLANK_AT_EOF != 0
            && state.ws_error_action != WsErrorAction::NoWarn
        {
            super::parse::record_blank_at_eof(state, found_new_blank_lines_at_end);
            if state.ws_error_action == WsErrorAction::Correct {
                while new_blank_lines_at_end > 0 {
                    postimage.remove_last_line();
                    new_blank_lines_at_end -= 1;
                }
            }
            if state.ws_error_action == WsErrorAction::Die {
                state.apply = false;
            }
        }
        if state.verbosity > 0 && applied_pos != start_pos {
            let mut offset = applied_pos - start_pos;
            if state.apply_in_reverse {
                offset = -offset;
            }
            let plural = if offset == 1 { "" } else { "s" };
            let line = format!(
                "Hunk #{nth_fragment} succeeded at {} (offset {offset} line{plural}).\n",
                applied_pos + 1
            );
            state.plain_err(line.as_bytes());
        }
        if (leading != frag.leading || trailing != frag.trailing) && state.verbosity > -1 {
            let line = format!(
                "Context reduced to ({leading}/{trailing}) to apply fragment at {}\n",
                applied_pos + 1
            );
            state.plain_err(line.as_bytes());
        }
        update_image(state, img, applied, &preimage, &postimage);
    } else if state.verbosity > 0 {
        let mut msg = b"while searching for:\n".to_vec();
        msg.extend_from_slice(&preimage.buf);
        state.error(&msg);
    }
    applied_pos < 0
}

fn apply_binary_fragment(state: &mut State<'_>, img: &mut Image, patch: &Patch) -> i32 {
    let name = patch.new_name.as_deref().or(patch.old_name.as_deref()).unwrap_or(b"");
    let mut index = 0usize;
    if state.apply_in_reverse {
        if patch.fragments.len() < 2 {
            let msg = super::concat(&[
                b"cannot reverse-apply a binary patch without the reverse hunk to '",
                name,
                b"'",
            ]);
            state.error(&msg);
            return -1;
        }
        index = 1;
    }
    let Some(fragment) = patch.fragments.get(index) else {
        let msg = super::concat(&[b"missing binary patch data for '", name, b"'"]);
        state.error(&msg);
        return -1;
    };
    match fragment.binary_patch_method {
        BINARY_DELTA_DEFLATED => match crate::pack::apply_delta(&img.buf, &fragment.patch) {
            Ok(data) => {
                img.buf = data;
                img.lines.clear();
                0
            }
            Err(_) => -1,
        },
        BINARY_LITERAL_DEFLATED => {
            img.buf = fragment.patch.clone();
            img.lines.clear();
            0
        }
        _ => -1,
    }
}

fn apply_binary(state: &mut State<'_>, img: &mut Image, patch: &mut Patch) -> i32 {
    let name = patch.old_name.clone().or_else(|| patch.new_name.clone()).unwrap_or_default();
    let hexsz = state.hash.hex_len();
    let old_hex = Oid::from_hex(state.hash, &patch.old_oid_prefix);
    let new_hex = Oid::from_hex(state.hash, &patch.new_oid_prefix);
    if patch.old_oid_prefix.len() != hexsz
        || patch.new_oid_prefix.len() != hexsz
        || old_hex.is_none()
        || new_hex.is_none()
    {
        let msg = super::concat(&[
            b"cannot apply binary patch to '",
            &name,
            b"' without full index line",
        ]);
        state.error(&msg);
        return -1;
    }
    let new_oid = new_hex.unwrap();
    if patch.old_name.is_some() {
        let oid = match crate::object::hash_object(state.hash, ObjectKind::Blob, &img.buf) {
            Ok(oid) => oid,
            Err(error) => return {
                let _ = error;
                -1
            }
        };
        let hex = oid.to_string();
        if hex.as_bytes() != patch.old_oid_prefix.as_slice() {
            let msg = super::concat(&[
                b"the patch applies to '",
                &name,
                b"' (",
                hex.as_bytes(),
                b"), which does not match the current contents.",
            ]);
            state.error(&msg);
            return -1;
        }
    } else if !img.buf.is_empty() {
        let msg = super::concat(&[
            b"the patch applies to an empty '",
            &name,
            b"' but it is not empty",
        ]);
        state.error(&msg);
        return -1;
    }
    if new_oid.is_null() {
        img.buf.clear();
        img.lines.clear();
        return 0;
    }
    let exists = state
        .odb
        .map_or(Ok(false), |odb| odb.exists(&new_oid))
        .unwrap_or(false);
    if exists {
        let data = state
            .odb
            .and_then(|odb| odb.read(&new_oid).ok().flatten())
            .map(|object| object.data);
        match data {
            Some(data) => {
                img.buf = data;
                img.lines.clear();
            }
            None => {
                let msg = super::concat(&[
                    b"the necessary postimage ",
                    &patch.new_oid_prefix,
                    b" for '",
                    &name,
                    b"' cannot be read",
                ]);
                state.error(&msg);
                return -1;
            }
        }
    } else {
        if apply_binary_fragment(state, img, patch) != 0 {
            let msg = super::concat(&[b"binary patch does not apply to '", &name, b"'"]);
            state.error(&msg);
            return -1;
        }
        let oid = match crate::object::hash_object(state.hash, ObjectKind::Blob, &img.buf) {
            Ok(oid) => oid,
            Err(_) => return -1,
        };
        let hex = oid.to_string();
        if hex.as_bytes() != patch.new_oid_prefix.as_slice() {
            let msg = super::concat(&[
                b"binary patch to '",
                &name,
                b"' creates incorrect result (expecting ",
                &patch.new_oid_prefix,
                b", got ",
                hex.as_bytes(),
                b")",
            ]);
            state.error(&msg);
            return -1;
        }
    }
    0
}

pub(crate) fn apply_fragments(
    state: &mut State<'_>,
    img: &mut Image,
    patch: &mut Patch,
) -> i32 {
    let name = patch.old_name.clone().or_else(|| patch.new_name.clone()).unwrap_or_default();
    let ws_rule = patch.ws_rule;
    let inaccurate_eof = patch.inaccurate_eof;
    if patch.is_binary {
        return apply_binary(state, img, patch);
    }
    let mut nth = 0usize;
    let mut failed = false;
    for index in 0..patch.fragments.len() {
        nth += 1;
        let fragment = patch.fragments[index].clone();
        if apply_one_fragment(state, img, &fragment, inaccurate_eof, ws_rule, nth) {
            let oldpos = fragment.oldpos;
            let msg = super::concat(&[
                b"patch failed: ",
                &name,
                b":",
                super::num(oldpos).as_slice(),
            ]);
            state.error(&msg);
            if !state.apply_with_reject {
                return -1;
            }
            patch.fragments[index].rejected = true;
            failed = true;
        }
    }
    let _ = failed;
    0
}
