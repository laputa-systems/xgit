//! Applying configured and requested trailers to the trailer list.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;

use crate::trailer::{
    Conf, IfExists, IfMissing, Place, Settings, Where, error_line, find_separator, last_non_space_char,
    parse_trailer, run_command_capture, token_from_item, token_len_without_separator,
};

use crate::trailer::parse::{ArgItem, TrailerItem};

fn after_or_end(where_: Where) -> bool {
    matches!(where_, Where::End | Where::After)
}

fn token_matches(token: &[u8], candidate: &[u8]) -> bool {
    let a_len = token_len_without_separator(token);
    let b_len = token_len_without_separator(candidate);
    let min = a_len.min(b_len);
    token.len() >= min && candidate.len() >= min && token[..min].eq_ignore_ascii_case(&candidate[..min])
}

fn same_token(item: &TrailerItem, arg: &ArgItem) -> bool {
    let Some(token) = &item.token else { return false };
    token_matches(token, &arg.token)
}

fn same_value(item: &TrailerItem, arg: &ArgItem) -> bool {
    item.value.eq_ignore_ascii_case(&arg.value)
}

fn same_trailer(item: &TrailerItem, arg: &ArgItem) -> bool {
    same_token(item, arg) && same_value(item, arg)
}

fn replace_command_arg(command: &[u8], arg: &[u8]) -> Vec<u8> {
    let Some(at) = command.windows(4).position(|window| window == b"$ARG") else {
        return command.to_vec();
    };
    let mut out = Vec::new();
    out.extend_from_slice(&command[..at]);
    out.extend_from_slice(arg);
    out.extend_from_slice(&command[at + 4..]);
    out
}

fn apply_command(conf: &Conf, arg: &[u8], place: &Place<'_>) -> Vec<u8> {
    let (command, arguments) = if let Some(cmd) = &conf.cmd {
        (cmd.clone(), vec![OsString::from_vec(arg.to_vec())])
    } else if let Some(command) = &conf.command {
        (replace_command_arg(command, arg), Vec::new())
    } else {
        return Vec::new();
    };
    let output = run_command_capture(place, command, arguments);
    crate::ctype::trim(&output).to_vec()
}

fn apply_item_command(input: Option<&TrailerItem>, arg: &mut ArgItem, place: &Place<'_>) {
    if arg.conf.command.is_none() && arg.conf.cmd.is_none() {
        return;
    }
    let value = if !arg.value.is_empty() {
        arg.value.clone()
    } else {
        input.map_or_else(Vec::new, |item| item.value.clone())
    };
    arg.value = apply_command(&arg.conf, &value, place);
}

fn add_arg_at(head: &mut Vec<TrailerItem>, on: usize, arg: ArgItem) {
    let item = TrailerItem { token: Some(arg.token), value: arg.value };
    let at = if after_or_end(arg.conf.where_) { on + 1 } else { on };
    head.insert(at, item);
}

fn check_if_different(head: &[TrailerItem], start: usize, arg: &ArgItem, check_all: bool) -> bool {
    let mut index = start;
    loop {
        if same_trailer(&head[index], arg) {
            return false;
        }
        if !check_all {
            break;
        }
        if after_or_end(arg.conf.where_) {
            if index == 0 {
                break;
            }
            index -= 1;
        } else {
            if index + 1 >= head.len() {
                break;
            }
            index += 1;
        }
    }
    true
}

fn apply_arg_if_exists(head: &mut Vec<TrailerItem>, in_index: usize, on_index: usize, mut arg: ArgItem, place: &Place<'_>) {
    match arg.conf.if_exists {
        IfExists::DoNothing | IfExists::Default => {}
        IfExists::Replace => {
            apply_item_command(head.get(in_index), &mut arg, place);
            let insert_at = if after_or_end(arg.conf.where_) { on_index + 1 } else { on_index };
            let item = TrailerItem { token: Some(arg.token), value: arg.value };
            head.insert(insert_at, item);
            let remove = if insert_at <= in_index { in_index + 1 } else { in_index };
            head.remove(remove);
        }
        IfExists::Add => {
            apply_item_command(head.get(in_index), &mut arg, place);
            add_arg_at(head, on_index, arg);
        }
        IfExists::AddIfDifferent => {
            apply_item_command(head.get(in_index), &mut arg, place);
            if check_if_different(head, in_index, &arg, true) {
                add_arg_at(head, on_index, arg);
            }
        }
        IfExists::AddIfDifferentNeighbor => {
            apply_item_command(head.get(in_index), &mut arg, place);
            if check_if_different(head, on_index, &arg, false) {
                add_arg_at(head, on_index, arg);
            }
        }
    }
}

fn apply_arg_if_missing(head: &mut Vec<TrailerItem>, mut arg: ArgItem, place: &Place<'_>) {
    match arg.conf.if_missing {
        IfMissing::DoNothing | IfMissing::Default => {}
        IfMissing::Add => {
            apply_item_command(None, &mut arg, place);
            let where_ = arg.conf.where_;
            let item = TrailerItem { token: Some(arg.token), value: arg.value };
            if after_or_end(where_) {
                head.push(item);
            } else {
                head.insert(0, item);
            }
        }
    }
}

fn find_same_and_apply_arg(head: &mut Vec<TrailerItem>, arg: ArgItem, place: &Place<'_>) -> Option<ArgItem> {
    if head.is_empty() {
        return Some(arg);
    }
    let backwards = after_or_end(arg.conf.where_);
    let middle = arg.conf.where_.middle();
    let found = if backwards {
        (0..head.len()).rev().find(|&index| same_token(&head[index], &arg))
    } else {
        (0..head.len()).find(|&index| same_token(&head[index], &arg))
    };
    let Some(in_index) = found else { return Some(arg) };
    let on_index = if middle {
        in_index
    } else if backwards {
        head.len() - 1
    } else {
        0
    };
    apply_arg_if_exists(head, in_index, on_index, arg, place);
    None
}

pub(crate) fn process_trailers_lists(head: &mut Vec<TrailerItem>, args: Vec<ArgItem>, _settings: &Settings, place: &Place<'_>) {
    for arg in args {
        if let Some(leftover) = find_same_and_apply_arg(head, arg, place) {
            apply_arg_if_missing(head, leftover, place);
        }
    }
}

pub(crate) fn parse_trailers_from_config(settings: &Settings) -> Vec<ArgItem> {
    let mut args = Vec::new();
    for item in &settings.items {
        if item.command.is_some() {
            args.push(ArgItem {
                token: token_from_item(item, None),
                value: Vec::new(),
                conf: item.clone(),
            });
        }
    }
    args
}

pub(crate) fn parse_trailers_from_command_line_args(settings: &Settings, text: &[u8]) -> Option<ArgItem> {
    let mut separators = b"=".to_vec();
    separators.extend_from_slice(&settings.separators);
    let separator = find_separator(text, &separators);
    if separator == 0 {
        let trimmed = crate::ctype::trim(text);
        error_line(&[b"empty trailer token in trailer '".as_slice(), trimmed, b"'"].concat());
        return None;
    }
    let (token, value, conf) = parse_trailer(settings, text, separator);
    Some(ArgItem { token, value, conf })
}

#[allow(dead_code)]
fn _last_non_space_char_used() {
    let _ = last_non_space_char(b"x");
}
