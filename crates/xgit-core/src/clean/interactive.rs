//! Interactive cleaning: the menu, pattern filter, number selection and per-item prompts.
//!
//! Ported from upstream Git `builtin/clean.c` and the column layout it uses from `column.c`.

use std::io::{BufRead, Write};
use std::os::unix::ffi::OsStrExt as _;

use crate::ctype;
use crate::dir::Dir;
use crate::environment::Environment;
use crate::ignore::Dtype;
use crate::index::Index;
use crate::odb::Odb;
use crate::path::relative_path;
use crate::quote;
use crate::repository::Repository;
use crate::{Error, Result};

use super::{Colors, Settings};

const COL_LAYOUT_MASK: u32 = 0x000F;
const COL_ENABLE_MASK: u32 = 0x0030;
const COL_ENABLED: u32 = 0x0010;
const COL_AUTO: u32 = 0x0020;
const COL_DISABLED: u32 = 0x0000;
const COL_DENSE: u32 = 0x0080;
const COL_COLUMN: u32 = 0;
const COL_ROW: u32 = 1;
const COL_PLAIN: u32 = 15;

const MENU_OPTS_SINGLETON: u32 = 0o1;
const MENU_OPTS_IMMEDIATE: u32 = 0o2;
const MENU_OPTS_LIST_ONLY: u32 = 0o4;
const MENU_RETURN_NO_LOOP: i32 = 10;

/// The column layout settings that `column.ui` and `column.clean` select.
#[derive(Clone, Debug)]
pub struct ColumnOptions {
    opts: u32,
    width: usize,
}

impl Default for ColumnOptions {
    fn default() -> Self {
        Self { opts: COL_DISABLED | COL_COLUMN, width: 80 }
    }
}

impl ColumnOptions {
    pub fn from_values(values: &[Vec<u8>]) -> Result<Self> {
        let mut options = Self::default();
        for value in values {
            options.parse_config(value)?;
        }
        Ok(options)
    }

    /// Upstream `term_columns() - 1`: `$COLUMNS` when set to a positive number, else 80.
    pub fn set_terminal_width(&mut self, environment: &Environment) {
        let columns = environment
            .get("COLUMNS")
            .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
            .and_then(|text| text.trim().parse::<usize>().ok())
            .filter(|&value| value > 0)
            .unwrap_or(80);
        self.width = columns.saturating_sub(1);
    }

    fn parse_config(&mut self, value: &[u8]) -> Result<()> {
        let mut group_set = 0u32;
        let mut at = 0usize;
        while at < value.len() {
            let start = at;
            while at < value.len() && !matches!(value[at], b' ' | b',') {
                at += 1;
            }
            let word = &value[start..at];
            while at < value.len() && matches!(value[at], b' ' | b',') {
                at += 1;
            }
            if word.is_empty() {
                continue;
            }
            let parsed = Self::parse_option(word, &mut self.opts, &mut group_set);
            if !parsed {
                return Err(Error::fatal(format!(
                    "invalid column mode {}",
                    String::from_utf8_lossy(value)
                )));
            }
        }
        if group_set & 2 != 0 && group_set & 1 == 0 {
            self.opts = (self.opts & !COL_ENABLE_MASK) | COL_ENABLED;
        }
        Ok(())
    }

    fn parse_option(word: &[u8], opts: &mut u32, group_set: &mut u32) -> bool {
        let simple: [(&[u8], u32, u32); 7] = [
            (b"always", COL_ENABLED, COL_ENABLE_MASK),
            (b"never", COL_DISABLED, COL_ENABLE_MASK),
            (b"auto", COL_AUTO, COL_ENABLE_MASK),
            (b"plain", COL_PLAIN, COL_LAYOUT_MASK),
            (b"column", COL_COLUMN, COL_LAYOUT_MASK),
            (b"row", COL_ROW, COL_LAYOUT_MASK),
            (b"dense", COL_DENSE, 0),
        ];
        for (name, value, mask) in simple {
            let mut candidate = word;
            let mut set = true;
            if mask == 0 && candidate.len() > 2 && candidate.starts_with(b"no") {
                candidate = &candidate[2..];
                set = false;
            }
            if candidate != name {
                continue;
            }
            if mask == COL_ENABLE_MASK {
                *group_set |= 1;
            } else if mask == COL_LAYOUT_MASK {
                *group_set |= 2;
            }
            if mask != 0 {
                *opts = (*opts & !mask) | value;
            } else if set {
                *opts |= value;
            } else {
                *opts &= !value;
            }
            return true;
        }
        false
    }

    /// Upstream `pretty_print_dels`: always enabled, layout from `column.*`.
    pub fn print_dels(&self, out: &mut dyn Write, list: &[Vec<u8>], quote_path: bool) -> Result<()> {
        if list.is_empty() {
            return Ok(());
        }
        let display: Vec<Vec<u8>> = list
            .iter()
            .map(|item| {
                let mut quoted = Vec::new();
                quote::quote_c_style(&relative_path(item, b""), quote_path, &mut quoted);
                quoted
            })
            .collect();
        let opts = (self.opts & !COL_ENABLE_MASK) | COL_ENABLED;
        let layout = LayoutOptions { indent: b"  ".to_vec(), padding: 2, width: self.width, nl: b"\n".to_vec() };
        print_columns(out, &display, opts, &layout)
    }

    fn print_menus(&self, out: &mut dyn Write, list: &[Vec<u8>]) -> Result<()> {
        if list.is_empty() {
            return Ok(());
        }
        let opts = COL_ENABLED | COL_ROW;
        let layout = LayoutOptions { indent: b"  ".to_vec(), padding: 2, width: self.width, nl: b"\n".to_vec() };
        print_columns(out, list, opts, &layout)
    }
}

/// Upstream `print_columns` layout options.
struct LayoutOptions {
    indent: Vec<u8>,
    padding: usize,
    width: usize,
    nl: Vec<u8>,
}

struct Table<'a> {
    list: &'a [Vec<u8>],
    opts: &'a LayoutOptions,
    colopts: u32,
    len: Vec<usize>,
    rows: usize,
    cols: usize,
    width: Vec<usize>,
}

impl<'a> Table<'a> {
    fn linear(&self, x: usize, y: usize) -> usize {
        if self.colopts & COL_LAYOUT_MASK == COL_COLUMN {
            x * self.rows + y
        } else {
            y * self.cols + x
        }
    }

    fn compute_column_width(&mut self) {
        for x in 0..self.cols {
            let mut widest = self.linear(x, 0);
            for y in 0..self.rows {
                let index = self.linear(x, y);
                if index < self.list.len() && self.len[widest] < self.len[index] {
                    widest = index;
                }
            }
            self.width[x] = widest;
        }
    }

    fn shrink_columns(&mut self) {
        self.width.resize(self.cols.max(1), 0);
        while self.rows > 1 {
            let rows = self.rows;
            let cols = self.cols;
            self.rows -= 1;
            self.cols = self.list.len().div_ceil(self.rows);
            if self.cols != cols {
                self.width.resize(self.cols, 0);
            }
            self.compute_column_width();
            let mut total = self.opts.indent.len();
            for x in 0..self.cols {
                total += self.len[self.width[x]] + self.opts.padding;
            }
            if total > self.opts.width {
                self.rows = rows;
                self.cols = cols;
                break;
            }
        }
        self.compute_column_width();
    }

    fn display_cell(
        &self,
        out: &mut Vec<u8>,
        initial_width: usize,
        x: usize,
        y: usize,
    ) -> bool {
        let index = self.linear(x, y);
        if index >= self.list.len() {
            return false;
        }
        let mut len = self.len[index];
        if self.len[self.width[x]] < initial_width {
            len += initial_width - self.len[self.width[x]];
            len -= self.opts.padding;
        }
        let newline = if self.colopts & COL_LAYOUT_MASK == COL_COLUMN {
            index + self.rows >= self.list.len()
        } else {
            x + 1 == self.cols || index + 1 == self.list.len()
        };
        if x == 0 {
            out.extend_from_slice(&self.opts.indent);
        }
        out.extend_from_slice(&self.list[index]);
        if newline {
            out.extend_from_slice(&self.opts.nl);
        } else {
            out.resize(out.len() + len, b' ');
        }
        true
    }
}

fn item_length(text: &[u8]) -> usize {
    let mut columns = 0usize;
    let mut at = 0usize;
    while at < text.len() {
        if text[at] == 0x1b && text.get(at + 1) == Some(&b'[') {
            let mut end = at + 2;
            while end < text.len() && !(0x40..=0x7e).contains(&text[end]) {
                end += 1;
            }
            at = end + 1;
            continue;
        }
        let byte = text[at];
        let width = if byte < 0x80 {
            1
        } else if byte & 0xe0 == 0xc0 {
            2
        } else if byte & 0xf0 == 0xe0 {
            3
        } else if byte & 0xf8 == 0xf0 {
            4
        } else {
            1
        };
        at += width.min(text.len() - at);
        columns += 1;
    }
    columns
}

fn print_columns(
    out: &mut dyn Write,
    list: &[Vec<u8>],
    colopts: u32,
    opts: &LayoutOptions,
) -> Result<()> {
    if list.is_empty() {
        return Ok(());
    }
    let mut rendered = Vec::new();
    if colopts & COL_ENABLE_MASK != COL_ENABLED {
        for item in list {
            rendered.extend_from_slice(item);
            rendered.push(b'\n');
        }
        return write_out(out, &rendered);
    }
    match colopts & COL_LAYOUT_MASK {
        COL_PLAIN => {
            for item in list {
                rendered.extend_from_slice(&opts.indent);
                rendered.extend_from_slice(item);
                rendered.extend_from_slice(&opts.nl);
            }
        }
        COL_ROW | COL_COLUMN => {
            let len: Vec<usize> = list.iter().map(|item| item_length(item)).collect();
            let max = len.iter().copied().max().unwrap_or(0);
            let initial_width = max + opts.padding;
            let available = opts.width.saturating_sub(opts.indent.len());
            let cols = available.checked_div(initial_width).unwrap_or(0).max(1);
            let rows = list.len().div_ceil(cols);
            let mut table = Table {
                list,
                opts,
                colopts,
                len,
                rows,
                cols,
                width: vec![0; cols],
            };
            if colopts & COL_DENSE != 0 {
                table.shrink_columns();
            }
            for y in 0..table.rows {
                for x in 0..table.cols {
                    if !table.display_cell(&mut rendered, initial_width, x, y) {
                        break;
                    }
                }
            }
        }
        _ => {}
    }
    write_out(out, &rendered)
}

fn write_out(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::fatal(format!(
                "write failure on standard output: {}",
                crate::error::errno_text(&error)
            ))
        }
    })
}

struct MenuOptions {
    header: Option<&'static str>,
    prompt: Option<&'static str>,
    flags: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Clean,
    Filter,
    Select,
    AskEach,
    Quit,
    Help,
}

struct MenuItem {
    hotkey: u8,
    title: &'static str,
    selected: bool,
    action: Action,
}

enum Stuff<'a> {
    MenuItems(&'a [MenuItem]),
    Strings(&'a [Vec<u8>]),
}

impl Stuff<'_> {
    fn len(&self) -> usize {
        match self {
            Self::MenuItems(items) => items.len(),
            Self::Strings(items) => items.len(),
        }
    }
}

/// What `list_and_choose` returns: EOF, or the chosen item indices.
#[derive(Debug)]
pub enum MenuChoice {
    Eof,
    Indices(Vec<usize>),
}

struct Ui<'a> {
    del_list: Vec<Vec<u8>>,
    settings: &'a Settings,
    colors_on: bool,
    environment: &'a Environment,
    repository: &'a Repository,
    index: &'a Index,
    odb: &'a Odb,
    out: &'a mut dyn Write,
    input: &'a mut dyn BufRead,
}

#[expect(clippy::too_many_arguments, reason = "mirrors upstream arguments")]
pub(crate) fn main_loop(
    del_list: Vec<Vec<u8>>,
    settings: &Settings,
    colors_on: bool,
    environment: &Environment,
    repository: &Repository,
    index: &Index,
    odb: &Odb,
    out: &mut dyn Write,
    input: &mut dyn BufRead,
) -> Result<Vec<Vec<u8>>> {
    let mut ui = Ui {
        del_list,
        settings,
        colors_on,
        environment,
        repository,
        index,
        odb,
        out,
        input,
    };
    ui.run()?;
    Ok(ui.del_list)
}

impl Ui<'_> {
    fn colors(&self, slot: fn(&Colors) -> &Vec<u8>) -> &[u8] {
        if self.colors_on { slot(&self.settings.colors) } else { b"" }
    }

    fn write_slot(&mut self, slot: fn(&Colors) -> &Vec<u8>) -> Result<()> {
        let color = self.colors(slot).to_vec();
        write_out(self.out, &color)
    }

    fn read_line(&mut self) -> Result<Option<Vec<u8>>> {
        self.out.flush().map_err(|error| Error::fatal(format!("write failure: {error}")))?;
        let mut buffer = Vec::new();
        let read = self
            .input
            .read_until(b'\n', &mut buffer)
            .map_err(|error| Error::fatal(format!("read failure: {error}")))?;
        if read == 0 {
            return Ok(None);
        }
        if buffer.last() == Some(&b'\n') {
            buffer.pop();
            if buffer.last() == Some(&b'\r') {
                buffer.pop();
            }
        }
        Ok(Some(buffer))
    }

    fn pretty_print_dels(&mut self) -> Result<()> {
        let list = self.del_list.clone();
        let quote_path = self.settings.quote_path;
        self.settings.columns.print_dels(self.out, &list, quote_path)
    }

    fn pretty_print_menus(&mut self, list: &[Vec<u8>]) -> Result<()> {
        self.settings.columns.print_menus(self.out, list)
    }

    fn prompt_help_cmd(&mut self, singleton: bool) -> Result<()> {
        let text: &[u8] = if singleton {
            b"Prompt help:\n1          - select a numbered item\nfoo        - select item based on unique prefix\n           - (empty) select nothing\n"
        } else {
            b"Prompt help:\n1          - select a single item\n3-5        - select a range of items\n2-3,6-9    - select multiple ranges\nfoo        - select item based on unique prefix\n-...       - unselect specified items\n*          - choose all items\n           - (empty) finish selecting\n"
        };
        self.write_slot(|c| &c.help)?;
        write_out(self.out, text)?;
        self.write_slot(|c| &c.reset)
    }

    fn find_unique(choice: &[u8], stuff: &Stuff<'_>) -> i64 {
        let len = choice.len();
        let mut found: i64 = 0;
        match stuff {
            Stuff::MenuItems(items) => {
                for (index, item) in items.iter().enumerate() {
                    if len == 1 && choice[0] == item.hotkey {
                        found = index as i64 + 1;
                        break;
                    }
                    if len <= item.title.len()
                        && choice.eq_ignore_ascii_case(&item.title.as_bytes()[..len])
                    {
                        if found != 0 {
                            if len == 1 {
                                found = -1;
                            } else {
                                found = 0;
                                break;
                            }
                        } else {
                            found = index as i64 + 1;
                        }
                    }
                }
            }
            Stuff::Strings(items) => {
                for (index, item) in items.iter().enumerate() {
                    if len <= item.len() && choice.eq_ignore_ascii_case(&item[..len]) {
                        if found != 0 {
                            found = 0;
                            break;
                        }
                        found = index as i64 + 1;
                    }
                }
            }
        }
        found
    }
}

fn split_trimmed(input: &[u8], delimiters: &[u8]) -> Vec<Vec<u8>> {
    let mut tokens = Vec::new();
    let mut at = 0usize;
    loop {
        while at < input.len() && ctype::is_space(input[at]) {
            at += 1;
        }
        let start = at;
        while at < input.len() && !delimiters.contains(&input[at]) {
            at += 1;
        }
        let token = ctype::trim_end(&input[start..at]).to_vec();
        tokens.push(token);
        if at >= input.len() {
            return tokens;
        }
        at += 1;
    }
}

fn c_atoi(text: &[u8]) -> i64 {
    let mut at = 0usize;
    while at < text.len() && ctype::is_space(text[at]) {
        at += 1;
    }
    let negative = text.get(at) == Some(&b'-');
    if negative || text.get(at) == Some(&b'+') {
        at += 1;
    }
    let mut value: i64 = 0;
    while at < text.len() && text[at].is_ascii_digit() {
        value = value.saturating_mul(10).saturating_add(i64::from(text[at] - b'0'));
        at += 1;
    }
    if negative { -value } else { value }
}

impl Ui<'_> {
    fn parse_choice(&mut self, stuff: &Stuff<'_>, is_single: bool, input: &[u8], chosen: &mut [i64]) -> Result<i64> {
        let delimiters: &[u8] = if is_single { b"\n" } else { b", " };
        let choices = split_trimmed(input, delimiters);
        let nr = stuff.len() as i64;
        for token in choices {
            if token.is_empty() {
                continue;
            }
            let (choose, string) = if token[0] == b'-' { (0i64, &token[1..]) } else { (1i64, &token[..]) };
            let mut is_range = false;
            let mut is_number = true;
            for &byte in string {
                if byte == b'-' {
                    if !is_range {
                        is_range = true;
                        is_number = false;
                    } else {
                        is_number = false;
                        is_range = false;
                        break;
                    }
                } else if !byte.is_ascii_digit() {
                    is_number = false;
                    is_range = false;
                    break;
                }
            }
            let (bottom, top) = if is_number {
                let value = c_atoi(string);
                (value, value)
            } else if is_range {
                let bottom = c_atoi(string);
                let after = string.iter().position(|&byte| byte == b'-').map_or(0, |at| at + 1);
                let top = if after >= string.len() { nr } else { c_atoi(&string[after..]) };
                (bottom, top)
            } else if string == b"*" {
                (1, nr)
            } else {
                let found = Self::find_unique(string, stuff);
                (found, found)
            };
            if top <= 0 || bottom <= 0 || top > nr || bottom > top || (is_single && bottom != top) {
                self.write_slot(|c| &c.error)?;
                let mut line = b"Huh (".to_vec();
                line.extend_from_slice(string);
                line.extend_from_slice(b")?\n");
                write_out(self.out, &line)?;
                self.write_slot(|c| &c.reset)?;
                continue;
            }
            for index in bottom..=top {
                chosen[(index - 1) as usize] = choose;
            }
        }
        Ok(chosen.iter().filter(|&&value| value != 0).count() as i64)
    }

    fn print_highlight_menu_stuff(&mut self, stuff: &Stuff<'_>, chosen: &mut [i64]) -> Result<()> {
        let mut menu_list: Vec<Vec<u8>> = Vec::new();
        match stuff {
            Stuff::MenuItems(items) => {
                for (index, item) in items.iter().enumerate() {
                    if chosen[index] < 0 {
                        chosen[index] = i64::from(item.selected);
                    }
                    let mut line = format!(
                        "{}{:>2}: ",
                        if chosen[index] != 0 { "*" } else { " " },
                        index + 1
                    )
                    .into_bytes();
                    let mut highlighted = false;
                    for &byte in item.title.as_bytes() {
                        if !highlighted && byte == item.hotkey {
                            let prompt = self.colors(|c| &c.prompt).to_vec();
                            let reset = self.colors(|c| &c.reset).to_vec();
                            line.extend_from_slice(&prompt);
                            line.push(byte);
                            line.extend_from_slice(&reset);
                            highlighted = true;
                        } else {
                            line.push(byte);
                        }
                    }
                    menu_list.push(line);
                }
            }
            Stuff::Strings(items) => {
                for (index, item) in items.iter().enumerate() {
                    if chosen[index] < 0 {
                        chosen[index] = 0;
                    }
                    let mut line = format!(
                        "{}{:>2}: ",
                        if chosen[index] != 0 { "*" } else { " " },
                        index + 1
                    )
                    .into_bytes();
                    line.extend_from_slice(item);
                    menu_list.push(line);
                }
            }
        }
        self.pretty_print_menus(&menu_list)
    }

    fn list_and_choose(&mut self, opts: &MenuOptions, stuff: &Stuff<'_>) -> Result<MenuChoice> {
        let mut chosen = vec![-1i64; stuff.len()];
        let mut nr = 0i64;
        let mut eof = false;
        loop {
            if let Some(header) = opts.header {
                self.write_slot(|c| &c.header)?;
                write_out(self.out, header.as_bytes())?;
                self.write_slot(|c| &c.reset)?;
                write_out(self.out, b"\n")?;
            }
            self.print_highlight_menu_stuff(stuff, &mut chosen)?;
            if opts.flags & MENU_OPTS_LIST_ONLY != 0 {
                break;
            }
            if let Some(prompt) = opts.prompt {
                self.write_slot(|c| &c.prompt)?;
                write_out(self.out, prompt.as_bytes())?;
                write_out(self.out, if opts.flags & MENU_OPTS_SINGLETON != 0 { b"> " } else { b">> " })?;
                self.write_slot(|c| &c.reset)?;
            }
            let Some(choice) = self.read_line()? else {
                eof = true;
                break;
            };
            if choice == b"?" {
                self.prompt_help_cmd(opts.flags & MENU_OPTS_SINGLETON != 0)?;
                continue;
            }
            if opts.flags & MENU_OPTS_SINGLETON == 0 && choice.is_empty() {
                break;
            }
            nr = self.parse_choice(stuff, opts.flags & MENU_OPTS_SINGLETON != 0, &choice, &mut chosen)?;
            if opts.flags & MENU_OPTS_SINGLETON != 0 {
                if nr != 0 {
                    break;
                }
            } else if opts.flags & MENU_OPTS_IMMEDIATE != 0 {
                break;
            }
        }
        if eof {
            return Ok(MenuChoice::Eof);
        }
        if nr == 0 {
            nr = chosen.iter().filter(|&&value| value != 0).count() as i64;
        }
        let mut indices = Vec::new();
        for (index, &value) in chosen.iter().enumerate() {
            if indices.len() as i64 >= nr {
                break;
            }
            if value != 0 {
                indices.push(index);
            }
        }
        Ok(MenuChoice::Indices(indices))
    }
}

impl Ui<'_> {
    fn filter_by_patterns_cmd(&mut self) -> Result<i32> {
        let mut changed: i64 = -1;
        loop {
            if self.del_list.is_empty() {
                break;
            }
            if changed != 0 {
                self.pretty_print_dels()?;
            }
            self.write_slot(|c| &c.prompt)?;
            write_out(self.out, b"Input ignore patterns>> ")?;
            self.write_slot(|c| &c.reset)?;
            let confirm = match self.read_line()? {
                Some(line) => line,
                None => {
                    write_out(self.out, b"\n")?;
                    Vec::new()
                }
            };
            if confirm.is_empty() {
                break;
            }
            let mut dir = Dir::new(
                self.environment,
                self.repository,
                self.index,
                Some(self.odb),
                self.odb.notices(),
            )?;
            let list = split_trimmed(&confirm, b" ");
            for token in list {
                if !token.is_empty() {
                    dir.add_command_line_pattern(&token);
                }
            }
            changed = 0;
            let old = std::mem::take(&mut self.del_list);
            let mut kept = Vec::new();
            for item in old {
                if dir.is_excluded(&item, Dtype::Unknown)? {
                    changed += 1;
                } else {
                    kept.push(item);
                }
            }
            self.del_list = kept;
            if changed == 0 {
                self.write_slot(|c| &c.error)?;
                let mut line = b"WARNING: Cannot find items matched by: ".to_vec();
                line.extend_from_slice(&confirm);
                line.push(b'\n');
                write_out(self.out, &line)?;
                self.write_slot(|c| &c.reset)?;
            }
        }
        Ok(0)
    }

    fn select_by_numbers_cmd(&mut self) -> Result<i32> {
        let options = MenuOptions { header: None, prompt: Some("Select items to delete"), flags: 0 };
        let list = self.del_list.clone();
        let stuff = Stuff::Strings(&list);
        let choice = self.list_and_choose(&options, &stuff)?;
        let keep = match choice {
            MenuChoice::Eof => Vec::new(),
            MenuChoice::Indices(indices) => indices,
        };
        let old = std::mem::take(&mut self.del_list);
        self.del_list = keep.into_iter().filter_map(|index| old.get(index).cloned()).collect();
        Ok(0)
    }

    fn ask_each_cmd(&mut self) -> Result<i32> {
        let old = std::mem::take(&mut self.del_list);
        let mut kept = Vec::new();
        let mut eof = false;
        for item in old {
            let mut confirm: Vec<u8> = Vec::new();
            if !eof {
                let qname = super::quote_path(&item, b"", self.settings.quote_path);
                let mut line = b"Remove ".to_vec();
                line.extend_from_slice(&qname);
                line.extend_from_slice(b" [y/N]? ");
                write_out(self.out, &line)?;
                match self.read_line()? {
                    Some(choice) => confirm = choice,
                    None => {
                        write_out(self.out, b"\n")?;
                        eof = true;
                    }
                }
            }
            let accepted = !confirm.is_empty()
                && confirm.len() <= 3
                && confirm.eq_ignore_ascii_case(&b"yes"[..confirm.len()]);
            if accepted {
                kept.push(item);
            }
        }
        self.del_list = kept;
        Ok(MENU_RETURN_NO_LOOP)
    }

    fn quit_cmd(&mut self) -> Result<i32> {
        self.del_list.clear();
        write_out(self.out, b"Bye.\n")?;
        Ok(MENU_RETURN_NO_LOOP)
    }

    fn help_cmd(&mut self) -> Result<i32> {
        self.write_slot(|c| &c.help)?;
        write_out(
            self.out,
            b"clean               - start cleaning\nfilter by pattern   - exclude items from deletion\nselect by numbers   - select items to be deleted by numbers\nask each            - confirm each deletion (like \"rm -i\")\nquit                - stop cleaning\nhelp                - this screen\n?                   - help for prompt selection\n",
        )?;
        self.write_slot(|c| &c.reset)?;
        Ok(0)
    }

    fn dispatch(&mut self, action: Action) -> Result<i32> {
        match action {
            Action::Clean => Ok(MENU_RETURN_NO_LOOP),
            Action::Filter => self.filter_by_patterns_cmd(),
            Action::Select => self.select_by_numbers_cmd(),
            Action::AskEach => self.ask_each_cmd(),
            Action::Quit => self.quit_cmd(),
            Action::Help => self.help_cmd(),
        }
    }

    fn run(&mut self) -> Result<()> {
        let menus = [
            MenuItem { hotkey: b'c', title: "clean", selected: false, action: Action::Clean },
            MenuItem {
                hotkey: b'f',
                title: "filter by pattern",
                selected: false,
                action: Action::Filter,
            },
            MenuItem {
                hotkey: b's',
                title: "select by numbers",
                selected: false,
                action: Action::Select,
            },
            MenuItem { hotkey: b'a', title: "ask each", selected: false, action: Action::AskEach },
            MenuItem { hotkey: b'q', title: "quit", selected: false, action: Action::Quit },
            MenuItem { hotkey: b'h', title: "help", selected: false, action: Action::Help },
        ];
        while !self.del_list.is_empty() {
            self.write_slot(|c| &c.header)?;
            if self.del_list.len() == 1 {
                write_out(self.out, b"Would remove the following item:\n")?;
            } else {
                write_out(self.out, b"Would remove the following items:\n")?;
            }
            self.write_slot(|c| &c.reset)?;
            self.pretty_print_dels()?;
            let options = MenuOptions {
                header: Some("*** Commands ***"),
                prompt: Some("What now"),
                flags: MENU_OPTS_SINGLETON,
            };
            let stuff = Stuff::MenuItems(&menus);
            let choice = self.list_and_choose(&options, &stuff)?;
            match choice {
                MenuChoice::Eof => {
                    self.quit_cmd()?;
                }
                MenuChoice::Indices(indices) => {
                    if let Some(&index) = indices.first()
                        && let Some(item) = menus.get(index)
                    {
                        let ret = self.dispatch(item.action)?;
                        if ret != MENU_RETURN_NO_LOOP {
                            if self.del_list.is_empty() {
                                self.write_slot(|c| &c.error)?;
                                write_out(self.out, b"No more files to clean, exiting.\n")?;
                                self.write_slot(|c| &c.reset)?;
                                break;
                            }
                            continue;
                        }
                    }
                }
            }
            break;
        }
        Ok(())
    }
}
