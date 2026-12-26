//! Preparation, record cleanup, Myers splitting and hunk compaction, ported from upstream
//! `xdiff/xprepare.c`, `xdiff/xdiffi.c` and `xdiff/xutils.c`.

use std::collections::HashMap;

use super::{
    is_xdl_space, Change, XDF_HISTOGRAM_DIFF, XDF_IGNORE_CR_AT_EOL, XDF_IGNORE_WHITESPACE,
    XDF_IGNORE_WHITESPACE_AT_EOL, XDF_IGNORE_WHITESPACE_CHANGE, XDF_INDENT_HEURISTIC,
    XDF_NEED_MINIMAL, XDF_PATIENCE_DIFF, XDF_WHITESPACE_FLAGS,
};

const XDL_MAX_COST_MIN: isize = 256;
const XDL_HEUR_MIN_COST: isize = 256;
const XDL_SNAKE_CNT: isize = 20;
const XDL_K_HEUR: isize = 4;
const XDL_MAX_EQLIMIT: usize = 1024;
const XDL_SIMSCAN_WINDOW: isize = 100;
const XDL_KPDIS_RUN: isize = 4;
const XDL_LINE_MAX: isize = isize::MAX;

const DISCARD: u8 = 0;
const KEEP: u8 = 1;
const INVESTIGATE: u8 = 2;

#[derive(Clone, Debug)]
struct Record {
    line: Vec<u8>,
    class: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct XdfFile {
    recs: Vec<Record>,
    /// Indexed by line number with false sentinels at -1 and nrec.
    changed: Vec<bool>,
    reference_index: Vec<usize>,
    nreff: usize,
    pub(super) dstart: isize,
    pub(super) dend: isize,
}

impl XdfFile {
    fn new() -> Self {
        Self {
            recs: Vec::new(),
            changed: Vec::new(),
            reference_index: Vec::new(),
            nreff: 0,
            dstart: 0,
            dend: -1,
        }
    }

    pub(super) fn is_changed(&self, index: isize) -> bool {
        if index < 0 || index >= self.recs.len() as isize {
            false
        } else {
            self.changed[index as usize]
        }
    }

    pub(super) fn set_changed(&mut self, index: isize, value: bool) {
        if index >= 0 && index < self.recs.len() as isize {
            self.changed[index as usize] = value;
        }
    }

    fn hash_at(&self, index: usize) -> usize {
        self.recs[self.reference_index[index]].class
    }

    fn rec_match(&self, a: isize, b: isize) -> bool {
        self.recs[a as usize].class == self.recs[b as usize].class
    }

    pub(super) fn class_at(&self, index: usize) -> usize {
        self.recs[index].class
    }

    pub(super) fn line(&self, index: usize) -> &[u8] {
        &self.recs[index].line
    }

    pub(super) fn line_count(&self) -> usize {
        self.recs.len()
    }
}

struct Class {
    line: Vec<u8>,
    len1: usize,
    len2: usize,
}

struct Classifier {
    classes: Vec<Class>,
    buckets: HashMap<u64, Vec<usize>>,
    flags: u32,
}

impl Classifier {
    fn new(flags: u32) -> Self {
        Self { classes: Vec::new(), buckets: HashMap::new(), flags }
    }

    fn classify(&mut self, pass: u8, line: Vec<u8>, hash: u64) -> usize {
        if let Some(bucket) = self.buckets.get(&hash) {
            for &index in bucket {
                if recmatch(&self.classes[index].line, &line, self.flags) {
                    if pass == 1 {
                        self.classes[index].len1 += 1;
                    } else {
                        self.classes[index].len2 += 1;
                    }
                    return index;
                }
            }
        }
        let index = self.classes.len();
        let (len1, len2) = if pass == 1 { (1, 0) } else { (0, 1) };
        self.classes.push(Class { line: line.clone(), len1, len2 });
        self.buckets.entry(hash).or_default().push(index);
        index
    }
}

fn hash_record_verbatim(line: &[u8]) -> u64 {
    let mut ha: u64 = 5381;
    for &byte in line {
        if byte == b'\n' {
            break;
        }
        ha = ha.wrapping_mul(33).wrapping_add(u64::from(byte));
    }
    ha
}

pub(crate) fn hash_record_with_whitespace(line: &[u8], flags: u32) -> u64 {
    let mut ha: u64 = 5381;
    let cr_at_eol_only = flags & XDF_WHITESPACE_FLAGS == XDF_IGNORE_CR_AT_EOL;
    let mut at = 0usize;
    while at < line.len() && line[at] != b'\n' {
        if cr_at_eol_only {
            if line[at] == b'\r' && at + 1 < line.len() && line[at + 1] == b'\n' {
                at += 1;
                continue;
            }
        } else if is_xdl_space(line[at]) {
            let ptr2 = at;
            while at + 1 < line.len() && is_xdl_space(line[at + 1]) && line[at + 1] != b'\n' {
                at += 1;
            }
            let at_eol = at + 1 >= line.len() || line[at + 1] == b'\n';
            if flags & XDF_IGNORE_WHITESPACE != 0 {
            } else if flags & XDF_IGNORE_WHITESPACE_CHANGE != 0 && !at_eol {
                ha = ha.wrapping_add(ha << 5);
                ha ^= u64::from(b' ');
            } else if flags & XDF_IGNORE_WHITESPACE_AT_EOL != 0 && !at_eol {
                for &byte in &line[ptr2..=at] {
                    ha = ha.wrapping_add(ha << 5);
                    ha ^= u64::from(byte);
                }
            }
            at += 1;
            continue;
        }
        ha = ha.wrapping_add(ha << 5);
        ha ^= u64::from(line[at]);
        at += 1;
    }
    ha
}

fn hash_record(line: &[u8], flags: u32) -> u64 {
    if flags & XDF_WHITESPACE_FLAGS != 0 {
        hash_record_with_whitespace(line, flags)
    } else {
        hash_record_verbatim(line)
    }
}

fn ends_with_optional_cr(line: &[u8], at: usize) -> bool {
    let mut len = line.len();
    let complete = len > 0 && line[len - 1] == b'\n';
    if complete {
        len -= 1;
    }
    if len == at {
        return true;
    }
    complete && len == at + 1 && line[at] == b'\r'
}

pub(crate) fn recmatch(l1: &[u8], l2: &[u8], flags: u32) -> bool {
    if l1 == l2 {
        return true;
    }
    if flags & XDF_WHITESPACE_FLAGS == 0 {
        return false;
    }
    let (mut i1, mut i2) = (0usize, 0usize);
    let (s1, s2) = (l1.len(), l2.len());
    if flags & XDF_IGNORE_WHITESPACE != 0 {
        while i1 < s1 && is_xdl_space(l1[i1]) {
            i1 += 1;
        }
        while i2 < s2 && is_xdl_space(l2[i2]) {
            i2 += 1;
        }
        while i1 < s1 && i2 < s2 {
            if l1[i1] != l2[i2] {
                return false;
            }
            i1 += 1;
            i2 += 1;
            while i1 < s1 && is_xdl_space(l1[i1]) {
                i1 += 1;
            }
            while i2 < s2 && is_xdl_space(l2[i2]) {
                i2 += 1;
            }
        }
    } else if flags & XDF_IGNORE_WHITESPACE_CHANGE != 0 {
        while i1 < s1 && i2 < s2 {
            if is_xdl_space(l1[i1]) && is_xdl_space(l2[i2]) {
                while i1 < s1 && is_xdl_space(l1[i1]) {
                    i1 += 1;
                }
                while i2 < s2 && is_xdl_space(l2[i2]) {
                    i2 += 1;
                }
                continue;
            }
            if l1[i1] != l2[i2] {
                return false;
            }
            i1 += 1;
            i2 += 1;
        }
    } else if flags & XDF_IGNORE_WHITESPACE_AT_EOL != 0 {
        while i1 < s1 && i2 < s2 && l1[i1] == l2[i2] {
            i1 += 1;
            i2 += 1;
        }
    } else if flags & XDF_IGNORE_CR_AT_EOL != 0 {
        while i1 < s1 && i2 < s2 && l1[i1] == l2[i2] {
            i1 += 1;
            i2 += 1;
        }
        return ends_with_optional_cr(l1, i1) && ends_with_optional_cr(l2, i2);
    }
    if i1 < s1 {
        while i1 < s1 && is_xdl_space(l1[i1]) {
            i1 += 1;
        }
        if s1 != i1 {
            return false;
        }
    }
    if i2 < s2 {
        while i2 < s2 && is_xdl_space(l2[i2]) {
            i2 += 1;
        }
        return s2 == i2;
    }
    true
}

fn lines(data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < data.len() {
        let end = data[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(data.len(), |offset| start + offset + 1);
        out.push(data[start..end].to_vec());
        start = end;
    }
    out
}

fn prepare_ctx(pass: u8, data: &[u8], flags: u32, classes: &mut Classifier) -> XdfFile {
    let mut file = XdfFile::new();
    for line in lines(data) {
        let hash = hash_record(&line, flags);
        let class = classes.classify(pass, line.clone(), hash);
        file.recs.push(Record { line, class });
    }
    file.changed = vec![false; file.recs.len()];
    file.dstart = 0;
    file.dend = file.recs.len() as isize - 1;
    file
}

fn bogosqrt(n: u64) -> u64 {
    let mut i: u64 = 1;
    let mut n = n;
    while n > 0 {
        i <<= 1;
        n >>= 2;
    }
    i
}

fn clean_mmatch(action: &[u8], i: isize, len: isize) -> bool {
    let mut s: isize = 0;
    let mut e: isize = len - 1;
    if i - s > XDL_SIMSCAN_WINDOW {
        s = i - XDL_SIMSCAN_WINDOW;
    }
    if e - i > XDL_SIMSCAN_WINDOW {
        e = i + XDL_SIMSCAN_WINDOW;
    }
    let mut r: isize = 1;
    let mut rdis0: isize = 0;
    let mut rpdis0: isize = 1;
    while (i - r) >= s {
        match action[(i - r) as usize] {
            DISCARD => rdis0 += 1,
            INVESTIGATE => rpdis0 += 1,
            _ => break,
        }
        r += 1;
    }
    if rdis0 == 0 {
        return false;
    }
    r = 1;
    let mut rdis1: isize = 0;
    let mut rpdis1: isize = 1;
    while (i + r) <= e {
        match action[(i + r) as usize] {
            DISCARD => rdis1 += 1,
            INVESTIGATE => rpdis1 += 1,
            _ => break,
        }
        r += 1;
    }
    if rdis1 == 0 {
        return false;
    }
    rdis1 += rdis0;
    rpdis1 += rpdis0;
    rpdis1 * XDL_KPDIS_RUN < (rpdis1 + rdis1)
}

fn cleanup_records(classes: &Classifier, file1: &mut XdfFile, file2: &mut XdfFile, flags: u32) {
    let need_min = flags & XDF_NEED_MINIMAL != 0;
    let off = file1.dstart;
    let len1 = file1.dend - off + 1;
    let len2 = file2.dend - off + 1;
    if len1 < 0 || len2 < 0 {
        file1.nreff = 0;
        file2.nreff = 0;
        file1.reference_index.clear();
        file2.reference_index.clear();
        return;
    }
    let len1 = len1 as usize;
    let len2 = len2 as usize;
    let mlim1 = if need_min {
        isize::MAX
    } else {
        bogosqrt(file1.recs.len() as u64).min(XDL_MAX_EQLIMIT as u64) as isize
    };
    let mlim2 = if need_min {
        isize::MAX
    } else {
        bogosqrt(file2.recs.len() as u64).min(XDL_MAX_EQLIMIT as u64) as isize
    };
    let mut action1 = vec![DISCARD; len1];
    for i in 0..len1 {
        let class = file1.recs[i + off as usize].class;
        let nm = classes.classes[class].len2;
        action1[i] = if nm == 0 { DISCARD } else if (nm as isize) < mlim1 { KEEP } else { INVESTIGATE };
    }
    let mut action2 = vec![DISCARD; len2];
    for i in 0..len2 {
        let class = file2.recs[i + off as usize].class;
        let nm = classes.classes[class].len1;
        action2[i] = if nm == 0 { DISCARD } else if (nm as isize) < mlim2 { KEEP } else { INVESTIGATE };
    }
    file1.reference_index.clear();
    file1.nreff = 0;
    for i in 0..len1 {
        let mut action = action1[i];
        if action == INVESTIGATE {
            action = if !clean_mmatch(&action1, i as isize, len1 as isize) {
                KEEP
            } else {
                DISCARD
            };
        }
        if action == KEEP {
            file1.reference_index.push(i + off as usize);
            file1.nreff += 1;
        } else if action == DISCARD {
            file1.set_changed((i + off as usize) as isize, true);
        }
    }
    file2.reference_index.clear();
    file2.nreff = 0;
    for i in 0..len2 {
        let mut action = action2[i];
        if action == INVESTIGATE {
            action = if !clean_mmatch(&action2, i as isize, len2 as isize) {
                KEEP
            } else {
                DISCARD
            };
        }
        if action == KEEP {
            file2.reference_index.push(i + off as usize);
            file2.nreff += 1;
        } else if action == DISCARD {
            file2.set_changed((i + off as usize) as isize, true);
        }
    }
}

fn trim_ends(file1: &mut XdfFile, file2: &mut XdfFile) {
    let lim = file1.recs.len().min(file2.recs.len());
    let mut i = 0usize;
    while i < lim && file1.recs[i].class == file2.recs[i].class {
        i += 1;
    }
    file1.dstart = i as isize;
    file2.dstart = i as isize;
    let remaining = lim - i;
    let mut j = 0usize;
    while j < remaining {
        let a = file1.recs.len() - 1 - j;
        let b = file2.recs.len() - 1 - j;
        if file1.recs[a].class != file2.recs[b].class {
            break;
        }
        j += 1;
    }
    file1.dend = file1.recs.len() as isize - j as isize - 1;
    file2.dend = file2.recs.len() as isize - j as isize - 1;
}

fn prepare_env(old: &[u8], new: &[u8], flags: u32) -> (XdfFile, XdfFile) {
    let mut classes = Classifier::new(flags);
    let mut file1 = prepare_ctx(1, old, flags, &mut classes);
    let mut file2 = prepare_ctx(2, new, flags, &mut classes);
    if flags & (XDF_PATIENCE_DIFF | XDF_HISTOGRAM_DIFF) == 0 {
        trim_ends(&mut file1, &mut file2);
        cleanup_records(&classes, &mut file1, &mut file2, flags);
    } else {
        file1.reference_index = (0..file1.recs.len()).collect();
        file1.nreff = file1.recs.len();
        file2.reference_index = (0..file2.recs.len()).collect();
        file2.nreff = file2.recs.len();
    }
    (file1, file2)
}

struct Kv {
    forward: Vec<isize>,
    backward: Vec<isize>,
    offset: isize,
}

impl Kv {
    fn new(n1: usize, n2: usize) -> Self {
        let offset = n2 as isize + 2;
        let size = n1 + n2 + 5;
        Self { forward: vec![0; size], backward: vec![0; size], offset }
    }

    fn f(&self, d: isize) -> isize {
        self.forward[(d + self.offset) as usize]
    }

    fn set_f(&mut self, d: isize, value: isize) {
        self.forward[(d + self.offset) as usize] = value;
    }

    fn b(&self, d: isize) -> isize {
        self.backward[(d + self.offset) as usize]
    }

    fn set_b(&mut self, d: isize, value: isize) {
        self.backward[(d + self.offset) as usize] = value;
    }
}

struct AlgoEnv {
    mxcost: isize,
    snake_cnt: isize,
    heur_min: isize,
}

struct Split {
    i1: isize,
    i2: isize,
    min_lo: bool,
    min_hi: bool,
}

fn split(
    file1: &XdfFile,
    off1: isize,
    lim1: isize,
    file2: &XdfFile,
    off2: isize,
    lim2: isize,
    kv: &mut Kv,
    need_min: bool,
    env: &AlgoEnv,
) -> Split {
    let dmin = off1 - lim2;
    let dmax = lim1 - off2;
    let fmid = off1 - off2;
    let bmid = lim1 - lim2;
    let odd = ((fmid - bmid) & 1) != 0;
    let mut fmin = fmid;
    let mut fmax = fmid;
    let mut bmin = bmid;
    let mut bmax = bmid;

    kv.set_f(fmid, off1);
    kv.set_b(bmid, lim1);

    let mut ec: isize = 1;
    loop {
        let mut got_snake = false;
        if fmin > dmin {
            fmin -= 1;
            kv.set_f(fmin - 1, -1);
        } else {
            fmin += 1;
        }
        if fmax < dmax {
            fmax += 1;
            kv.set_f(fmax + 1, -1);
        } else {
            fmax -= 1;
        }
        let mut d = fmax;
        while d >= fmin {
            let mut i1 = if kv.f(d - 1) >= kv.f(d + 1) { kv.f(d - 1) + 1 } else { kv.f(d + 1) };
            let prev1 = i1;
            let mut i2 = i1 - d;
            while i1 < lim1
                && i2 < lim2
                && file1.hash_at(i1 as usize) == file2.hash_at(i2 as usize)
            {
                i1 += 1;
                i2 += 1;
            }
            if i1 - prev1 > env.snake_cnt {
                got_snake = true;
            }
            kv.set_f(d, i1);
            if odd && bmin <= d && d <= bmax && kv.b(d) <= i1 {
                return Split { i1, i2, min_lo: true, min_hi: true };
            }
            d -= 2;
        }
        if bmin > dmin {
            bmin -= 1;
            kv.set_b(bmin - 1, XDL_LINE_MAX);
        } else {
            bmin += 1;
        }
        if bmax < dmax {
            bmax += 1;
            kv.set_b(bmax + 1, XDL_LINE_MAX);
        } else {
            bmax -= 1;
        }
        d = bmax;
        while d >= bmin {
            let mut i1 = if kv.b(d - 1) < kv.b(d + 1) { kv.b(d - 1) } else { kv.b(d + 1) - 1 };
            let prev1 = i1;
            let mut i2 = i1 - d;
            while i1 > off1
                && i2 > off2
                && file1.hash_at((i1 - 1) as usize) == file2.hash_at((i2 - 1) as usize)
            {
                i1 -= 1;
                i2 -= 1;
            }
            if prev1 - i1 > env.snake_cnt {
                got_snake = true;
            }
            kv.set_b(d, i1);
            if !odd && fmin <= d && d <= fmax && i1 <= kv.f(d) {
                return Split { i1, i2, min_lo: true, min_hi: true };
            }
            d -= 2;
        }
        if need_min {
            ec += 1;
            continue;
        }
        if got_snake && ec > env.heur_min {
            let mut best: isize = 0;
            let mut best_i1 = 0isize;
            let mut best_i2 = 0isize;
            let mut d = fmax;
            while d >= fmin {
                let dd = if d > fmid { d - fmid } else { fmid - d };
                let i1 = kv.f(d);
                let i2 = i1 - d;
                let v = (i1 - off1) + (i2 - off2) - dd;
                if v > XDL_K_HEUR * ec
                    && v > best
                    && off1 + env.snake_cnt <= i1
                    && i1 < lim1
                    && off2 + env.snake_cnt <= i2
                    && i2 < lim2
                {
                    let mut k = 1isize;
                    while k < env.snake_cnt
                        && i1 - k >= off1
                        && i2 - k >= off2
                        && file1.hash_at((i1 - k) as usize) == file2.hash_at((i2 - k) as usize)
                    {
                        k += 1;
                    }
                    if k == env.snake_cnt
                        && i1 - k >= off1
                        && i2 - k >= off2
                        && file1.hash_at((i1 - k) as usize) == file2.hash_at((i2 - k) as usize)
                    {
                        best = v;
                        best_i1 = i1;
                        best_i2 = i2;
                    }
                }
                d -= 2;
            }
            if best > 0 {
                return Split { i1: best_i1, i2: best_i2, min_lo: true, min_hi: false };
            }
            best = 0;
            let mut d = bmax;
            while d >= bmin {
                let dd = if d > bmid { d - bmid } else { bmid - d };
                let i1 = kv.b(d);
                let i2 = i1 - d;
                let v = (lim1 - i1) + (lim2 - i2) - dd;
                if v > XDL_K_HEUR * ec
                    && v > best
                    && off1 < i1
                    && i1 <= lim1 - env.snake_cnt
                    && off2 < i2
                    && i2 <= lim2 - env.snake_cnt
                {
                    let mut k = 0isize;
                    while k < env.snake_cnt
                        && i1 + k < lim1
                        && i2 + k < lim2
                        && file1.hash_at((i1 + k) as usize) == file2.hash_at((i2 + k) as usize)
                    {
                        if k == env.snake_cnt - 1 {
                            best = v;
                            best_i1 = i1;
                            best_i2 = i2;
                            break;
                        }
                        k += 1;
                    }
                }
                d -= 2;
            }
            if best > 0 {
                return Split { i1: best_i1, i2: best_i2, min_lo: false, min_hi: true };
            }
        }
        if ec >= env.mxcost {
            let mut fbest: isize = -1;
            let mut fbest1: isize = -1;
            let mut d = fmax;
            while d >= fmin {
                let mut i1 = kv.f(d).min(lim1);
                let mut i2 = i1 - d;
                if lim2 < i2 {
                    i1 = lim2 + d;
                    i2 = lim2;
                }
                if fbest < i1 + i2 {
                    fbest = i1 + i2;
                    fbest1 = i1;
                }
                d -= 2;
            }
            let mut bbest: isize = XDL_LINE_MAX;
            let mut bbest1: isize = XDL_LINE_MAX;
            let mut d = bmax;
            while d >= bmin {
                let mut i1 = off1.max(kv.b(d));
                let mut i2 = i1 - d;
                if i2 < off2 {
                    i1 = off2 + d;
                    i2 = off2;
                }
                if i1 + i2 < bbest {
                    bbest = i1 + i2;
                    bbest1 = i1;
                }
                d -= 2;
            }
            if (lim1 + lim2) - bbest < fbest - (off1 + off2) {
                return Split { i1: fbest1, i2: fbest - fbest1, min_lo: true, min_hi: false };
            }
            return Split { i1: bbest1, i2: bbest - bbest1, min_lo: false, min_hi: true };
        }
        ec += 1;
    }
}

fn recs_cmp(
    file1: &mut XdfFile,
    off1: isize,
    lim1: isize,
    file2: &mut XdfFile,
    off2: isize,
    lim2: isize,
    kv: &mut Kv,
    need_min: bool,
    env: &AlgoEnv,
) {
    let mut off1 = off1;
    let mut lim1 = lim1;
    let mut off2 = off2;
    let mut lim2 = lim2;
    while off1 < lim1
        && off2 < lim2
        && file1.hash_at(off1 as usize) == file2.hash_at(off2 as usize)
    {
        off1 += 1;
        off2 += 1;
    }
    while off1 < lim1
        && off2 < lim2
        && file1.hash_at((lim1 - 1) as usize) == file2.hash_at((lim2 - 1) as usize)
    {
        lim1 -= 1;
        lim2 -= 1;
    }
    if off1 == lim1 {
        while off2 < lim2 {
            let index = file2.reference_index[off2 as usize] as isize;
            file2.set_changed(index, true);
            off2 += 1;
        }
    } else if off2 == lim2 {
        while off1 < lim1 {
            let index = file1.reference_index[off1 as usize] as isize;
            file1.set_changed(index, true);
            off1 += 1;
        }
    } else {
        let spl = split(
            file1, off1, lim1, file2, off2, lim2, kv, need_min, env,
        );
        recs_cmp(file1, off1, spl.i1, file2, off2, spl.i2, kv, spl.min_lo, env);
        recs_cmp(file1, spl.i1, lim1, file2, spl.i2, lim2, kv, spl.min_hi, env);
    }
}

/// Upstream `xdl_fall_back_diff`: runs the classic Myers algorithm on one range of two
/// prepared files and records its changes in them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn classic_diff(
    file1: &mut XdfFile,
    off1: isize,
    lim1: isize,
    file2: &mut XdfFile,
    off2: isize,
    lim2: isize,
    flags: u32,
) {
    let n1 = (lim1 - off1).max(0) as usize;
    let n2 = (lim2 - off2).max(0) as usize;
    if n1 == 0 {
        for at in 0..n2 as isize {
            file2.set_changed(off2 + at, true);
        }
        return;
    }
    if n2 == 0 {
        for at in 0..n1 as isize {
            file1.set_changed(off1 + at, true);
        }
        return;
    }
    let mut sub1 = XdfFile::new();
    sub1.recs = file1.recs[off1 as usize..lim1 as usize].to_vec();
    sub1.changed = vec![false; n1];
    sub1.reference_index = (0..n1).collect();
    sub1.nreff = n1;
    let mut sub2 = XdfFile::new();
    sub2.recs = file2.recs[off2 as usize..lim2 as usize].to_vec();
    sub2.changed = vec![false; n2];
    sub2.reference_index = (0..n2).collect();
    sub2.nreff = n2;
    let ndiags = (n1 + n2 + 3) as u64;
    let mxcost = (bogosqrt(ndiags) as isize).max(XDL_MAX_COST_MIN);
    let env = AlgoEnv { mxcost, snake_cnt: XDL_SNAKE_CNT, heur_min: XDL_HEUR_MIN_COST };
    let mut kv = Kv::new(n1, n2);
    recs_cmp(
        &mut sub1,
        0,
        n1 as isize,
        &mut sub2,
        0,
        n2 as isize,
        &mut kv,
        flags & XDF_NEED_MINIMAL != 0,
        &env,
    );
    for at in 0..n1 as isize {
        if sub1.is_changed(at) {
            file1.set_changed(off1 + at, true);
        }
    }
    for at in 0..n2 as isize {
        if sub2.is_changed(at) {
            file2.set_changed(off2 + at, true);
        }
    }
}

fn do_diff(old: &[u8], new: &[u8], flags: u32, anchors: &[Vec<u8>]) -> (XdfFile, XdfFile) {
    let (mut file1, mut file2) = prepare_env(old, new, flags);
    if flags & XDF_PATIENCE_DIFF != 0 {
        super::patience::do_patience_diff(&mut file1, &mut file2, flags, anchors);
        return (file1, file2);
    }
    if flags & XDF_HISTOGRAM_DIFF != 0 {
        super::histogram::do_histogram_diff(&mut file1, &mut file2, flags);
        return (file1, file2);
    }
    let n1 = file1.nreff;
    let n2 = file2.nreff;
    let ndiags = (n1 + n2 + 3) as u64;
    let mxcost = (bogosqrt(ndiags) as isize).max(XDL_MAX_COST_MIN);
    let env = AlgoEnv { mxcost, snake_cnt: XDL_SNAKE_CNT, heur_min: XDL_HEUR_MIN_COST };
    let mut kv = Kv::new(n1, n2);
    recs_cmp(
        &mut file1,
        0,
        n1 as isize,
        &mut file2,
        0,
        n2 as isize,
        &mut kv,
        flags & XDF_NEED_MINIMAL != 0,
        &env,
    );
    (file1, file2)
}

#[derive(Clone, Copy)]
struct Group {
    start: isize,
    end: isize,
}

fn group_init(xdf: &XdfFile) -> Group {
    let mut end = 0isize;
    while xdf.is_changed(end) {
        end += 1;
    }
    Group { start: 0, end }
}

fn group_next(xdf: &XdfFile, g: &mut Group) -> bool {
    if g.end == xdf.recs.len() as isize {
        return false;
    }
    g.start = g.end + 1;
    g.end = g.start;
    while xdf.is_changed(g.end) {
        g.end += 1;
    }
    true
}

fn group_previous(xdf: &XdfFile, g: &mut Group) -> bool {
    if g.start == 0 {
        return false;
    }
    g.end = g.start - 1;
    g.start = g.end;
    while xdf.is_changed(g.start - 1) {
        g.start -= 1;
    }
    true
}

fn group_slide_down(xdf: &mut XdfFile, g: &mut Group) -> bool {
    if g.end < xdf.recs.len() as isize && xdf.rec_match(g.start, g.end) {
        let old_start = g.start;
        let old_end = g.end;
        xdf.set_changed(old_start, false);
        g.start = old_start + 1;
        xdf.set_changed(old_end, true);
        g.end = old_end + 1;
        while xdf.is_changed(g.end) {
            g.end += 1;
        }
        true
    } else {
        false
    }
}

fn group_slide_up(xdf: &mut XdfFile, g: &mut Group) -> bool {
    if g.start > 0 && xdf.rec_match(g.start - 1, g.end - 1) {
        xdf.set_changed(g.start - 1, true);
        g.start -= 1;
        xdf.set_changed(g.end - 1, false);
        g.end -= 1;
        while xdf.is_changed(g.start - 1) {
            g.start -= 1;
        }
        true
    } else {
        false
    }
}

fn get_indent(line: &[u8]) -> i32 {
    const MAX_INDENT: i32 = 200;
    let mut ret = 0i32;
    for &byte in line {
        if !is_xdl_space(byte) {
            return ret;
        } else if byte == b' ' {
            ret += 1;
        } else if byte == b'\t' {
            ret += 8 - ret % 8;
        }
        if ret >= MAX_INDENT {
            return MAX_INDENT;
        }
    }
    -1
}

#[derive(Default)]
struct SplitMeasurement {
    end_of_file: bool,
    indent: i32,
    pre_blank: i32,
    pre_indent: i32,
    post_blank: i32,
    post_indent: i32,
}

const MAX_BLANKS: i32 = 20;

fn measure_split(xdf: &XdfFile, split: isize, m: &mut SplitMeasurement) {
    let nrec = xdf.recs.len() as isize;
    if split >= nrec {
        m.end_of_file = true;
        m.indent = -1;
    } else {
        m.end_of_file = false;
        m.indent = if split < 0 { -1 } else { get_indent(&xdf.recs[split as usize].line) };
    }
    m.pre_blank = 0;
    m.pre_indent = -1;
    let mut i = split - 1;
    while i >= 0 {
        m.pre_indent = get_indent(&xdf.recs[i as usize].line);
        if m.pre_indent != -1 {
            break;
        }
        m.pre_blank += 1;
        if m.pre_blank == MAX_BLANKS {
            m.pre_indent = 0;
            break;
        }
        i -= 1;
    }
    m.post_blank = 0;
    m.post_indent = -1;
    let mut i = split + 1;
    while i < nrec {
        m.post_indent = get_indent(&xdf.recs[i as usize].line);
        if m.post_indent != -1 {
            break;
        }
        m.post_blank += 1;
        if m.post_blank == MAX_BLANKS {
            m.post_indent = 0;
            break;
        }
        i += 1;
    }
}

#[derive(Default, Clone, Copy)]
struct SplitScore {
    effective_indent: i32,
    penalty: i32,
}

fn score_add_split(m: &SplitMeasurement, s: &mut SplitScore) {
    const START_OF_FILE_PENALTY: i32 = 1;
    const END_OF_FILE_PENALTY: i32 = 21;
    const TOTAL_BLANK_WEIGHT: i32 = -30;
    const POST_BLANK_WEIGHT: i32 = 6;
    const RELATIVE_INDENT_PENALTY: i32 = -4;
    const RELATIVE_INDENT_WITH_BLANK_PENALTY: i32 = 10;
    const RELATIVE_OUTDENT_PENALTY: i32 = 24;
    const RELATIVE_OUTDENT_WITH_BLANK_PENALTY: i32 = 17;
    const RELATIVE_DEDENT_PENALTY: i32 = 23;
    const RELATIVE_DEDENT_WITH_BLANK_PENALTY: i32 = 17;

    if m.pre_indent == -1 && m.pre_blank == 0 {
        s.penalty += START_OF_FILE_PENALTY;
    }
    if m.end_of_file {
        s.penalty += END_OF_FILE_PENALTY;
    }
    let post_blank = if m.indent == -1 { 1 + m.post_blank } else { 0 };
    let total_blank = m.pre_blank + post_blank;
    s.penalty += TOTAL_BLANK_WEIGHT * total_blank;
    s.penalty += POST_BLANK_WEIGHT * post_blank;
    let indent = if m.indent != -1 { m.indent } else { m.post_indent };
    let any_blanks = total_blank != 0;
    s.effective_indent += indent;
    if indent == -1 || m.pre_indent == -1 {
    } else if indent > m.pre_indent {
        s.penalty += if any_blanks {
            RELATIVE_INDENT_WITH_BLANK_PENALTY
        } else {
            RELATIVE_INDENT_PENALTY
        };
    } else if indent == m.pre_indent {
    } else if m.post_indent != -1 && m.post_indent > indent {
        s.penalty += if any_blanks {
            RELATIVE_OUTDENT_WITH_BLANK_PENALTY
        } else {
            RELATIVE_OUTDENT_PENALTY
        };
    } else {
        s.penalty += if any_blanks {
            RELATIVE_DEDENT_WITH_BLANK_PENALTY
        } else {
            RELATIVE_DEDENT_PENALTY
        };
    }
}

fn score_cmp(s1: &SplitScore, s2: &SplitScore) -> i32 {
    const INDENT_WEIGHT: i32 = 60;
    let cmp_indents = i32::from(s1.effective_indent > s2.effective_indent)
        - i32::from(s1.effective_indent < s2.effective_indent);
    INDENT_WEIGHT * cmp_indents + (s1.penalty - s2.penalty)
}

fn change_compact(xdf: &mut XdfFile, xdfo: &mut XdfFile, flags: u32) {
    let mut g = group_init(xdf);
    let mut go = group_init(xdfo);
    loop {
        if g.end != g.start {
            let g_orig = g;
            let mut groupsize_initial;
            let mut earliest_end;
            let mut end_matching_other: isize;
            loop {
                let groupsize = g.end - g.start;
                end_matching_other = -1;
                while group_slide_up(xdf, &mut g) {
                    if !group_previous(xdfo, &mut go) {
                        return;
                    }
                }
                earliest_end = g.end;
                if go.end > go.start {
                    end_matching_other = g.end;
                }
                loop {
                    if !group_slide_down(xdf, &mut g) {
                        break;
                    }
                    if !group_next(xdfo, &mut go) {
                        return;
                    }
                    if go.end > go.start {
                        end_matching_other = g.end;
                    }
                }
                groupsize_initial = groupsize;
                if g.end - g.start == groupsize {
                    break;
                }
            }
            if g.end == earliest_end {
            } else if end_matching_other != -1 {
                while go.end == go.start {
                    if !group_slide_up(xdf, &mut g) {
                        return;
                    }
                    if !group_previous(xdfo, &mut go) {
                        return;
                    }
                }
            } else if flags & XDF_INDENT_HEURISTIC != 0 {
                const INDENT_HEURISTIC_MAX_SLIDING: isize = 100;
                let mut best_shift: isize = -1;
                let mut best_score = SplitScore::default();
                let mut shift = earliest_end;
                if g.end - groupsize_initial - 1 > shift {
                    shift = g.end - groupsize_initial - 1;
                }
                if g.end - INDENT_HEURISTIC_MAX_SLIDING > shift {
                    shift = g.end - INDENT_HEURISTIC_MAX_SLIDING;
                }
                while shift <= g.end {
                    let mut m = SplitMeasurement::default();
                    let mut score = SplitScore::default();
                    measure_split(xdf, shift, &mut m);
                    score_add_split(&m, &mut score);
                    measure_split(xdf, shift - groupsize_initial, &mut m);
                    score_add_split(&m, &mut score);
                    if best_shift == -1 || score_cmp(&score, &best_score) <= 0 {
                        best_score = score;
                        best_shift = shift;
                    }
                    shift += 1;
                }
                while g.end > best_shift {
                    if !group_slide_up(xdf, &mut g) {
                        return;
                    }
                    if !group_previous(xdfo, &mut go) {
                        return;
                    }
                }
            }
            if go.end != go.start
                && flags & XDF_HISTOGRAM_DIFF != 0
                && (g.start != g_orig.start || g.end != g_orig.end)
            {
                rediff_classic(
                    xdf,
                    xdfo,
                    flags & !super::XDF_DIFF_ALGORITHM_MASK,
                    g.start,
                    g.end,
                    go.start,
                    go.end,
                );
            }
        }
        if !group_next(xdf, &mut g) {
            break;
        }
        if !group_next(xdfo, &mut go) {
            break;
        }
    }
}

fn rediff_classic(
    file1: &mut XdfFile,
    file2: &mut XdfFile,
    flags: u32,
    off1: isize,
    lim1: isize,
    off2: isize,
    lim2: isize,
) {
    let n1 = (lim1 - off1).max(0) as usize;
    let n2 = (lim2 - off2).max(0) as usize;
    let mut sub1 = XdfFile::new();
    sub1.recs = file1.recs[off1 as usize..lim1 as usize].to_vec();
    sub1.changed = vec![false; n1];
    sub1.reference_index = (0..n1).collect();
    sub1.nreff = n1;
    let mut sub2 = XdfFile::new();
    sub2.recs = file2.recs[off2 as usize..lim2 as usize].to_vec();
    sub2.changed = vec![false; n2];
    sub2.reference_index = (0..n2).collect();
    sub2.nreff = n2;
    if n1 == 0 {
        for at in 0..n2 {
            sub2.changed[at] = true;
        }
    } else if n2 == 0 {
        for at in 0..n1 {
            sub1.changed[at] = true;
        }
    } else {
        let ndiags = (n1 + n2 + 3) as u64;
        let mxcost = (bogosqrt(ndiags) as isize).max(XDL_MAX_COST_MIN);
        let env = AlgoEnv { mxcost, snake_cnt: XDL_SNAKE_CNT, heur_min: XDL_HEUR_MIN_COST };
        let mut kv = Kv::new(n1, n2);
        recs_cmp(
            &mut sub1,
            0,
            n1 as isize,
            &mut sub2,
            0,
            n2 as isize,
            &mut kv,
            flags & XDF_NEED_MINIMAL != 0,
            &env,
        );
    }
    for at in 0..n1 {
        file1.changed[off1 as usize + at] = sub1.changed[at];
    }
    for at in 0..n2 {
        file2.changed[off2 as usize + at] = sub2.changed[at];
    }
}

fn build_script(
    file1: &XdfFile,
    file2: &XdfFile,
    flags: u32,
    ignore_regex: &[crate::regex::Regex],
) -> Vec<Change> {
    let mut changes = Vec::new();
    let mut i1 = file1.recs.len() as isize;
    let mut i2 = file2.recs.len() as isize;
    while i1 >= 0 || i2 >= 0 {
        if file1.is_changed(i1 - 1) || file2.is_changed(i2 - 1) {
            let l1 = i1;
            let l2 = i2;
            while file1.is_changed(i1 - 1) {
                i1 -= 1;
            }
            while file2.is_changed(i2 - 1) {
                i2 -= 1;
            }
            let mut change = Change {
                i1: i1 as usize,
                i2: i2 as usize,
                chg1: (l1 - i1) as usize,
                chg2: (l2 - i2) as usize,
                ignore: false,
            };
            let blank = |file: &XdfFile, start: usize, count: usize| {
                (start..start + count).all(|i| super::blank_line(&file.recs[i].line, flags))
            };
            change.ignore = flags & super::XDF_IGNORE_BLANK_LINES != 0
                && blank(file1, change.i1, change.chg1)
                && blank(file2, change.i2, change.chg2);
            if !change.ignore && !ignore_regex.is_empty() {
                let matches = |file: &XdfFile, start: usize, count: usize| {
                    (start..start + count).all(|i| {
                        ignore_regex
                            .iter()
                            .any(|regex| regex.is_match(&file.recs[i].line).unwrap_or(false))
                    })
                };
                change.ignore = matches(file1, change.i1, change.chg1)
                    && matches(file2, change.i2, change.chg2);
            }
            changes.push(change);
        }
        i1 -= 1;
        i2 -= 1;
    }
    changes.reverse();
    changes
}

pub(crate) fn edit_script_ignoring(
    old: &[u8],
    new: &[u8],
    flags: u32,
    ignore_regex: &[crate::regex::Regex],
    anchors: &[Vec<u8>],
) -> Vec<Change> {
    let (mut file1, mut file2) = do_diff(old, new, flags, anchors);
    change_compact(&mut file1, &mut file2, flags);
    change_compact(&mut file2, &mut file1, flags);
    build_script(&file1, &file2, flags, ignore_regex)
}
