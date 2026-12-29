//! Commit preparation, message cleanup and templates.
//!
//! Ported from upstream `builtin/commit.c`, `sequencer.c` and `commit.c`.

mod author;
mod message;
mod notes;
mod sign;
mod summary;
mod template;

pub use author::{
    AuthorInfo, committer_ident_sufficiently_given, committer_name, determine_author_info,
    find_commit_header, ident_cmp, implicit_ident_advice, parse_force_date, show_ident_date,
};
pub use message::{
    CleanupMode, adjust_comment_line_char, append_cut_line, body, cleanup_message, cleanup_mode, commit_subject_length,
    complete_line, first_subject_line, format_subject, ignored_log_message_bytes, locate_end,
    message_is_empty, skip_blank_lines, template_untouched, CUT_LINE, SIGN_OFF_HEADER,
};
pub use notes::copy_notes_rewrite;
pub use sign::sign_commit;
pub use summary::{SummaryFlags, print_commit_summary};
pub use template::{
    TemplateContext, append_commit_template, config_commit_verbose, set_status_reference,
};
