//! `git add -i`: the command loop, its lists and its subcommands.

use std::io::{BufRead, Write};

use crate::add::{StageFlags, stage_file};
use crate::dir::{Dir, index_name_is_other};
use crate::error::message;
use crate::index::{AddOptions, Entry, RefreshOptions, Stage, is_missing};
use crate::loose;
use crate::pathspec::Pathspec;
use crate::tree;
use crate::{Error, Result};

use super::config::{Config, RESET};
use super::patch::run_add_p_with_config;
use super::session::{read_line, write_bytes, Session};
use super::stats::{get_modified_files, FileItem, Filter};

pub(crate) trait PrefixItem {
    fn prefix_length(&self) -> usize;
    fn set_prefix_length(&mut self, length: usize);
}

impl PrefixItem for FileItem {
    fn prefix_length(&self) -> usize {
        self.prefix_length
    }
    fn set_prefix_length(&mut self, length: usize) {
        self.prefix_length = length;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandKind {
    Status,
    Update,
    Revert,
    AddUntracked,
    Patch,
    Diff,
    Quit,
    Help,
}

#[derive(Clone, Copy, Debug)]
struct CommandItem {
    prefix_length: usize,
    kind: CommandKind,
}

impl PrefixItem for CommandItem {
    fn prefix_length(&self) -> usize {
        self.prefix_length
    }
    fn set_prefix_length(&mut self, length: usize) {
        self.prefix_length = length;
    }
}

struct ListItem<T> {
    name: Vec<u8>,
    util: T,
}

struct PrefixList<T> {
    items: Vec<ListItem<T>>,
    sorted: Vec<usize>,
    selected: Vec<bool>,
}

impl<T> Default for PrefixList<T> {
    fn default() -> Self {
        Self { items: Vec::new(), sorted: Vec::new(), selected: Vec::new() }
    }
}

impl<T> PrefixList<T> {
    fn clear(&mut self) {
        self.items.clear();
        self.sorted.clear();
        self.selected.clear();
    }
    fn is_sorted(&self) -> bool {
        self.sorted.len() == self.items.len()
    }
}

impl<T: PrefixItem> PrefixList<T> {
    fn extend_prefix_length(name: &[u8], len: &mut usize, other: &[u8], max_length: usize) {
        let prefix = *len;
        if prefix == 0 || name.get(..prefix) != other.get(..prefix) {
            return;
        }
        loop {
            let c = name.get(*len).copied().unwrap_or(0);
            if c == 0 {
                *len = 0;
                break;
            }
            *len += 1;
            if *len > max_length || c >= 0x80 {
                *len = 0;
                break;
            }
            if c != other.get(*len - 1).copied().unwrap_or(0) {
                break;
            }
        }
    }

    fn find_unique_prefixes(&mut self) {
        if self.is_sorted() {
            return;
        }
        self.sorted = (0..self.items.len()).collect();
        self.sorted.sort_by(|&left, &right| self.items[left].name.cmp(&self.items[right].name));
        for position in 0..self.sorted.len() {
            let index = self.sorted[position];
            let mut len = 0usize;
            while len < 1 {
                let c = self.items[index].name.get(len).copied().unwrap_or(0);
                len += 1;
                if c == 0 || c >= 0x80 {
                    len = 0;
                    break;
                }
            }
            if position > 0 {
                let other = self.items[self.sorted[position - 1]].name.clone();
                Self::extend_prefix_length(&self.items[index].name, &mut len, &other, 4);
            }
            if position + 1 < self.sorted.len() && len != 0 {
                let other = self.items[self.sorted[position + 1]].name.clone();
                Self::extend_prefix_length(&self.items[index].name, &mut len, &other, 4);
            }
            self.items[index].util.set_prefix_length(len);
        }
    }

    fn find_unique(&self, string: &[u8]) -> Option<usize> {
        let index = self
            .sorted
            .partition_point(|&at| self.items[at].name.as_slice() < string);
        let exact = self.sorted.get(index).copied().filter(|&at| self.items[at].name == string);
        if let Some(at) = exact {
            return Some(at);
        }
        if index > 0 {
            let previous = self.sorted[index - 1];
            if self.items[previous].name.starts_with(string) {
                return None;
            }
        }
        if index + 1 < self.sorted.len() {
            let next = self.sorted[index + 1];
            if self.items[next].name.starts_with(string) {
                return None;
            }
        }
        if index < self.sorted.len() {
            let at = self.sorted[index];
            if self.items[at].name.starts_with(string) {
                return Some(at);
            }
        }
        None
    }
}

fn is_valid_prefix(name: &[u8], length: usize) -> bool {
    if length == 0 || name.len() < length {
        return false;
    }
    let prefix = &name[..length];
    if prefix.iter().any(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b',')) {
        return false;
    }
    if prefix[0] == b'-' || prefix[0].is_ascii_digit() {
        return false;
    }
    if length == 1 && (prefix[0] == b'*' || prefix[0] == b'?') {
        return false;
    }
    true
}

fn colored(cfg: &Config, color: &[u8], text: &[u8]) -> Vec<u8> {
    if color.is_empty() {
        return text.to_vec();
    }
    let mut out = Vec::new();
    out.extend_from_slice(color);
    out.extend_from_slice(text);
    out.extend_from_slice(RESET);
    let _ = cfg;
    out
}

fn colored_line(cfg: &Config, color: &[u8], text: &[u8]) -> Vec<u8> {
    let mut out = colored(cfg, color, text);
    out.push(b'\n');
    out
}

fn pad_left(text: &[u8], width: usize) -> Vec<u8> {
    let mut out = Vec::new();
    if text.len() < width {
        out.extend(std::iter::repeat_n(b' ', width - text.len()));
    }
    out.extend_from_slice(text);
    out
}

fn render_adddel(adddel: &super::stats::AddDel, no_changes: &[u8]) -> Vec<u8> {
    if adddel.binary {
        return b"binary".to_vec();
    }
    if adddel.seen {
        return format!("+{}/-{}", adddel.added, adddel.deleted).into_bytes();
    }
    no_changes.to_vec()
}

struct PrintFileData {
    color: Vec<u8>,
    reset: Vec<u8>,
    only_names: bool,
}

fn print_file_item(data: &PrintFileData, index: usize, selected: bool, item: &ListItem<FileItem>) -> Vec<u8> {
    let file = &item.util;
    let mut highlighted = None;
    if file.prefix_length > 0 && is_valid_prefix(&item.name, file.prefix_length) {
        let mut name = Vec::new();
        name.extend_from_slice(&data.color);
        name.extend_from_slice(&item.name[..file.prefix_length]);
        name.extend_from_slice(&data.reset);
        name.extend_from_slice(&item.name[file.prefix_length..]);
        highlighted = Some(name);
    }
    let shown = highlighted.as_deref().unwrap_or(&item.name);
    let mut out = Vec::new();
    out.push(if selected { b'*' } else { b' ' });
    out.extend_from_slice(format!("{:>2}: ", index + 1).as_bytes());
    if data.only_names {
        out.extend_from_slice(shown);
        return out;
    }
    let index_text = render_adddel(&file.index, b"unchanged");
    let worktree_text = render_adddel(&file.worktree, b"nothing");
    out.extend_from_slice(&pad_left(&index_text, 12));
    out.push(b' ');
    out.extend_from_slice(&pad_left(&worktree_text, 12));
    out.push(b' ');
    out.extend_from_slice(shown);
    out
}

struct PrintCommandData {
    color: Vec<u8>,
    reset: Vec<u8>,
}

fn print_command_item(
    data: &PrintCommandData,
    index: usize,
    _selected: bool,
    item: &ListItem<CommandItem>,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(format!(" {:>2}: ", index + 1).as_bytes());
    let length = item.util.prefix_length;
    if length == 0 || !is_valid_prefix(&item.name, length) {
        out.extend_from_slice(&item.name);
        return out;
    }
    out.extend_from_slice(&data.color);
    out.extend_from_slice(&item.name[..length]);
    out.extend_from_slice(&data.reset);
    out.extend_from_slice(&item.name[length..]);
    out
}

enum PrintKind<'a> {
    File(&'a PrintFileData),
    Command(&'a PrintCommandData),
}

trait PrintItem: Sized {
    fn render(data: &PrintKind<'_>, index: usize, selected: bool, item: &ListItem<Self>) -> Vec<u8>;
}

impl PrintItem for FileItem {
    fn render(data: &PrintKind<'_>, index: usize, selected: bool, item: &ListItem<Self>) -> Vec<u8> {
        match data {
            PrintKind::File(print) => print_file_item(print, index, selected, item),
            PrintKind::Command(_) => Vec::new(),
        }
    }
}

impl PrintItem for CommandItem {
    fn render(data: &PrintKind<'_>, index: usize, selected: bool, item: &ListItem<Self>) -> Vec<u8> {
        match data {
            PrintKind::Command(print) => print_command_item(print, index, selected, item),
            PrintKind::File(_) => Vec::new(),
        }
    }
}

struct ListOptions<'a> {
    columns: usize,
    header: Option<&'a [u8]>,
    print: PrintKind<'a>,
}

struct ChooseOptions<'a> {
    list: ListOptions<'a>,
    prompt: &'a [u8],
    singleton: bool,
    immediate: bool,
    command_help: bool,
}

struct AddI<'a, 'b> {
    session: &'b Session<'a>,
    cfg: Config,
    input: &'b mut dyn BufRead,
    out: &'b mut dyn Write,
    err: &'b mut dyn Write,
}

impl AddI<'_, '_> {
    fn out(&mut self, bytes: &[u8]) -> Result<()> {
        write_bytes(self.out, bytes)
    }

    fn err(&mut self, bytes: &[u8]) -> Result<()> {
        write_bytes(self.err, bytes)
    }

    fn render_list<T: PrintItem>(&mut self, list: &[ListItem<T>], selected: Option<&[bool]>, opts: &ListOptions<'_>) -> Result<()> {
        if list.is_empty() {
            return Ok(());
        }
        if let Some(header) = opts.header {
            let line = colored_line(&self.cfg, &self.cfg.header_color, header);
            self.out(&line)?;
        }
        let mut last_lf = false;
        for (index, item) in list.iter().enumerate() {
            let is_selected = selected.is_some_and(|selected| selected.get(index).copied().unwrap_or(false));
            let mut line = T::render(&opts.print, index, is_selected, item);
            if opts.columns != 0 && (index + 1) % opts.columns != 0 {
                line.push(b'\t');
                last_lf = false;
            } else {
                line.push(b'\n');
                last_lf = true;
            }
            self.out(&line)?;
        }
        if !last_lf {
            self.out(b"\n")?;
        }
        Ok(())
    }

    fn print_help(&mut self, command_help: bool) -> Result<()> {
        let color = self.cfg.help_color.clone();
        let lines: &[&str] = if command_help {
            &[
                "Prompt help:",
                "1          - select a numbered item",
                "foo        - select item based on unique prefix",
                "           - (empty) select nothing",
            ]
        } else {
            &[
                "Prompt help:",
                "1          - select a single item",
                "3-5        - select a range of items",
                "2-3,6-9    - select multiple ranges",
                "foo        - select item based on unique prefix",
                "-...       - unselect specified items",
                "*          - choose all items",
                "           - (empty) finish selecting",
            ]
        };
        for line in lines {
            let bytes = colored_line(&self.cfg, &color, line.as_bytes());
            self.out(&bytes)?;
        }
        Ok(())
    }

    fn list_and_choose<T: PrefixItem + PrintItem>(
        &mut self,
        items: &mut PrefixList<T>,
        opts: &ChooseOptions<'_>,
    ) -> Result<i64> {
        let singleton = opts.singleton;
        let immediate = opts.immediate;
        let mut res: i64 = if singleton { -1 } else { 0 };
        if !singleton {
            items.selected = vec![false; items.items.len()];
        }
        items.find_unique_prefixes();
        loop {
            let selected = if singleton { None } else { Some(items.selected.as_slice()) };
            self.render_list(&items.items, selected, &opts.list)?;
            let prompt = colored(&self.cfg, &self.cfg.prompt_color, opts.prompt);
            self.out(&prompt)?;
            self.out(if singleton { b"> " } else { b">> " })?;
            self.out.flush().map_err(|error| {
                Error::fatal(format!("write failure on standard output: {}", crate::error::errno_text(&error)))
            })?;
            let input = read_line(self.input)?;
            let Some(line) = input else {
                self.out(b"\n")?;
                if immediate {
                    res = -2;
                }
                break;
            };
            if line.is_empty() {
                break;
            }
            if line == b"?" {
                self.print_help(opts.command_help)?;
                continue;
            }
            let mut at = 0usize;
            loop {
                while at < line.len() && matches!(line[at], b' ' | b'\t' | b'\r' | b'\n' | b',') {
                    at += 1;
                }
                if at >= line.len() {
                    break;
                }
                let start = at;
                while at < line.len() && !matches!(line[at], b' ' | b'\t' | b'\r' | b'\n' | b',') {
                    at += 1;
                }
                let mut token = &line[start..at];
                let mut choose = true;
                if token.first() == Some(&b'-') {
                    choose = false;
                    token = &token[1..];
                }
                let mut from: i64 = -1;
                let mut to: i64 = -1;
                if token == b"*" {
                    from = 0;
                    to = items.items.len() as i64;
                } else if token.first().is_some_and(u8::is_ascii_digit) {
                    let digits = token.iter().take_while(|byte| byte.is_ascii_digit()).count();
                    let value: u64 = std::str::from_utf8(&token[..digits])
                        .ok()
                        .and_then(|text| text.parse().ok())
                        .unwrap_or(0);
                    from = value as i64 - 1;
                    if digits == token.len() {
                        to = from + 1;
                    } else if token.get(digits) == Some(&b'-') {
                        let rest = &token[digits + 1..];
                        if rest.is_empty() {
                            to = items.items.len() as i64;
                        } else if rest.iter().all(u8::is_ascii_digit) {
                            to = std::str::from_utf8(rest)
                                .ok()
                                .and_then(|text| text.parse::<u64>().ok())
                                .map_or(-1, |value| value as i64);
                        } else {
                            from = -1;
                        }
                    } else {
                        from = -1;
                    }
                }
                if from < 0 {
                    if let Some(index) = items.find_unique(token) {
                        from = index as i64;
                        to = from + 1;
                    }
                }
                if from < 0
                    || from >= items.items.len() as i64
                    || (singleton && from + 1 != to)
                {
                    let mut text = b"Huh (".to_vec();
                    text.extend_from_slice(token);
                    text.extend_from_slice(b")?");
                    let line = colored_line(&self.cfg, &self.cfg.error_color.clone(), &text);
                    self.err(&line)?;
                    break;
                } else if singleton {
                    res = from;
                    break;
                }
                if to > items.items.len() as i64 {
                    to = items.items.len() as i64;
                }
                let mut index = from;
                while index < to {
                    let slot = &mut items.selected[index as usize];
                    if *slot != choose {
                        *slot = choose;
                        res += if choose { 1 } else { -1 };
                    }
                    index += 1;
                }
            }
            if (immediate && res != -1) || line == b"*" {
                break;
            }
        }
        Ok(res)
    }
}

fn file_item_list(names: Vec<FileItem>) -> PrefixList<FileItem> {
    let items = names
        .into_iter()
        .map(|item| ListItem { name: item.name.clone(), util: item })
        .collect();
    PrefixList { items, sorted: Vec::new(), selected: Vec::new() }
}

fn files_header() -> Vec<u8> {
    let mut header = b"     ".to_vec();
    header.extend_from_slice(&pad_left(b"staged", 12));
    header.push(b' ');
    header.extend_from_slice(&pad_left(b"unstaged", 12));
    header.push(b' ');
    header.extend_from_slice(b"path");
    header
}

fn plural(count: i64, one: &str, many: &str) -> String {
    if count == 1 { one.to_owned() } else { many.to_owned() }
}

impl AddI<'_, '_> {
    fn fill_files(&self, files: &mut PrefixList<FileItem>, items: Vec<FileItem>) {
        *files = file_item_list(items);
    }

    fn run_status(
        &mut self,
        session: &Session<'_>,
        pathspec: &Pathspec,
        files: &mut PrefixList<FileItem>,
        print_file: &PrintFileData,
        header: &[u8],
    ) -> Result<i32> {
        let (items, _, _) = get_modified_files(session, pathspec, Filter::None)?;
        self.fill_files(files, items);
        let opts = ListOptions { columns: 0, header: Some(header), print: PrintKind::File(print_file) };
        self.render_list(&files.items, None, &opts)?;
        self.out(b"\n")?;
        Ok(0)
    }

    fn run_update(
        &mut self,
        session: &Session<'_>,
        pathspec: &Pathspec,
        files: &mut PrefixList<FileItem>,
        print_file: &PrintFileData,
        header: &[u8],
    ) -> Result<i32> {
        let (items, _, _) = get_modified_files(session, pathspec, Filter::WorktreeOnly)?;
        self.fill_files(files, items);
        if files.items.is_empty() {
            self.out(b"\n")?;
            return Ok(0);
        }
        let opts = ChooseOptions {
            list: ListOptions { columns: 0, header: Some(header), print: PrintKind::File(print_file) },
            prompt: b"Update",
            singleton: false,
            immediate: false,
            command_help: false,
        };
        let count = self.list_and_choose(files, &opts)?;
        if count <= 0 {
            self.out(b"\n")?;
            return Ok(0);
        }
        let names: Vec<Vec<u8>> = files
            .items
            .iter()
            .enumerate()
            .filter(|(index, _)| files.selected.get(*index).copied().unwrap_or(false))
            .map(|(_, item)| item.name.clone())
            .collect();
        let out = &mut *self.out;
        let result = session.locked_index(true, |index, worktree| {
            let writer = loose::Writer::open(session.odb, &session.repository.config, session.environment)?;
            for name in &names {
                match worktree.lstat(name) {
                    Err(error) if is_missing(&error) => index.remove(name)?,
                    Ok(_) => {
                        let ok = stage_file(
                            session.repository,
                            session.environment,
                            session.odb,
                            index,
                            worktree,
                            &writer,
                            name,
                            StageFlags::default(),
                            out,
                            session.odb.notices(),
                        )?;
                        if !ok {
                            return Err(Error::failed(message([
                                &"could not stage '" as _,
                                &name.as_slice() as _,
                                &"'" as _,
                            ])));
                        }
                    }
                    Err(_) => {
                        let ok = stage_file(
                            session.repository,
                            session.environment,
                            session.odb,
                            index,
                            worktree,
                            &writer,
                            name,
                            StageFlags::default(),
                            out,
                            session.odb.notices(),
                        )?;
                        if !ok {
                            return Err(Error::failed(message([
                                &"could not stage '" as _,
                                &name.as_slice() as _,
                                &"'" as _,
                            ])));
                        }
                    }
                }
            }
            Ok(())
        });
        result?;
        let line = format!("updated {count} {}\n", plural(count, "path", "paths"));
        self.out(line.as_bytes())?;
        self.out(b"\n")?;
        Ok(0)
    }

    fn run_revert(
        &mut self,
        session: &Session<'_>,
        pathspec: &Pathspec,
        files: &mut PrefixList<FileItem>,
        print_file: &PrintFileData,
        header: &[u8],
    ) -> Result<i32> {
        let (items, _, _) = get_modified_files(session, pathspec, Filter::IndexOnly)?;
        self.fill_files(files, items);
        if files.items.is_empty() {
            self.out(b"\n")?;
            return Ok(0);
        }
        let opts = ChooseOptions {
            list: ListOptions { columns: 0, header: Some(header), print: PrintKind::File(print_file) },
            prompt: b"Revert",
            singleton: false,
            immediate: false,
            command_help: false,
        };
        let count = self.list_and_choose(files, &opts)?;
        if count <= 0 {
            self.out(b"\n")?;
            return Ok(0);
        }
        let names: Vec<Vec<u8>> = files
            .items
            .iter()
            .enumerate()
            .filter(|(index, _)| files.selected.get(*index).copied().unwrap_or(false))
            .map(|(_, item)| item.name.clone())
            .collect();
        let head = session.head_tree()?;
        let mut notes: Vec<Vec<u8>> = Vec::new();
        session.locked_index(true, |index, worktree| {
            for name in &names {
                let from_tree = match &head {
                    Some(tree) => tree::find(session.odb, tree, name)?,
                    None => None,
                };
                let existing = index.find(name, Stage::Merged)?.cloned();
                match from_tree {
                    Some(located) if located.mode.is_some() => {
                        let mode = located.mode.unwrap_or(crate::tree::Mode::FILE);
                        if existing.as_ref().is_some_and(|entry| entry.mode == mode && entry.oid == located.oid) {
                            continue;
                        }
                        let entry = Entry::new(name.clone(), Stage::Merged, mode, located.oid);
                        index.add(entry, AddOptions { add: true, replace: true }, worktree.settings())?;
                    }
                    _ => {
                        if existing.is_some() {
                            index.remove(name)?;
                            notes.push(message([
                                &"note: " as _,
                                &name.as_slice() as _,
                                &" is untracked now.\n" as _,
                            ]));
                        }
                    }
                }
            }
            let _ = index.refresh(worktree, RefreshOptions::default())?;
            Ok(())
        })?;
        for note in &notes {
            self.out(note)?;
        }
        let line = format!("reverted {count} {}\n", plural(count, "path", "paths"));
        self.out(line.as_bytes())?;
        self.out(b"\n")?;
        Ok(0)
    }

    fn untracked_files(&self, session: &Session<'_>, pathspec: &Pathspec) -> Result<Vec<Vec<u8>>> {
        let index = session.read_index()?;
        let mut dir = Dir::new(
            session.environment,
            session.repository,
            &index,
            Some(session.odb),
            session.odb.notices(),
        )?;
        dir.setup_standard_excludes()?;
        dir.fill_directory(pathspec)?;
        let mut names = Vec::new();
        for entry in dir.entries() {
            if index_name_is_other(&index, &entry.name)? {
                names.push(entry.name.clone());
            }
        }
        Ok(names)
    }

    fn run_add_untracked(
        &mut self,
        session: &Session<'_>,
        pathspec: &Pathspec,
        print_file: &mut PrintFileData,
        header: &[u8],
    ) -> Result<i32> {
        let names = self.untracked_files(session, pathspec)?;
        let mut files: PrefixList<FileItem> = file_item_list(
            names.into_iter().map(FileItem::new).collect(),
        );
        if files.items.is_empty() {
            self.out(b"No untracked files.\n")?;
            self.out(b"\n")?;
            return Ok(0);
        }
        print_file.only_names = true;
        let opts = ChooseOptions {
            list: ListOptions { columns: 0, header: Some(header), print: PrintKind::File(print_file) },
            prompt: b"Add untracked",
            singleton: false,
            immediate: false,
            command_help: false,
        };
        let count = self.list_and_choose(&mut files, &opts)?;
        print_file.only_names = false;
        if count <= 0 {
            self.out(b"\n")?;
            return Ok(0);
        }
        let selected: Vec<Vec<u8>> = files
            .items
            .iter()
            .enumerate()
            .filter(|(index, _)| files.selected.get(*index).copied().unwrap_or(false))
            .map(|(_, item)| item.name.clone())
            .collect();
        let out = &mut *self.out;
        session.locked_index(true, |index, worktree| {
            let writer = loose::Writer::open(session.odb, &session.repository.config, session.environment)?;
            for name in &selected {
                let ok = stage_file(
                    session.repository,
                    session.environment,
                    session.odb,
                    index,
                    worktree,
                    &writer,
                    name,
                    StageFlags::default(),
                    out,
                    session.odb.notices(),
                )?;
                if !ok {
                    return Err(Error::failed(message([
                        &"could not stage '" as _,
                        &name.as_slice() as _,
                        &"'" as _,
                    ])));
                }
            }
            Ok(())
        })?;
        let line = format!("added {count} {}\n", plural(count, "path", "paths"));
        self.out(line.as_bytes())?;
        self.out(b"\n")?;
        Ok(0)
    }
}

impl AddI<'_, '_> {
    fn run_patch(
        &mut self,
        session: &Session<'_>,
        pathspec: &Pathspec,
        print_file: &PrintFileData,
        header: &[u8],
    ) -> Result<i32> {
        let (items, _unmerged_count, binary_count) =
            get_modified_files(session, pathspec, Filter::WorktreeOnly)?;
        let mut kept = Vec::new();
        for item in items {
            if item.index.binary || item.worktree.binary {
                continue;
            }
            if item.index.unmerged || item.worktree.unmerged {
                let mut text = b"ignoring unmerged: ".to_vec();
                text.extend_from_slice(&item.name);
                let line = colored_line(&self.cfg, &self.cfg.error_color.clone(), &text);
                self.err(&line)?;
                continue;
            }
            kept.push(item);
        }
        let mut files = file_item_list(kept);
        if files.items.is_empty() {
            if binary_count != 0 {
                self.err(b"Only binary files changed.\n")?;
            } else {
                self.err(b"No changes.\n")?;
            }
            return Ok(0);
        }
        let opts = ChooseOptions {
            list: ListOptions { columns: 0, header: Some(header), print: PrintKind::File(print_file) },
            prompt: b"Patch update",
            singleton: false,
            immediate: false,
            command_help: false,
        };
        let count = self.list_and_choose(&mut files, &opts)?;
        if count <= 0 {
            return Ok(0);
        }
        let paths: Vec<Vec<u8>> = files
            .items
            .iter()
            .enumerate()
            .filter(|(index, _)| files.selected.get(*index).copied().unwrap_or(false))
            .map(|(_, item)| item.name.clone())
            .collect();
        let selected = Session::literal_pathspec(&paths);
        let cfg = self.cfg.clone();
        let result = run_add_p_with_config(
            session,
            &cfg,
            &selected,
            self.input,
            self.out,
            self.err,
        )?;
        Ok(if result < 0 { -1 } else { 0 })
    }

    fn run_diff(
        &mut self,
        session: &Session<'_>,
        pathspec: &Pathspec,
        files: &mut PrefixList<FileItem>,
        print_file: &PrintFileData,
        header: &[u8],
    ) -> Result<i32> {
        let (items, _, _) = get_modified_files(session, pathspec, Filter::IndexOnly)?;
        self.fill_files(files, items);
        if files.items.is_empty() {
            self.out(b"\n")?;
            return Ok(0);
        }
        let opts = ChooseOptions {
            list: ListOptions { columns: 0, header: Some(header), print: PrintKind::File(print_file) },
            prompt: b"Review diff",
            singleton: false,
            immediate: true,
            command_help: false,
        };
        let count = self.list_and_choose(files, &opts)?;
        if count > 0 {
            let paths: Vec<Vec<u8>> = files
                .items
                .iter()
                .enumerate()
                .filter(|(index, _)| files.selected.get(*index).copied().unwrap_or(false))
                .map(|(_, item)| item.name.clone())
                .collect();
            let selected = Session::literal_pathspec(&paths);
            let index = session.read_index()?;
            let tree = match session.head_tree()? {
                Some(tree) => tree,
                None => session.empty_tree()?,
            };
            let mut options = session.diff_options();
            options.context = if self.cfg.context >= 0 { self.cfg.context as usize } else { 3 };
            options.interhunkcontext =
                if self.cfg.interhunkcontext >= 0 { self.cfg.interhunkcontext as usize } else { 0 };
            options.pathspec = selected;
            options.finalize(session.odb.hash(), &session.repository.config)?;
            let patch = session.diff_index_cached(&index, &tree, &mut options, true)?;
            self.out(&patch)?;
        }
        self.out(b"\n")?;
        Ok(0)
    }

    fn run_help(&mut self) -> Result<i32> {
        let color = self.cfg.help_color.clone();
        let lines = [
            "status        - show paths with changes",
            "update        - add working tree state to the staged set of changes",
            "revert        - revert staged set of changes back to the HEAD version",
            "patch         - pick hunks and update selectively",
            "diff          - view diff between HEAD and index",
            "add untracked - add contents of untracked files to the staged set of changes",
        ];
        for line in lines {
            let bytes = colored_line(&self.cfg, &color, line.as_bytes());
            self.out(&bytes)?;
        }
        Ok(0)
    }
}

pub(crate) fn run_add_i(
    session: &Session<'_>,
    pathspec: &Pathspec,
    options: super::patch::Options,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    let cfg = Config::load(
        session.environment,
        session.repository,
        options.context,
        options.interhunkcontext,
        options.auto_advance,
    )?;
    let mut app = AddI { session, cfg, input, out, err };
    if session
        .locked_index(true, |index, worktree| {
            let _ = index.refresh(worktree, RefreshOptions::default())?;
            Ok(())
        })
        .is_err()
    {
        app.err(b"warning: could not refresh index\n")?;
    }
    let (color, reset) = if app.cfg.use_color_interactive {
        (app.cfg.prompt_color.clone(), app.cfg.reset_interactive.clone())
    } else {
        (b"[".to_vec(), b"]".to_vec())
    };
    let mut print_file = PrintFileData { color: color.clone(), reset: reset.clone(), only_names: false };
    let command_data = PrintCommandData { color, reset };
    let header = files_header();
    let mut files: PrefixList<FileItem> = file_item_list(Vec::new());
    let mut res = app.run_status(session, pathspec, &mut files, &print_file, &header)?;
    let command_names: [(&[u8], CommandKind); 8] = [
        (b"status", CommandKind::Status),
        (b"update", CommandKind::Update),
        (b"revert", CommandKind::Revert),
        (b"add untracked", CommandKind::AddUntracked),
        (b"patch", CommandKind::Patch),
        (b"diff", CommandKind::Diff),
        (b"quit", CommandKind::Quit),
        (b"help", CommandKind::Help),
    ];
    let mut commands = PrefixList::<CommandItem> {
        items: command_names
            .iter()
            .map(|(name, kind)| ListItem {
                name: name.to_vec(),
                util: CommandItem { prefix_length: 0, kind: *kind },
            })
            .collect(),
        sorted: Vec::new(),
        selected: Vec::new(),
    };
    loop {
        let opts = ChooseOptions {
            list: ListOptions {
                columns: 4,
                header: Some(b"*** Commands ***"),
                print: PrintKind::Command(&command_data),
            },
            prompt: b"What now",
            singleton: true,
            immediate: true,
            command_help: true,
        };
        let choice = app.list_and_choose(&mut commands, &opts)?;
        let kind = if choice < 0 || choice as usize >= commands.items.len() {
            None
        } else {
            Some(commands.items[choice as usize].util.kind)
        };
        if choice == -2 || kind == Some(CommandKind::Quit) {
            app.out(b"Bye.\n")?;
            res = 0;
            break;
        }
        if let Some(kind) = kind {
            res = match kind {
                CommandKind::Status => {
                    app.run_status(session, pathspec, &mut files, &print_file, &header)?
                }
                CommandKind::Update => {
                    app.run_update(session, pathspec, &mut files, &print_file, &header)?
                }
                CommandKind::Revert => {
                    app.run_revert(session, pathspec, &mut files, &print_file, &header)?
                }
                CommandKind::AddUntracked => {
                    app.run_add_untracked(session, pathspec, &mut print_file, &header)?
                }
                CommandKind::Patch => app.run_patch(session, pathspec, &print_file, &header)?,
                CommandKind::Diff => {
                    app.run_diff(session, pathspec, &mut files, &print_file, &header)?
                }
                CommandKind::Help => app.run_help()?,
                CommandKind::Quit => 0,
            };
        }
    }
    Ok(u8::from(res < 0))
}
