//! The formatting stack: atoms, quoting, alignment and conditionals.

use std::cell::RefCell;
use std::rc::Rc;

use crate::ctype;
use crate::{Error, Result};

use super::atom::{
    AlignPosition, AtomType, CmpStatus, Format, IfSpec, QUOTE_NONE, QUOTE_PERL, QUOTE_PYTHON, QUOTE_SHELL,
    QUOTE_TCL,
};
use super::values;
use super::{AtomValue, RefItem, Workspace};

struct IfState {
    spec: IfSpec,
    then_seen: bool,
    else_seen: bool,
    condition_satisfied: bool,
}

enum FrameEnd {
    None,
    Align { position: AlignPosition, width: u32 },
    If(Rc<RefCell<IfState>>),
}

struct Frame {
    output: Vec<u8>,
    end: FrameEnd,
}

impl Frame {
    fn new(end: FrameEnd) -> Self {
        Self { output: Vec::new(), end }
    }
}

struct State {
    stack: Vec<Frame>,
    quote_style: u32,
}

impl State {
    fn new(quote_style: u32) -> Self {
        Self { stack: vec![Frame::new(FrameEnd::None)], quote_style }
    }
}

fn top(stack: &mut [Frame]) -> &mut Frame {
    let index = stack.len().saturating_sub(1);
    &mut stack[index]
}

fn pop(stack: &mut Vec<Frame>) -> Option<Frame> {
    let frame = stack.pop()?;
    if let Some(parent) = stack.last_mut() {
        parent.output.extend_from_slice(&frame.output);
    }
    Some(frame)
}

fn c_string(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|&byte| byte == 0) {
        Some(at) => &bytes[..at],
        None => bytes,
    }
}

fn quote_formatting(out: &mut Vec<u8>, bytes: &[u8], size: Option<usize>, quote_style: u32) {
    match quote_style {
        QUOTE_NONE => match size {
            Some(size) => out.extend_from_slice(&bytes[..size.min(bytes.len())]),
            None => out.extend_from_slice(bytes),
        },
        QUOTE_SHELL => crate::quote::shell(c_string(bytes), out),
        QUOTE_PERL => {
            let text = match size {
                Some(size) => &bytes[..size.min(bytes.len())],
                None => c_string(bytes),
            };
            out.push(b'\'');
            for &byte in text {
                if byte == b'\'' || byte == b'\\' {
                    out.push(b'\\');
                }
                out.push(byte);
            }
            out.push(b'\'');
        }
        QUOTE_PYTHON => {
            out.push(b'\'');
            for &byte in c_string(bytes) {
                match byte {
                    b'\n' => out.extend_from_slice(b"\\n"),
                    b'\'' | b'\\' => {
                        out.push(b'\\');
                        out.push(byte);
                    }
                    _ => out.push(byte),
                }
            }
            out.push(b'\'');
        }
        QUOTE_TCL => {
            out.push(b'"');
            for &byte in c_string(bytes) {
                match byte {
                    b'[' | b']' | b'{' | b'}' | b'$' | b'\\' | b'"' => {
                        out.push(b'\\');
                        out.push(byte);
                    }
                    b'\x0c' => out.extend_from_slice(b"\\f"),
                    b'\r' => out.extend_from_slice(b"\\r"),
                    b'\n' => out.extend_from_slice(b"\\n"),
                    b'\t' => out.extend_from_slice(b"\\t"),
                    b'\x0b' => out.extend_from_slice(b"\\v"),
                    _ => out.push(byte),
                }
            }
            out.push(b'"');
        }
        _ => match size {
            Some(size) => out.extend_from_slice(&bytes[..size.min(bytes.len())]),
            None => out.extend_from_slice(bytes),
        },
    }
}

fn append_atom(state: &mut State, value: &AtomValue) {
    if state.stack.len() == 1 {
        let quote_style = state.quote_style;
        let frame = top(&mut state.stack);
        quote_formatting(&mut frame.output, &value.bytes, value.size, quote_style);
    } else {
        let frame = top(&mut state.stack);
        match value.size {
            Some(size) => frame.output.extend_from_slice(&value.bytes[..size.min(value.bytes.len())]),
            None => frame.output.extend_from_slice(&value.bytes),
        }
    }
}

fn is_empty(bytes: &[u8]) -> bool {
    bytes.iter().all(|&byte| ctype::is_space(byte))
}

fn then_handler(state: &mut State) -> Result<()> {
    let Some(frame) = state.stack.last() else {
        return Err(Error::fatal("format: %(then) atom used without a %(if) atom"));
    };
    let shared = match &frame.end {
        FrameEnd::If(shared) => Rc::clone(shared),
        _ => return Err(Error::fatal("format: %(then) atom used without a %(if) atom")),
    };
    let satisfied = {
        let mut if_state = shared.borrow_mut();
        if if_state.then_seen {
            return Err(Error::fatal("format: %(then) atom used more than once"));
        }
        if if_state.else_seen {
            return Err(Error::fatal("format: %(then) atom used after %(else)"));
        }
        if_state.then_seen = true;
        let output = &frame.output;
        let satisfied = match if_state.spec.cmp {
            CmpStatus::Equal => {
                let expected = if_state.spec.text.as_deref().unwrap_or_default();
                output.len() == expected.len() && output.as_slice() == expected
            }
            CmpStatus::Unequal => {
                let expected = if_state.spec.text.as_deref().unwrap_or_default();
                output.len() != expected.len() || output.as_slice() != expected
            }
            CmpStatus::None => !output.is_empty() && !is_empty(output),
        };
        if satisfied {
            if_state.condition_satisfied = true;
        }
        satisfied
    };
    let _ = satisfied;
    top(&mut state.stack).output.clear();
    Ok(())
}

fn else_handler(state: &mut State) -> Result<()> {
    let Some(frame) = state.stack.last_mut() else {
        return Err(Error::fatal("format: %(else) atom used without a %(if) atom"));
    };
    let shared = match &frame.end {
        FrameEnd::If(shared) => Rc::clone(shared),
        _ => return Err(Error::fatal("format: %(else) atom used without a %(if) atom")),
    };
    {
        let mut if_state = shared.borrow_mut();
        if !if_state.then_seen {
            return Err(Error::fatal("format: %(else) atom used without a %(then) atom"));
        }
        if if_state.else_seen {
            return Err(Error::fatal("format: %(else) atom used more than once"));
        }
        if_state.else_seen = true;
    }
    state.stack.push(Frame::new(FrameEnd::If(shared)));
    Ok(())
}

fn run_at_end(stack: &mut Vec<Frame>) -> Result<()> {
    let end = match stack.last() {
        Some(frame) => match &frame.end {
            FrameEnd::None => return Ok(()),
            FrameEnd::Align { position, width } => Some((Some(*position), *width)),
            FrameEnd::If(shared) => {
                let if_state = Rc::clone(shared);
                let borrowed = if_state.borrow();
                if !borrowed.then_seen {
                    return Err(Error::fatal("format: %(if) atom used without a %(then) atom"));
                }
                let else_seen = borrowed.else_seen;
                let satisfied = borrowed.condition_satisfied;
                drop(borrowed);
                if else_seen {
                    if satisfied {
                        top(stack).output.clear();
                        if let Some(else_frame) = stack.pop()
                            && let Some(prev) = stack.last_mut()
                        {
                            prev.output.extend_from_slice(&else_frame.output);
                        }
                    } else {
                        let Some(else_frame) = stack.pop() else { return Ok(()) };
                        let Some(prev) = stack.last_mut() else { return Ok(()) };
                        prev.output = else_frame.output;
                    }
                } else if !satisfied {
                    top(stack).output.clear();
                }
                None
            }
        },
        None => None,
    };
    if let Some((Some(position), width)) = end {
        let frame = top(stack);
        let width = width as usize;
        let display = display_width(&frame.output);
        if display < width {
            let padding = width - display;
            let text = std::mem::take(&mut frame.output);
            frame.output = match position {
                AlignPosition::Left => {
                    let mut out = text;
                    out.extend(std::iter::repeat_n(b' ', padding));
                    out
                }
                AlignPosition::Right => {
                    let mut out = vec![b' '; padding];
                    out.extend_from_slice(&text);
                    out
                }
                AlignPosition::Middle => {
                    let left = padding / 2;
                    let mut out = vec![b' '; left];
                    out.extend_from_slice(&text);
                    out.extend(std::iter::repeat_n(b' ', padding - left));
                    out
                }
            };
        }
    }
    Ok(())
}

fn end_handler(state: &mut State) -> Result<()> {
    let Some(current) = state.stack.last() else {
        return Err(Error::fatal("format: %(end) atom used without corresponding atom"));
    };
    if matches!(current.end, FrameEnd::None) {
        return Err(Error::fatal("format: %(end) atom used without corresponding atom"));
    }
    run_at_end(&mut state.stack)?;
    if state.stack.len() == 2 {
        let quote_style = state.quote_style;
        let frame = top(&mut state.stack);
        let mut quoted = Vec::new();
        quote_formatting(&mut quoted, &frame.output, None, quote_style);
        frame.output = quoted;
    }
    pop(&mut state.stack);
    Ok(())
}

fn display_width(bytes: &[u8]) -> usize {
    let mut width = 0usize;
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        let len = if byte < 0x80 {
            1
        } else if byte & 0xE0 == 0xC0 {
            2
        } else if byte & 0xF0 == 0xE0 {
            3
        } else if byte & 0xF8 == 0xF0 {
            4
        } else {
            1
        };
        at += len.min(bytes.len() - at).max(1);
        width += 1;
    }
    width
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn hex2chr(bytes: &[u8]) -> Option<u8> {
    let high = hex_digit(*bytes.first()?)?;
    let low = hex_digit(*bytes.get(1)?)?;
    Some(high << 4 | low)
}

fn append_literal(state: &mut State, bytes: &[u8]) {
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            if bytes.get(at + 1) == Some(&b'%') {
                at += 1;
            } else if let Some(byte) = hex2chr(&bytes[at + 1..]) {
                top(&mut state.stack).output.push(byte);
                at += 3;
                continue;
            }
        }
        top(&mut state.stack).output.push(bytes[at]);
        at += 1;
    }
}

/// Upstream `format_ref_array_item`.
pub fn format_ref_array_item(
    workspace: &Workspace,
    format: &Format,
    item: &mut RefItem,
    out: &mut Vec<u8>,
) -> Result<()> {
    let fmt = format.format.clone().unwrap_or_default();
    let mut state = State::new(format.quote_style);
    let mut cp = 0usize;
    while cp < fmt.len() {
        let Some(sp) = super::atom::find_next(&fmt, cp) else { break };
        let Some(close) = fmt[sp + 2..].iter().position(|&byte| byte == b')') else {
            return Err(Error::fatal("malformed format string"));
        };
        let ep = sp + 2 + close;
        if cp < sp {
            append_literal(&mut state, &fmt[cp..sp]);
        }
        let atom_name = &fmt[sp + 2..ep];
        let Some(atom_index) = format.atoms.iter().position(|atom| atom.name == atom_name) else {
            return Err(Error::Fatal(crate::error::message([
                &"unknown field name: " as _,
                &atom_name as _,
            ])));
        };
        values::ensure_values(workspace, format, item)?;
        let value = item.values.as_ref().map(|values| values[atom_index].clone()).unwrap_or_default();
        let atom = &format.atoms[atom_index];
        match atom.kind {
            AtomType::Align => {
                if let super::atom::Spec::Align { position, width } = atom.spec {
                    state.stack.push(Frame::new(FrameEnd::Align { position, width }));
                }
            }
            AtomType::If => {
                let spec = match &atom.spec {
                    super::atom::Spec::IfThenElse(spec) => spec.clone(),
                    _ => IfSpec { cmp: CmpStatus::None, text: None },
                };
                state.stack.push(Frame::new(FrameEnd::If(Rc::new(RefCell::new(IfState {
                    spec,
                    then_seen: false,
                    else_seen: false,
                    condition_satisfied: false,
                })))));
            }
            AtomType::Then => then_handler(&mut state)?,
            AtomType::Else => else_handler(&mut state)?,
            AtomType::End => end_handler(&mut state)?,
            _ => append_atom(&mut state, &value),
        }
        cp = ep + 1;
    }
    if cp < fmt.len() {
        append_literal(&mut state, &fmt[cp..]);
    }
    if format.need_color_reset_at_eol {
        let value = AtomValue { bytes: b"\x1b[m".to_vec(), size: None, value: 0 };
        append_atom(&mut state, &value);
    }
    if state.stack.len() > 1 {
        return Err(Error::fatal("format: %(end) atom missing"));
    }
    out.extend_from_slice(&state.stack[0].output);
    Ok(())
}
