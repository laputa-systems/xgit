//! Commit graph drawing for `log --graph`, ported from upstream `graph.c`.

use std::collections::HashSet;

use crate::color;
use crate::config::Config;
use crate::oid::Oid;
use crate::revwalk::{BOUNDARY, PATCHSAME, SYMMETRIC_LEFT, UNINTERESTING};

#[derive(Clone, Debug)]
pub struct GraphCommit {
    pub oid: Oid,
    pub date: i64,
    pub author_date: i64,
    pub flags: u32,
    pub parents: Vec<Oid>,
}

/// Options the graph needs from the walk.
#[derive(Clone, Debug)]
pub struct GraphOptions {
    pub use_color: bool,
    pub left_right: bool,
    pub cherry_mark: bool,
    pub boundary: bool,
    pub first_parent_only: bool,
    pub max_lanes: i64,
    pub indent: bool,
    pub color_list: Vec<Vec<u8>>,
}

impl GraphOptions {
    #[allow(clippy::too_many_arguments)]
    pub fn from_config(
        config: &Config,
        use_color: bool,
        left_right: bool,
        cherry_mark: bool,
        boundary: bool,
        first_parent_only: bool,
        max_lanes: i64,
        indent: bool,
    ) -> Self {
        let mut color_list = Vec::new();
        if let Some(value) = config.string("log.graphcolors").ok().flatten() {
            for piece in value.split(|&byte| byte == b',') {
                if let Some(parsed) = color::parse(piece) {
                    color_list.push(parsed);
                }
            }
            color_list.push(color::parse(b"reset").unwrap_or_default());
        } else {
            for name in [
                b"red".as_slice(),
                b"green",
                b"yellow",
                b"blue",
                b"magenta",
                b"cyan",
                b"bold red",
                b"bold green",
                b"bold yellow",
                b"bold blue",
                b"bold magenta",
                b"bold cyan",
                b"reset",
            ] {
                color_list.push(color::parse(name).unwrap_or_default());
            }
        }
        Self {
            use_color,
            left_right,
            cherry_mark,
            boundary,
            first_parent_only,
            max_lanes,
            indent,
            color_list,
        }
    }
}

#[derive(Clone, Debug)]
struct Column {
    commit: Oid,
    color: usize,
    is_merge_parent: bool,
}

impl Default for Column {
    fn default() -> Self {
        Self {
            commit: Oid::null(crate::oid::HashKind::Sha1),
            color: 0,
            is_merge_parent: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GraphState {
    Padding,
    Skip,
    PreCommit,
    PreRoot,
    Commit,
    PostMerge,
    Collapsing,
}

struct GraphLine<'a> {
    buf: &'a mut Vec<u8>,
    width: usize,
    colors: &'a [Vec<u8>],
    colors_max: usize,
}

impl GraphLine<'_> {
    fn addch(&mut self, c: u8) {
        self.buf.push(c);
        self.width += 1;
    }

    fn addchars(&mut self, c: u8, n: usize) {
        self.buf.extend(std::iter::repeat_n(c, n));
        self.width += n;
    }

    fn addstr(&mut self, s: &[u8]) {
        self.buf.extend_from_slice(s);
        self.width += s.len();
    }

    fn addcolor(&mut self, color: usize) {
        self.buf.extend_from_slice(&self.colors[color]);
    }

    fn write_column(&mut self, column: &Column, ch: u8) {
        if column.color < self.colors_max {
            self.addcolor(column.color);
        }
        self.addch(ch);
        if column.color < self.colors_max {
            self.addcolor(self.colors_max);
        }
    }

    fn write_column_color(&mut self, color: usize, ch: u8) {
        if color < self.colors_max {
            self.addcolor(color);
        }
        self.addch(ch);
        if color < self.colors_max {
            self.addcolor(self.colors_max);
        }
    }
}

pub struct Graph {
    options: GraphOptions,
    commit: Option<GraphCommit>,
    num_parents: usize,
    width: i32,
    expansion_row: i32,
    state: GraphState,
    prev_state: GraphState,
    commit_index: i32,
    prev_commit_index: i32,
    merge_layout: i32,
    edges_added: i32,
    prev_edges_added: i32,
    column_capacity: usize,
    num_columns: usize,
    num_new_columns: usize,
    mapping_size: usize,
    columns: Vec<Column>,
    new_columns: Vec<Column>,
    mapping: Vec<i32>,
    old_mapping: Vec<i32>,
    default_column_color: usize,
    lookahead: Vec<GraphCommit>,
    is_visual_root: bool,
    visual_root_depth: i32,
    visual_root_cascade: bool,
    commit_in_columns: bool,
    colors_max: usize,
    interesting: HashSet<Oid>,
    child_shown: HashSet<Oid>,
}

impl Graph {
    pub fn new(
        options: GraphOptions,
        interesting: HashSet<Oid>,
        child_shown: HashSet<Oid>,
    ) -> Self {
        let colors_max = options.color_list.len().saturating_sub(1);
        Self {
            options,
            commit: None,
            num_parents: 0,
            width: 0,
            expansion_row: 0,
            state: GraphState::Padding,
            prev_state: GraphState::Padding,
            commit_index: 0,
            prev_commit_index: 0,
            merge_layout: 0,
            edges_added: 0,
            prev_edges_added: 0,
            column_capacity: 30,
            num_columns: 0,
            num_new_columns: 0,
            mapping_size: 0,
            columns: vec![Column::default(); 30],
            new_columns: vec![Column::default(); 30],
            mapping: vec![-1; 60],
            old_mapping: vec![-1; 60],
            default_column_color: colors_max.saturating_sub(1),
            lookahead: Vec::new(),
            is_visual_root: false,
            visual_root_depth: 0,
            visual_root_cascade: false,
            commit_in_columns: false,
            colors_max,
            interesting,
            child_shown,
        }
    }

    pub fn width(&self) -> usize {
        self.width.max(0) as usize
    }

    pub fn is_finished(&self) -> bool {
        self.state == GraphState::Padding
    }

    fn needs_truncation(&self, lane: i32) -> bool {
        let max = self.options.max_lanes;
        max > 0 && i64::from(lane) >= max
    }

    fn is_interesting(&self, oid: Oid) -> bool {
        if self.lookahead.iter().any(|commit| commit.oid == oid) {
            return true;
        }
        if self.options.boundary && self.child_shown.contains(&oid) {
            return true;
        }
        self.interesting.contains(&oid)
    }

    fn interesting_parents(&self) -> Vec<Oid> {
        let Some(commit) = &self.commit else { return Vec::new() };
        if commit.parents.is_empty() {
            return Vec::new();
        }
        if self.options.first_parent_only {
            let first = commit.parents[0];
            return if self.is_interesting(first) { vec![first] } else { Vec::new() };
        }
        commit
            .parents
            .iter()
            .copied()
            .filter(|parent| self.is_interesting(*parent))
            .collect()
    }

    fn current_column_color(&self) -> usize {
        if !self.options.use_color {
            self.colors_max
        } else {
            self.default_column_color
        }
    }

    fn increment_column_color(&mut self) {
        let modulus = self.colors_max.max(1);
        self.default_column_color = (self.default_column_color + 1) % modulus;
    }

    fn find_commit_color(&self, commit: Oid) -> usize {
        for column in &self.columns[..self.num_columns] {
            if column.commit == commit {
                return column.color;
            }
        }
        self.current_column_color()
    }

    fn find_new_column_by_commit(&self, commit: Oid) -> i32 {
        for (index, column) in self.new_columns[..self.num_new_columns].iter().enumerate() {
            if column.commit == commit {
                return index as i32;
            }
        }
        -1
    }

    fn ensure_capacity(&mut self, columns: usize) {
        if self.column_capacity >= columns {
            return;
        }
        while self.column_capacity < columns {
            self.column_capacity *= 2;
        }
        self.columns.resize(self.column_capacity, Column::default());
        self.new_columns.resize(self.column_capacity, Column::default());
        self.mapping.resize(self.column_capacity * 2, -1);
        self.old_mapping.resize(self.column_capacity * 2, -1);
    }

    fn mapping_at(&self, index: i32) -> i32 {
        if index < 0 {
            return -1;
        }
        self.mapping.get(index as usize).copied().unwrap_or(-1)
    }

    fn set_mapping(&mut self, index: i32, value: i32) {
        if index >= 0 && (index as usize) < self.mapping.len() {
            self.mapping[index as usize] = value;
        }
    }

    fn insert_into_new_columns(&mut self, commit: Oid, idx: i32) {
        let initial_merge_layout = self.merge_layout;
        let mut i = self.find_new_column_by_commit(commit);
        if i < 0 {
            i = self.num_new_columns as i32;
            self.num_new_columns += 1;
            if self.num_new_columns > self.column_capacity {
                self.ensure_capacity(self.num_new_columns + 1);
            }
            let color = self.find_commit_color(commit);
            self.new_columns[i as usize] = Column { commit, color, is_merge_parent: false };
        }
        let mapping_idx;
        if self.num_parents > 1 && idx > -1 && self.merge_layout == -1 {
            let dist = idx - i;
            let shift = if dist > 1 { 2 * dist - 3 } else { 1 };
            self.merge_layout = if dist > 0 { 0 } else { 1 };
            self.edges_added = self.num_parents as i32 + self.merge_layout - 2;
            let idx = self.width + (self.merge_layout - 1) * shift;
            self.width += 2 * self.merge_layout;
            mapping_idx = idx;
        } else if idx < 0
            && self.edges_added > 0
            && i == self.mapping_at(self.width - 2)
        {
            mapping_idx = self.width - 2;
            self.edges_added = -1;
        } else {
            mapping_idx = self.width;
            self.width += 2;
        }
        self.set_mapping(mapping_idx, i);
        if self.num_parents > 1 && initial_merge_layout >= 0 && idx > -1 {
            self.new_columns[i as usize].is_merge_parent = true;
        }
    }

    fn update_columns(&mut self) {
        std::mem::swap(&mut self.columns, &mut self.new_columns);
        self.num_columns = self.num_new_columns;
        self.num_new_columns = 0;
        let max_new_columns = self.num_columns + self.num_parents;
        self.ensure_capacity(max_new_columns + 2);
        self.mapping_size = 2 * max_new_columns;
        for index in 0..self.mapping_size {
            self.mapping[index] = -1;
        }
        self.width = 0;
        self.prev_edges_added = self.edges_added;
        self.edges_added = 0;
        let interesting_parents = self.interesting_parents();
        let mut seen_this = false;
        let mut is_commit_in_columns = true;
        let current = self.commit.as_ref().map(|commit| commit.oid);
        let mut i = 0usize;
        while i <= self.num_columns {
            let col_commit;
            if i == self.num_columns {
                if seen_this {
                    break;
                }
                is_commit_in_columns = false;
                col_commit = current.unwrap_or(Oid::null(crate::oid::HashKind::Sha1));
            } else {
                col_commit = self.columns[i].commit;
            }
            if Some(col_commit) == current {
                seen_this = true;
                self.commit_index = i as i32;
                self.merge_layout = -1;
                for parent in &interesting_parents {
                    if self.num_parents > 1 || !is_commit_in_columns {
                        self.increment_column_color();
                    }
                    self.insert_into_new_columns(*parent, i as i32);
                }
                if self.num_parents == 0 {
                    self.width += 2;
                }
            } else {
                let inherited = self.columns[i].is_merge_parent;
                self.insert_into_new_columns(col_commit, -1);
                let j = self.find_new_column_by_commit(col_commit);
                if j >= 0 && inherited {
                    self.new_columns[j as usize].is_merge_parent = true;
                }
            }
            i += 1;
        }
        self.commit_in_columns = is_commit_in_columns;
        if self.options.max_lanes > 0 {
            let max_width = self.options.max_lanes as i32 * 2 + 2;
            if self.width > max_width {
                self.width = max_width;
            }
        }
        while self.mapping_size > 1 && self.mapping[self.mapping_size - 1] < 0 {
            self.mapping_size -= 1;
        }
    }

    fn num_dashed_parents(&self) -> i32 {
        self.num_parents as i32 + self.merge_layout - 3
    }

    fn num_expansion_rows(&self) -> i32 {
        self.num_dashed_parents() * 2
    }

    fn needs_pre_commit_line(&self) -> bool {
        self.num_parents >= 3
            && self.commit_index < (self.num_columns as i32 - 1)
            && self.expansion_row < self.num_expansion_rows()
    }

    fn is_visual_root_candidate(&self, commit: &GraphCommit) -> bool {
        if commit.flags & BOUNDARY != 0 {
            return false;
        }
        for parent in &commit.parents {
            if self.is_interesting(*parent) {
                return false;
            }
        }
        true
    }

    fn is_visual_root(&self, flags: &LookaheadFlags) -> bool {
        let Some(commit) = &self.commit else { return false };
        if !self.is_visual_root_candidate(commit) {
            return false;
        }
        if self.commit_in_columns
            && let Some(column) = self.columns.get(self.commit_index as usize)
            && column.is_merge_parent
        {
            return false;
        }
        self.commit_index + 1 >= self.num_columns as i32
            && flags.is_next_visible
            && (!flags.next_has_column || self.visual_root_depth > 0)
    }

    fn peek_next_visible(&self) -> LookaheadFlags {
        let mut flags = LookaheadFlags::default();
        if self.lookahead.is_empty() {
            return flags;
        }
        flags.is_next_visible = true;
        flags.next_has_column =
            self.find_new_column_by_commit(self.lookahead[0].oid) >= 0;
        if !self.is_visual_root_candidate(&self.lookahead[0]) {
            return flags;
        }
        if self.lookahead.len() >= 2 {
            flags.is_next_visual_root = true;
        }
        flags
    }

    fn needs_pre_root_line(&self) -> bool {
        self.commit_in_columns
            && self.is_visual_root
            && self.num_columns > 0
            && !self.visual_root_cascade
            && self.options.indent
    }

    pub fn update(&mut self, commit: &GraphCommit, lookahead: &[GraphCommit]) {
        self.lookahead = lookahead.to_vec();
        self.commit = Some(commit.clone());
        self.num_parents = self.interesting_parents().len();
        self.prev_commit_index = self.commit_index;
        self.update_columns();
        let flags = self.peek_next_visible();
        self.is_visual_root = self.is_visual_root(&flags);
        if self.is_visual_root {
            if self.visual_root_depth == 0 && flags.is_next_visual_root {
                self.visual_root_cascade = true;
            }
            if !flags.is_next_visual_root
                && self.visual_root_depth != 0
                && self.visual_root_depth % 4 == 0
            {
                self.visual_root_cascade = false;
            }
            self.visual_root_depth += 1;
        } else {
            self.visual_root_depth = 0;
            self.visual_root_cascade = false;
        }
        self.expansion_row = 0;
        if self.state != GraphState::Padding {
            self.state = GraphState::Skip;
        } else if self.needs_pre_root_line() {
            self.state = GraphState::PreRoot;
        } else if self.needs_pre_commit_line() {
            self.state = GraphState::PreCommit;
        } else {
            self.state = GraphState::Commit;
        }
    }

    fn update_state(&mut self, state: GraphState) {
        self.prev_state = self.state;
        self.state = state;
    }

    fn is_mapping_correct(&self) -> bool {
        for (i, &target) in self.mapping[..self.mapping_size].iter().enumerate() {
            if target < 0 {
                continue;
            }
            if target == (i / 2) as i32 {
                continue;
            }
            return false;
        }
        true
    }

    fn pad_horizontally(&self, line: &mut GraphLine<'_>) {
        if line.width < self.width as usize {
            line.addchars(b' ', self.width as usize - line.width);
        }
    }

    fn output_padding_line(&self, line: &mut GraphLine<'_>) {
        for i in 0..self.num_new_columns {
            if self.needs_truncation(i as i32) {
                line.addstr(b"~ ");
                break;
            }
            line.write_column(&self.new_columns[i], b'|');
            line.addch(b' ');
        }
    }

    fn output_skip_line(&mut self, line: &mut GraphLine<'_>) {
        line.addstr(b"...");
        if self.needs_pre_commit_line() {
            self.update_state(GraphState::PreCommit);
        } else {
            self.update_state(GraphState::Commit);
        }
    }

    fn output_pre_commit_line(&mut self, line: &mut GraphLine<'_>) {
        let commit = self.commit.as_ref().map(|commit| commit.oid);
        let mut seen_this = false;
        let mut i = 0usize;
        while i < self.num_columns {
            let column = self.columns[i].clone();
            if Some(column.commit) == commit {
                seen_this = true;
                line.write_column(&column, b'|');
                line.addchars(b' ', self.expansion_row.max(0) as usize);
            } else if seen_this && self.needs_truncation(i as i32) {
                line.addstr(b"~ ");
                break;
            } else if seen_this && self.expansion_row == 0 {
                if self.prev_state == GraphState::PostMerge && self.prev_commit_index < i as i32 {
                    line.write_column(&column, b'\\');
                } else {
                    line.write_column(&column, b'|');
                }
            } else if seen_this && self.expansion_row > 0 {
                line.write_column(&column, b'\\');
            } else {
                line.write_column(&column, b'|');
            }
            line.addch(b' ');
            i += 1;
        }
        self.expansion_row += 1;
        if !self.needs_pre_commit_line() {
            self.update_state(GraphState::Commit);
        }
    }

    fn output_commit_char(&mut self, line: &mut GraphLine<'_>) {
        let Some(commit) = &self.commit else { return };
        if commit.flags & BOUNDARY != 0 {
            line.addch(b'o');
            return;
        }
        let mark = if commit.flags & UNINTERESTING != 0 {
            "^"
        } else if commit.flags & PATCHSAME != 0 {
            "="
        } else if self.options.left_right {
            if commit.flags & SYMMETRIC_LEFT != 0 { "<" } else { ">" }
        } else if self.options.cherry_mark {
            "+"
        } else {
            "*"
        };
        line.addstr(mark.as_bytes());
    }

    fn draw_octopus_merge(&self, line: &mut GraphLine<'_>) {
        let dashed_parents = self.num_dashed_parents();
        for i in 0..dashed_parents {
            let j = self.mapping_at((self.commit_index + i + 2) * 2);
            if j < 0 || j as usize >= self.new_columns.len() {
                continue;
            }
            let column = self.new_columns[j as usize].clone();
            line.write_column(&column, b'-');
            if self.needs_truncation(self.commit_index + 1 + i) {
                line.addstr(b"~ ");
                break;
            }
            line.write_column(&column, if i == dashed_parents - 1 { b'.' } else { b'-' });
        }
    }

    fn output_commit_line(&mut self, line: &mut GraphLine<'_>) {
        let mut seen_this = false;
        let commit = self.commit.clone();
        let Some(commit) = commit else { return };
        let mut i = 0usize;
        while i <= self.num_columns {
            let column;
            let col_commit;
            if i == self.num_columns {
                if seen_this {
                    break;
                }
                col_commit = commit.oid;
                column = Column::default();
            } else {
                column = self.columns[i].clone();
                col_commit = column.commit;
            }
            if col_commit == commit.oid {
                seen_this = true;
                if self.is_visual_root && self.options.indent {
                    let depth = self.visual_root_depth;
                    let cascade = i32::from(self.visual_root_cascade);
                    let padding = ((depth - cascade) % 4) * 2;
                    line.addchars(b' ', padding.max(0) as usize);
                    self.width += padding;
                }
                self.output_commit_char(line);
                if self.needs_truncation(i as i32) {
                    line.addch(b' ');
                    break;
                }
                if self.num_parents > 2 {
                    self.draw_octopus_merge(line);
                }
            } else if self.needs_truncation(i as i32) {
                line.addstr(b"~ ");
                break;
            } else if seen_this && self.edges_added > 1 {
                line.write_column(&column, b'\\');
            } else if seen_this && self.edges_added == 1 {
                if self.prev_state == GraphState::PostMerge
                    && self.prev_edges_added > 0
                    && self.prev_commit_index < i as i32
                {
                    line.write_column(&column, b'\\');
                } else {
                    line.write_column(&column, b'|');
                }
            } else if self.prev_state == GraphState::Collapsing
                && self.old_mapping.get(2 * i + 1).copied().unwrap_or(-1) == i as i32
                && self.mapping_at((2 * i) as i32) < i as i32
            {
                line.write_column(&column, b'/');
            } else {
                line.write_column(&column, b'|');
            }
            line.addch(b' ');
            i += 1;
        }
        if self.num_parents > 1 {
            if !self.needs_truncation(self.commit_index) {
                self.update_state(GraphState::PostMerge);
            } else {
                let parents = self.interesting_parents();
                let lane = parents
                    .first()
                    .map_or(-1, |parent| self.find_new_column_by_commit(*parent));
                if !self.needs_truncation(lane) {
                    self.update_state(GraphState::PostMerge);
                } else if self.is_mapping_correct() {
                    self.update_state(GraphState::Padding);
                } else {
                    self.update_state(GraphState::Collapsing);
                }
            }
        } else if self.is_mapping_correct() {
            self.update_state(GraphState::Padding);
        } else {
            self.update_state(GraphState::Collapsing);
        }
    }

    fn output_post_merge_line(&mut self, line: &mut GraphLine<'_>) {
        let Some(commit) = self.commit.clone() else { return };
        let parents = self.interesting_parents();
        let first_parent = parents.first().copied();
        let mut parent_col_color: Option<usize> = None;
        let mut seen_this = false;
        let merge_chars = b"/|\\";
        let mut i = 0usize;
        while i <= self.num_columns {
            let column;
            let col_commit;
            if i == self.num_columns {
                if seen_this {
                    break;
                }
                col_commit = commit.oid;
                column = Column::default();
            } else {
                column = self.columns[i].clone();
                col_commit = column.commit;
            }
            if col_commit == commit.oid {
                let mut idx = self.merge_layout as usize;
                let mut truncated = false;
                seen_this = true;
                for (j, parent) in parents.iter().enumerate() {
                    let par_column = self.find_new_column_by_commit(*parent);
                    if par_column < 0 {
                        continue;
                    }
                    let c = merge_chars[idx.min(2)];
                    let column_new = self.new_columns[par_column as usize].clone();
                    line.write_column(&column_new, c);
                    if self.needs_truncation((j / 2) as i32 + i as i32)
                        && (j / 2) + i <= self.num_columns
                    {
                        if (j + i * 2) % 2 != 0 {
                            line.addch(b' ');
                        }
                        line.addstr(b"~ ");
                        truncated = true;
                        break;
                    }
                    if idx == 2 {
                        if self.needs_truncation(j.div_ceil(2) as i32 + i as i32)
                            && j < parents.len() - 1
                        {
                            line.addstr(b"~ ");
                            truncated = true;
                            break;
                        } else if self.edges_added > 0 || j < parents.len() - 1 {
                            line.addch(b' ');
                        }
                    } else {
                        idx += 1;
                    }
                }
                if truncated {
                    break;
                }
                if self.edges_added == 0 {
                    line.addch(b' ');
                }
            } else if self.needs_truncation(i as i32) {
                line.addstr(b"~ ");
                break;
            } else if seen_this {
                if self.edges_added > 0 {
                    line.write_column(&column, b'\\');
                } else {
                    line.write_column(&column, b'|');
                }
                if !self.needs_truncation(i as i32 + 1) {
                    line.addch(b' ');
                }
            } else {
                line.write_column(&column, b'|');
                if self.merge_layout != 0 || i as i32 != self.commit_index - 1 {
                    if let Some(color) = parent_col_color {
                        line.write_column_color(color, b'_');
                    } else {
                        line.addch(b' ');
                    }
                }
            }
            if Some(col_commit) == first_parent {
                parent_col_color = Some(column.color);
            }
            i += 1;
        }
        if self.is_mapping_correct() {
            self.update_state(GraphState::Padding);
        } else {
            self.update_state(GraphState::Collapsing);
        }
    }

    fn output_collapsing_line(&mut self, line: &mut GraphLine<'_>) {
        std::mem::swap(&mut self.mapping, &mut self.old_mapping);
        let mapping_size = self.mapping_size;
        if self.mapping.len() < mapping_size {
            self.mapping.resize(mapping_size, -1);
        }
        for slot in &mut self.mapping[..mapping_size] {
            *slot = -1;
        }
        let mut used_horizontal = false;
        let mut horizontal_edge: i32 = -1;
        let mut horizontal_edge_target: i32 = -1;
        for i in 0..mapping_size {
            let target = self.old_mapping.get(i).copied().unwrap_or(-1);
            if target < 0 {
                continue;
            }
            if (target * 2) == i as i32 {
                self.mapping[i] = target;
            } else if i > 0 && self.mapping[i - 1] < 0 {
                self.mapping[i - 1] = target;
                if horizontal_edge == -1 {
                    horizontal_edge = i as i32;
                    horizontal_edge_target = target;
                    let mut j = target * 2 + 3;
                    while j < (i as i32) - 2 {
                        self.set_mapping(j, target);
                        j += 2;
                    }
                }
            } else if i > 0 && self.mapping[i - 1] == target {
                // Joined with the branch line to our left.
            } else if i >= 2 {
                self.mapping[i - 2] = target;
                if horizontal_edge == -1 {
                    horizontal_edge_target = target;
                    horizontal_edge = i as i32 - 1;
                    let mut j = target * 2 + 3;
                    while j < (i as i32) - 2 {
                        self.set_mapping(j, target);
                        j += 2;
                    }
                }
            }
        }
        if self.old_mapping.len() < mapping_size {
            self.old_mapping.resize(mapping_size, -1);
        }
        self.old_mapping[..mapping_size].copy_from_slice(&self.mapping[..mapping_size]);
        if self.mapping_size > 0 && self.mapping[self.mapping_size - 1] < 0 {
            self.mapping_size -= 1;
        }
        let mut truncated = false;
        for i in 0..self.mapping_size {
            let target = self.mapping[i];
            if !truncated && self.needs_truncation((i / 2) as i32) {
                line.addstr(b"~ ");
                truncated = true;
            }
            if target < 0 {
                if !truncated {
                    line.addch(b' ');
                }
            } else if target * 2 == i as i32 {
                if !truncated {
                    let column = self.new_columns[target as usize].clone();
                    line.write_column(&column, b'|');
                }
            } else if target == horizontal_edge_target && i as i32 != horizontal_edge - 1 {
                if i as i32 != target * 2 + 3 {
                    self.mapping[i] = -1;
                }
                used_horizontal = true;
                if !truncated {
                    let column = self.new_columns[target as usize].clone();
                    line.write_column(&column, b'_');
                }
            } else {
                if used_horizontal && (i as i32) < horizontal_edge {
                    self.mapping[i] = -1;
                }
                if !truncated {
                    let column = self.new_columns[target as usize].clone();
                    line.write_column(&column, b'/');
                }
            }
        }
        if self.is_mapping_correct() {
            self.update_state(GraphState::Padding);
        }
    }

    fn output_pre_root_line(&mut self, line: &mut GraphLine<'_>) {
        let commit = self.commit.as_ref().map(|commit| commit.oid);
        for column in &self.columns[..self.num_columns] {
            let column = column.clone();
            if Some(column.commit) == commit {
                line.addch(b' ');
                line.write_column(&column, b'\\');
            } else {
                line.write_column(&column, b'|');
            }
            line.addch(b' ');
        }
        self.update_state(GraphState::Commit);
    }

    /// Upstream `graph_next_line`: writes one row and returns whether it is the
    /// commit line.
    pub fn next_line(&mut self, out: &mut Vec<u8>) -> bool {
        if self.commit.is_none() {
            return false;
        }
        let mut shown = false;
        let colors = self.options.color_list.clone();
        let colors_max = self.colors_max;
        let mut line = GraphLine { buf: out, width: 0, colors: &colors, colors_max };
        match self.state {
            GraphState::Padding => self.output_padding_line(&mut line),
            GraphState::Skip => self.output_skip_line(&mut line),
            GraphState::PreCommit => self.output_pre_commit_line(&mut line),
            GraphState::PreRoot => self.output_pre_root_line(&mut line),
            GraphState::Commit => {
                self.output_commit_line(&mut line);
                shown = true;
            }
            GraphState::PostMerge => self.output_post_merge_line(&mut line),
            GraphState::Collapsing => self.output_collapsing_line(&mut line),
        }
        self.pad_horizontally(&mut line);
        shown
    }

    /// Upstream `graph_padding_line`.
    pub fn padding_line(&mut self, out: &mut Vec<u8>) {
        if self.state != GraphState::Commit {
            self.next_line(out);
            return;
        }
        let colors = self.options.color_list.clone();
        let colors_max = self.colors_max;
        let mut line = GraphLine { buf: out, width: 0, colors: &colors, colors_max };
        let commit = self.commit.as_ref().map(|commit| commit.oid);
        for (i, column) in self.columns[..self.num_columns].iter().enumerate() {
            let column = column.clone();
            if self.needs_truncation(i as i32) {
                line.addstr(b"~ ");
                break;
            }
            line.write_column(&column, b'|');
            if Some(column.commit) == commit && self.num_parents > 2 {
                line.addchars(b' ', (self.num_parents - 2) * 2);
            } else {
                line.addch(b' ');
            }
        }
        self.pad_horizontally(&mut line);
        self.prev_state = GraphState::Padding;
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct LookaheadFlags {
    is_next_visible: bool,
    is_next_visual_root: bool,
    next_has_column: bool,
}
