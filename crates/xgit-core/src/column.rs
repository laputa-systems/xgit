//! Column layout for command output, ported from upstream `column.c` and `builtin/column.c`.

mod width;

use std::io::IsTerminal as _;
use std::os::unix::ffi::OsStrExt as _;

use crate::config::{Config, Entry, Origin};
use crate::environment::Environment;
use crate::error::message;
use crate::number;
use crate::{Error, Result};

const LAYOUT_MASK: u32 = 0x000f;
const ENABLE_MASK: u32 = 0x0030;
const PARSEOPT: u32 = 0x0040;
const DENSE: u32 = 0x0080;

const DISABLED: u32 = 0x0000;
const ENABLED: u32 = 0x0010;
const AUTO: u32 = 0x0020;

const COLUMN: u32 = 0;
const ROW: u32 = 1;
const PLAIN: u32 = 15;

const LAYOUT_SET: u8 = 1;
const ENABLE_SET: u8 = 2;

/// Layout settings chosen by `column.*` and `--column`/`--mode`, packed as upstream
/// `column.h` packs them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Colopts(u32);

impl Colopts {
    /// Applies every `column.ui` and, with a command, `column.<command>` setting in order.
    /// Upstream `git_column_config` over a whole configuration.
    pub fn from_config(config: &Config, command: Option<&[u8]>) -> Result<Self> {
        let mut colopts = Self::default();
        for entry in config.entries() {
            let Some(key) = entry.key.strip_prefix(b"column.") else { continue };
            if key != b"ui" && command != Some(key) {
                continue;
            }
            let Some(value) = entry.value.as_deref() else {
                let problem = message([&"missing value for '" as _, &entry.key as _, &"'" as _]);
                return Err(config_died(entry, problem, None));
            };
            if let Err(remainder) = colopts.parse_config(value) {
                let problem = message([&"unsupported option '" as _, &remainder as _, &"'" as _]);
                let second = message([
                    &"error: invalid column." as _,
                    &key as _,
                    &" mode " as _,
                    &value as _,
                ]);
                return Err(config_died(entry, problem, Some(second)));
            }
        }
        Ok(colopts)
    }

    /// The `--column` and `--mode` command-line role. Upstream `parseopt_column_callback`.
    pub fn parseopt(&mut self, value: Option<&[u8]>, unset: bool) -> Result<()> {
        self.0 |= PARSEOPT;
        self.0 &= !ENABLE_MASK;
        if unset {
            return Ok(());
        }
        self.0 |= ENABLED;
        if let Some(value) = value {
            self.parse_config(value).map_err(|remainder| Error::Failed {
                message: message([&"unsupported option '" as _, &remainder as _, &"'" as _]),
                status: 129,
            })?;
        }
        Ok(())
    }

    /// Replaces every setting with a raw packed value, as `--raw-mode` does.
    pub fn set_raw(&mut self, value: u32) {
        self.0 = value;
    }

    /// Resolves `auto` against the terminal and pager. Upstream `finalize_colopts`, with
    /// `None` for its negative argument meaning to ask whether standard output is a terminal.
    pub fn finalize(&mut self, environment: &Environment, stdout_is_tty: Option<bool>) -> Result<()> {
        if self.0 & ENABLE_MASK != AUTO {
            return Ok(());
        }
        let tty = match stdout_is_tty {
            Some(tty) => tty,
            None => std::io::stdout().is_terminal(),
        };
        self.0 &= !ENABLE_MASK;
        if tty || environment.flag("GIT_PAGER_IN_USE", false)? {
            self.0 |= ENABLED;
        }
        Ok(())
    }

    pub fn active(&self) -> bool {
        self.0 & ENABLE_MASK == ENABLED
    }

    fn layout(&self) -> Option<Layout> {
        match self.0 & LAYOUT_MASK {
            COLUMN => Some(Layout::Column),
            ROW => Some(Layout::Row),
            PLAIN => Some(Layout::Plain),
            _ => None,
        }
    }

    fn parse_config(&mut self, value: &[u8]) -> std::result::Result<(), Vec<u8>> {
        let mut group_set = 0_u8;
        let mut at = 0;
        let separator = |byte: u8| byte == b' ' || byte == b',';
        while at < value.len() {
            let len = value[at..].iter().take_while(|&&byte| !separator(byte)).count();
            if len > 0 {
                self.parse_option(&value[at..], &value[at..at + len], &mut group_set)?;
                at += len;
            }
            at += value[at..].iter().take_while(|&&byte| separator(byte)).count();
        }
        if group_set & LAYOUT_SET != 0 && group_set & ENABLE_SET == 0 {
            self.0 = (self.0 & !ENABLE_MASK) | ENABLED;
        }
        Ok(())
    }

    fn parse_option(
        &mut self,
        remainder: &[u8],
        arg: &[u8],
        group_set: &mut u8,
    ) -> std::result::Result<(), Vec<u8>> {
        let options: [(&[u8], u32, u32); 7] = [
            (b"always", ENABLED, ENABLE_MASK),
            (b"never", DISABLED, ENABLE_MASK),
            (b"auto", AUTO, ENABLE_MASK),
            (b"plain", PLAIN, LAYOUT_MASK),
            (b"column", COLUMN, LAYOUT_MASK),
            (b"row", ROW, LAYOUT_MASK),
            (b"dense", DENSE, 0),
        ];
        for (name, value, mask) in options {
            let mut set = true;
            let mut text = arg;
            if mask == 0 && text.len() > 2 && text.starts_with(b"no") {
                text = &text[2..];
                set = false;
            }
            if text != name {
                continue;
            }
            if mask != 0 {
                match mask {
                    ENABLE_MASK => *group_set |= ENABLE_SET,
                    LAYOUT_MASK => *group_set |= LAYOUT_SET,
                    _ => {}
                }
                self.0 = (self.0 & !mask) | value;
            } else if set {
                self.0 |= value;
            } else {
                self.0 &= !value;
            }
            return Ok(());
        }
        Err(remainder.to_vec())
    }
}

fn config_died(entry: &Entry, problem: Vec<u8>, second: Option<Vec<u8>>) -> Error {
    let name = entry.key.as_slice();
    let fatal = match &entry.origin {
        Origin::File { path, line } => message([
            &"fatal: bad config variable '" as _,
            &name as _,
            &"' in file '" as _,
            &&**path as _,
            &format!("' at line {line}") as _,
        ]),
        Origin::CommandLine => message([
            &"fatal: unable to parse '" as _,
            &name as _,
            &"' from command-line config" as _,
        ]),
        Origin::Stdin { line } => message([
            &"fatal: bad config variable '" as _,
            &name as _,
            &format!("' in file '' at line {line}") as _,
        ]),
        Origin::Blob { name: blob, line } => message([
            &"fatal: bad config variable '" as _,
            &name as _,
            &"' in file '" as _,
            &&**blob as _,
            &format!("' at line {line}") as _,
        ]),
    };
    let mut text = problem;
    if let Some(second) = second {
        text.push(b'\n');
        text.extend_from_slice(&second);
    }
    text.push(b'\n');
    text.extend_from_slice(&fatal);
    Error::Failed { message: text, status: 128 }
}

/// How a line of output is laid out, as `column_options` in upstream `column.c`.
#[derive(Clone, Copy, Debug)]
pub struct Options<'a> {
    /// `--width`: maximum total width; zero means the terminal width minus one.
    pub width: i32,
    /// Spaces between cells.
    pub padding: u32,
    pub indent: &'a [u8],
    pub nl: &'a [u8],
}

impl Default for Options<'_> {
    fn default() -> Self {
        Self { width: 0, padding: 1, indent: b"", nl: b"\n" }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Column,
    Row,
    Plain,
}

/// Formats `items` into columns. Upstream `print_columns`.
pub fn print_columns(
    environment: &Environment,
    items: &[Vec<u8>],
    colopts: Colopts,
    options: &Options,
) -> Result<Vec<u8>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    if !colopts.active() {
        return Ok(display_plain(items, b"", b"\n"));
    }
    match colopts.layout() {
        Some(Layout::Plain) => Ok(display_plain(items, options.indent, options.nl)),
        Some(layout) => {
            let width = if options.width != 0 {
                i64::from(options.width)
            } else {
                terminal_columns(environment) - 1
            };
            display_table(items, colopts, options, width, layout)
        }
        None => Err(Error::unsupported(format!(
            "column layout mode {}",
            colopts.0 & LAYOUT_MASK
        ))),
    }
}

fn display_plain(items: &[Vec<u8>], indent: &[u8], nl: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in items {
        out.extend_from_slice(indent);
        out.extend_from_slice(item);
        out.extend_from_slice(nl);
    }
    out
}

fn terminal_columns(environment: &Environment) -> i64 {
    let given = environment
        .get("COLUMNS")
        .and_then(|text| number::leading_decimal(text.as_bytes()))
        .map(|(columns, _)| columns)
        .filter(|columns| *columns > 0);
    let measured = || {
        rustix::termios::tcgetwinsize(std::io::stdout())
            .ok()
            .map(|size| i64::from(size.ws_col))
    };
    given.or_else(|| measured().filter(|columns| *columns > 0)).unwrap_or(80)
}

struct Table<'a> {
    items: &'a [Vec<u8>],
    layout: Layout,
    dense: bool,
    indent: &'a [u8],
    nl: &'a [u8],
    padding: i64,
    max_width: i64,
    rows: i32,
    cols: i32,
    len: Vec<i64>,
    widest: Vec<usize>,
}

fn display_table(
    items: &[Vec<u8>],
    colopts: Colopts,
    options: &Options,
    total_width: i64,
    layout: Layout,
) -> Result<Vec<u8>> {
    let mut table = Table {
        items,
        layout,
        dense: colopts.0 & DENSE != 0,
        indent: options.indent,
        nl: options.nl,
        padding: i64::from(options.padding),
        max_width: total_width,
        rows: 0,
        cols: 0,
        len: items.iter().map(|item| width::strnwidth(item, true) as i64).collect(),
        widest: Vec::new(),
    };
    let initial_width = table.layout();
    if table.dense {
        table.shrink_columns()?;
    }
    Ok(table.render(initial_width))
}

impl Table<'_> {
    fn index_of(&self, x: i64, y: i64) -> i64 {
        match self.layout {
            Layout::Column => x * i64::from(self.rows) + y,
            _ => y * i64::from(self.cols) + x,
        }
    }

    fn layout(&mut self) -> i64 {
        let longest = self.len.iter().copied().max().unwrap_or(0);
        let cell = longest + self.padding;
        let available = (self.max_width as u64).wrapping_sub(self.indent.len() as u64);
        let quotient = if cell == 0 { 0 } else { available / (cell as u64) };
        let mut cols = quotient as i32;
        if cols == 0 {
            cols = 1;
        }
        self.cols = cols;
        self.rows = div_round_up(self.items.len() as i32, cols);
        cell
    }

    fn allocate_widest(&mut self) -> Result<()> {
        let count = self.cols as i64 as usize;
        if count != 0 && count > usize::MAX / 4 {
            return Err(Error::fatal(format!("size_t overflow: 4 * {count}")));
        }
        let needed = if self.cols > 0 {
            (self.cols as usize).min(self.items.len())
        } else {
            0
        };
        self.widest = vec![0; needed];
        Ok(())
    }

    fn compute_column_width(&mut self) {
        let cols = if self.cols > 0 { self.cols as usize } else { 0 };
        let upto = cols.min(self.items.len());
        self.widest = vec![0; upto];
        let count = self.items.len() as i64;
        for x in 0..upto {
            let x = x as i64;
            let mut best = self.index_of(x, 0);
            for y in 0..i64::from(self.rows) {
                let i = self.index_of(x, y);
                if i >= 0 && i < count {
                    let i = i as usize;
                    if best >= 0
                        && best < count
                        && self.len[best as usize] < self.len[i]
                    {
                        best = i as i64;
                    }
                }
            }
            self.widest[x as usize] = best.max(0) as usize;
        }
    }

    fn shrink_columns(&mut self) -> Result<()> {
        self.allocate_widest()?;
        while self.rows > 1 {
            let rows = self.rows;
            let cols = self.cols;
            self.rows -= 1;
            self.cols = div_round_up(self.items.len() as i32, self.rows);
            if self.cols != cols {
                self.allocate_widest()?;
            }
            self.compute_column_width();
            let mut total_width = self.indent.len() as i64;
            let columns = if self.cols > 0 { self.cols as usize } else { 0 };
            for x in 0..columns {
                let widest = self.widest.get(x).copied().unwrap_or(0);
                let len = self.len.get(widest).copied().unwrap_or(0);
                total_width += len;
                total_width += self.padding;
            }
            if total_width > self.max_width {
                self.rows = rows;
                self.cols = cols;
                break;
            }
        }
        self.compute_column_width();
        Ok(())
    }

    fn render(&self, initial_width: i64) -> Vec<u8> {
        let mut out = Vec::new();
        let count = self.items.len() as i64;
        let mut y = 0_i64;
        while y < i64::from(self.rows) {
            let mut x = 0_i64;
            while x < i64::from(self.cols) {
                let i = self.index_of(x, y);
                if i >= count || i < 0 {
                    break;
                }
                let index = i as usize;
                let mut len = self.len[index];
                if self.dense {
                    let widest_index = self.widest.get(x as usize).copied().unwrap_or(0);
                    let widest_len = self.len.get(widest_index).copied().unwrap_or(0);
                    if widest_len < initial_width {
                        len += initial_width - widest_len;
                        len -= self.padding;
                    }
                }
                let newline = match self.layout {
                    Layout::Column => i + i64::from(self.rows) >= count,
                    Layout::Row => x == i64::from(self.cols) - 1 || i == count - 1,
                    Layout::Plain => false,
                };
                if x == 0 {
                    out.extend_from_slice(self.indent);
                }
                out.extend_from_slice(&self.items[index]);
                if newline {
                    out.extend_from_slice(self.nl);
                } else {
                    let spaces = initial_width - len;
                    if spaces > 0 {
                        out.extend(std::iter::repeat_n(b' ', spaces as usize));
                    }
                }
                x += 1;
            }
            y += 1;
        }
        out
    }
}

fn div_round_up(numerator: i32, denominator: i32) -> i32 {
    let value = (i64::from(numerator) + i64::from(denominator) - 1) / i64::from(denominator);
    value as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(lines: &[&str]) -> Vec<Vec<u8>> {
        lines.iter().map(|line| line.as_bytes().to_vec()).collect()
    }

    fn lista() -> Vec<Vec<u8>> {
        items(&["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven"])
    }

    fn environment(columns: Option<&str>) -> Environment {
        let mut environment = Environment::default();
        if let Some(columns) = columns {
            environment.set("COLUMNS", columns);
        }
        environment
    }

    fn render(mode: &str, columns: Option<&str>, options: Options<'_>) -> String {
        let environment = environment(columns);
        let mut colopts = Colopts::default();
        colopts.parseopt(Some(mode.as_bytes()), false).unwrap();
        colopts.finalize(&environment, Some(false)).unwrap();
        let output = print_columns(&environment, &lista(), colopts, &options).unwrap();
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn plain_and_disabled_modes_print_one_item_per_line() {
        let raw: String = lista().iter().map(|item| format!("{}\n", String::from_utf8_lossy(item))).collect();
        assert_eq!(render("never", Some("80"), Options { indent: b"Z", ..Default::default() }), raw);
        assert_eq!(
            render("plain", Some("80"), Options { indent: b"Z", ..Default::default() }),
            raw.lines().map(|line| format!("Z{line}\n")).collect::<String>()
        );
        assert_eq!(
            render("plain", Some("80"), Options { nl: b"Z\n", ..Default::default() }),
            raw.lines().map(|line| format!("{line}Z\n")).collect::<String>()
        );
        let mut disabled = Colopts::default();
        disabled.finalize(&environment(None), Some(false)).unwrap();
        let output = print_columns(&environment(None), &lista(), disabled, &Options::default()).unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), raw);
    }

    #[test]
    fn columns_at_eighty_and_twenty_match_upstream() {
        let wide = "one    two    three  four   five   six    seven  eight  nine   ten    eleven\n";
        assert_eq!(render("column", Some("80"), Options::default()), wide);
        let narrow = "\
one    seven
two    eight
three  nine
four   ten
five   eleven
six
";
        assert_eq!(render("column", Some("20"), Options::default()), narrow);
        assert_eq!(render("column,nodense", Some("20"), Options::default()), narrow);
        let dense = "\
one   five  nine
two   six   ten
three seven eleven
four  eight
";
        assert_eq!(render("column,dense", Some("20"), Options::default()), dense);
        let single: String = lista().iter().map(|item| format!("{}\n", String::from_utf8_lossy(item))).collect();
        assert_eq!(render("column", Some("1"), Options::default()), single);
        assert_eq!(render("column", Some("80"), Options { width: 1, ..Default::default() }), single);
    }

    #[test]
    fn rows_padding_and_indent_match_upstream() {
        let rows = "\
one    two
three  four
five   six
seven  eight
nine   ten
eleven
";
        assert_eq!(render("row", Some("20"), Options::default()), rows);
        assert_eq!(render("row,nodense", Some("20"), Options::default()), rows);
        let dense = "\
one   two    three
four  five   six
seven eight  nine
ten   eleven
";
        assert_eq!(render("row,dense", Some("20"), Options::default()), dense);
        let padded = "\
one     seven
two     eight
three   nine
four    ten
five    eleven
six
";
        assert_eq!(render("column", Some("20"), Options { padding: 2, ..Default::default() }), padded);
        let indented = "  one    seven\n  two    eight\n  three  nine\n  four   ten\n  five   eleven\n  six\n";
        assert_eq!(render("column", Some("20"), Options { indent: b"  ", ..Default::default() }), indented);
    }

    #[test]
    fn modes_parse_like_column_config() {
        let mut colopts = Colopts::default();
        colopts.parseopt(Some(b"column,dense"), false).unwrap();
        assert!(colopts.active());
        assert!(colopts.0 & DENSE != 0);
        colopts.parseopt(Some(b"nodense"), false).unwrap();
        assert!(colopts.0 & DENSE == 0);
        assert_eq!(colopts.layout(), Some(Layout::Column));
        colopts.parseopt(Some(b"row"), false).unwrap();
        assert_eq!(colopts.layout(), Some(Layout::Row));
        colopts.parseopt(Some(b"never"), false).unwrap();
        assert!(!colopts.active());
        colopts.parseopt(None, false).unwrap();
        assert!(colopts.active());
        colopts.parseopt(None, true).unwrap();
        assert!(!colopts.active());
        let error = Colopts::default().parseopt(Some(b"bogus,column"), false).unwrap_err();
        assert_eq!(
            error,
            Error::Failed { message: b"unsupported option 'bogus,column'".to_vec(), status: 129 }
        );
    }

    #[test]
    fn config_and_auto_resolve_in_order() {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.push_config(b"column.ui", Some(b"auto"));
        environment.push_config(b"column.branch", Some(b"row dense"));
        let config = Config::load(&environment, None).unwrap();
        let mut colopts = Colopts::from_config(&config, Some(b"branch")).unwrap();
        colopts.finalize(&environment, Some(false)).unwrap();
        assert!(colopts.active());
        assert_eq!(colopts.layout(), Some(Layout::Row));
        assert!(colopts.0 & DENSE != 0);
        let mut colopts = Colopts::from_config(&config, None).unwrap();
        assert_eq!(colopts.0 & ENABLE_MASK, AUTO);
        colopts.finalize(&environment, Some(false)).unwrap();
        assert!(!colopts.active());
        let mut colopts = Colopts::from_config(&config, None).unwrap();
        colopts.finalize(&environment, Some(true)).unwrap();
        assert!(colopts.active());

        let mut tty = Environment::default();
        tty.set("GIT_PAGER_IN_USE", "true");
        let mut colopts = Colopts::from_config(&config, None).unwrap();
        colopts.finalize(&tty, Some(false)).unwrap();
        assert!(colopts.active());

        let mut wrong = Environment::default();
        wrong.set("GIT_CONFIG_NOSYSTEM", "1");
        wrong.push_config(b"column.ui", Some(b"bogus"));
        let config = Config::load(&wrong, None).unwrap();
        let error = Colopts::from_config(&config, None).unwrap_err();
        let Error::Failed { message, status } = error else { panic!("unexpected error") };
        assert_eq!(status, 128);
        let text = String::from_utf8(message).unwrap();
        assert!(text.starts_with("unsupported option 'bogus'\nerror: invalid column.ui mode bogus\nfatal: "), "{text}");
    }

    #[test]
    fn raw_mode_and_empty_input_behave_like_upstream() {
        let mut colopts = Colopts::default();
        colopts.set_raw(0x10 | 0x01);
        let output = print_columns(&environment(Some("80")), &items(&["one", "two"]), colopts, &Options::default()).unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), "one two\n");
        let output = print_columns(&environment(None), &[], colopts, &Options::default()).unwrap();
        assert!(output.is_empty());
        let mut bad = Colopts::default();
        bad.set_raw(0x10 | 2);
        assert!(print_columns(&environment(None), &items(&["a"]), bad, &Options::default()).is_err());
    }
}
