use std::fmt::Write as _;

use typst::{
	diag::SourceDiagnostic,
	syntax::{DiagSpanKind, FileId, Source},
};

pub(super) const MAX_USER_ERROR_CHARS: usize = 2000;
const MAX_DIAGNOSTICS: usize = 5;
const MAX_DIAG_CHARS: usize = 380;
const HINT_PREFIX: &str = "\nhint: ";

pub(super) fn format_diagnostics(
	main_id: FileId,
	main_source: Option<&Source>,
	preamble_lines: usize,
	errors: &[SourceDiagnostic],
) -> String {
	let mut out = String::new();
	for diag in errors.iter().take(MAX_DIAGNOSTICS) {
		if !out.is_empty() {
			out.push('\n');
		}
		let mut entry = String::new();
		let mut entry_chars = 0usize;
		if let Some((line, col)) = main_source.and_then(|src| {
			let range = match diag.span.get() {
				DiagSpanKind::Number { id, num, sub_range } if id == main_id => {
					src.range(num, sub_range)?
				}
				DiagSpanKind::Range { id, range } if id == main_id => range,
				_ => return None,
			};
			let (line, col) = src.lines().byte_to_line_column(range.start)?;
			let user_line = line.checked_sub(preamble_lines)?;
			Some((user_line + 1, col + 1))
		}) {
			let _ = write!(&mut entry, "{line}:{col}: ");
			// Prefix is strictly ASCII digits, ':', and ' '.
			entry_chars = entry.len();
		}
		push_bounded(
			&mut entry,
			&mut entry_chars,
			diag.message.as_str(),
			MAX_DIAG_CHARS,
		);
		for hint in &diag.hints {
			if entry_chars + HINT_PREFIX.len() + 1 >= MAX_DIAG_CHARS {
				break;
			}
			entry.push_str(HINT_PREFIX);
			entry_chars += HINT_PREFIX.len();
			push_bounded(
				&mut entry,
				&mut entry_chars,
				hint.v.as_str(),
				MAX_DIAG_CHARS,
			);
		}
		out.push_str(&entry);
	}
	if let Some(omitted) = errors.len().checked_sub(MAX_DIAGNOSTICS).filter(|&n| n > 0) {
		let _ = write!(&mut out, "\n... and {omitted} more error(s)");
	}
	debug_assert!(out.chars().count() <= MAX_USER_ERROR_CHARS);
	out
}

fn push_bounded(buf: &mut String, used_chars: &mut usize, text: &str, max_chars: usize) {
	let remaining = max_chars.saturating_sub(*used_chars);
	if remaining == 0 {
		return;
	}
	let mut iter = text.chars();
	let mut count = 0;
	let mut end_byte = 0;
	while count < remaining {
		let Some(ch) = iter.next() else {
			buf.push_str(text);
			*used_chars += count;
			return;
		};
		count += 1;
		end_byte += ch.len_utf8();
	}
	if iter.next().is_none() {
		buf.push_str(text);
		*used_chars += count;
		return;
	}
	if remaining > 3 {
		let trunc_byte = text
			.char_indices()
			.nth(remaining - 3)
			.map_or(end_byte, |(idx, _)| idx);
		buf.push_str(&text[..trunc_byte]);
		buf.push_str("...");
	} else {
		buf.push_str(&text[..end_byte]);
	}
	*used_chars += remaining;
}

#[cfg(test)]
mod tests {
	use typst::syntax::{RootedPath, Span, VirtualPath, VirtualRoot};

	use super::*;

	#[test]
	fn format_diagnostics_bounds_total_length() {
		let main_id =
			RootedPath::new(VirtualRoot::Project, VirtualPath::new("main.typ").unwrap()).intern();
		let long_msg = "x".repeat(1000);
		let long_hint = "h".repeat(1000);
		let errors: Vec<SourceDiagnostic> = (0..20)
			.map(|_| {
				let mut diag = SourceDiagnostic::error(Span::detached(), long_msg.as_str());
				diag.hint(long_hint.as_str());
				diag
			})
			.collect();
		let formatted = format_diagnostics(main_id, None, 2, &errors);
		assert!(
			formatted.chars().count() <= MAX_USER_ERROR_CHARS,
			"len was {}",
			formatted.chars().count()
		);
		assert!(formatted.contains("15 more error(s)"));
	}
}
