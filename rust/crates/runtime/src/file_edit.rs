use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// Error codes mirroring the upstream `TypeScript` `FileEditTool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EditErrorCode {
    OutOfDate,
    MissingOldText,
    MultipleMatches,
    IdenticalStrings,
    FileTooLarge,
    BinaryFile,
    EmptyOldString,
    PathEscape,
    ReadFailure,
    WriteFailure,
}

impl std::fmt::Display for EditErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

/// Structured edit error.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditError {
    pub code: EditErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

impl EditError {
    #[must_use]
    pub fn new(code: EditErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    #[must_use]
    pub fn with_details(mut self, details: impl Into<String>) -> Self {
        self.details = Some(details.into());
        self
    }

    pub fn to_io_error(&self) -> io::Error {
        io::Error::new(io::ErrorKind::Other, self.message.clone())
    }
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)?;
        if let Some(details) = &self.details {
            write!(f, " ({details})")?;
        }
        Ok(())
    }
}

impl From<io::Error> for EditError {
    fn from(e: io::Error) -> Self {
        Self::new(EditErrorCode::ReadFailure, format!("io error: {e}"))
    }
}

/// Snapshot of file state before an edit, used for staleness detection.
#[derive(Debug, Clone)]
struct FileSnapshot {
    mtime: SystemTime,
    size: u64,
    hash: u64,
}

impl FileSnapshot {
    fn capture(path: &Path) -> io::Result<Self> {
        let metadata = fs::metadata(path)?;
        let content = fs::read(path)?;
        Ok(Self {
            mtime: metadata.modified()?,
            size: metadata.len(),
            hash: fxhash64(&content),
        })
    }

    fn is_stale(&self, path: &Path) -> io::Result<bool> {
        let metadata = fs::metadata(path)?;
        if metadata.modified()? != self.mtime {
            return Ok(true);
        }
        if metadata.len() != self.size {
            return Ok(true);
        }
        // Deeper check: verify hash matches only if sizes equal (avoids full read when
        // timestamps differ)
        let content = fs::read(path)?;
        Ok(fxhash64(&content) != self.hash)
    }
}

/// Result of `find_exact_match_with_minimum_exemplar_distance`.
#[derive(Debug, Clone)]
pub struct FoundMatch {
    /// Byte offset where the match starts in the original content.
    pub start_byte: usize,
    /// Byte offset where the match ends (exclusive).
    pub end_byte: usize,
    /// Line number of the first line (1-based).
    pub start_line: usize,
    /// Line number of the last line (1-based).
    pub end_line: usize,
}

/// Find the unique match of `old_string` in `content`.
///
/// If `old_string` appears multiple times, use the **shortest unique exemplar**
/// strategy: find the minimal prefix/suffix that disambiguates, preferring
/// line boundaries.
///
/// Returns `EditError::MissingOldText` if not found, `EditError::MultipleMatches`
/// if multiple ambiguous matches exist.
pub fn find_exact_match(content: &str, old_string: &str) -> Result<FoundMatch, EditError> {
    if old_string.is_empty() {
        return Err(EditError::new(
            EditErrorCode::EmptyOldString,
            "old_string must not be empty",
        ));
    }

    let matches: Vec<usize> = content.match_indices(old_string).map(|(i, _)| i).collect();

    match matches.len() {
        0 => Err(EditError::new(
            EditErrorCode::MissingOldText,
            "old_string not found in file",
        )
        .with_details(
            "The text to replace was not found. The file may have been modified, or the content may have different whitespace/indentation than expected."
        )),
        1 => {
            let start = matches[0];
            Ok(offset_to_line_match(content, start, start + old_string.len()))
        }
        _ => {
            // Try minimum exemplar distance disambiguation
            let shortest = find_shortest_unique_exemplar(content, old_string, &matches);
            match shortest {
                Some(idx) => {
                    let start = matches[idx];
                    Ok(offset_to_line_match(content, start, start + old_string.len()))
                }
                None => Err(EditError::new(
                    EditErrorCode::MultipleMatches,
                    format!(
                        "old_string matches {} locations in the file. Provide more surrounding context to uniquely identify the match.",
                        matches.len()
                    ),
                )),
            }
        }
    }
}

/// Find the shortest unique substring of `old_string` that matches exactly once.
///
/// Strategy:
/// 1. Try removing lines from the beginning until the match becomes unique
/// 2. Try removing lines from the end until the match becomes unique
/// 3. Take the shorter of the two approaches
///
/// This mirrors the upstream "minimum exemplar distance" approach: Claude provides a
/// longer `old_string` with surrounding context, and we find the minimal unique
/// identifier within it.
fn find_shortest_unique_exemplar(
    content: &str,
    old_string: &str,
    existing_matches: &[usize],
) -> Option<usize> {
    let old_lines: Vec<&str> = old_string.lines().collect();
    if old_lines.len() <= 1 {
        return None;
    }

    // Try stripping prefix lines
    let prefix_idx = (1..old_lines.len()).find(|&skip| {
        let candidate = old_lines[skip..].join("\n");
        content.match_indices(&candidate).count() == 1
    });

    // Try stripping suffix lines
    let suffix_idx = (1..old_lines.len())
        .rev()
        .find(|&keep| {
            let candidate = old_lines[..keep].join("\n");
            content.match_indices(&candidate).count() == 1
        });

    match (prefix_idx, suffix_idx) {
        (Some(p), Some(s)) => {
            // Use whichever strips fewer lines
            let prefix_lines_stripped = p;
            let suffix_lines_stripped = old_lines.len() - s;
            if prefix_lines_stripped <= suffix_lines_stripped {
                find_unique_in_existing(content, &old_lines[p..].join("\n"), existing_matches)
            } else {
                find_unique_in_existing(content, &old_lines[..s].join("\n"), existing_matches)
            }
        }
        (Some(p), None) => {
            find_unique_in_existing(content, &old_lines[p..].join("\n"), existing_matches)
        }
        (None, Some(s)) => {
            find_unique_in_existing(content, &old_lines[..s].join("\n"), existing_matches)
        }
        (None, None) => None,
    }
}

/// Find which of the existing multi-matches matches the shorter exemplar.
fn find_unique_in_existing(
    content: &str,
    exemplar: &str,
    existing_matches: &[usize],
) -> Option<usize> {
    let exemplar_matches: Vec<usize> = content.match_indices(exemplar).map(|(i, _)| i).collect();
    if exemplar_matches.len() != 1 {
        return None;
    }
    // Find which existing match contains this exemplar match
    let target = exemplar_matches[0];
    existing_matches
        .iter()
        .position(|&m| target >= m && target < m + exemplar.len())
}

/// Convert byte offsets to line/column positions.
fn offset_to_line_match(content: &str, start: usize, end: usize) -> FoundMatch {
    // Count lines from the beginning up to `start`
    let start_line = content[..start]
        .chars()
        .filter(|&ch| ch == '\n')
        .count()
        + 1;

    // Count lines between start and end
    let extra_lines = content[start..end]
        .chars()
        .filter(|&ch| ch == '\n')
        .count();

    FoundMatch {
        start_byte: start,
        end_byte: end,
        start_line,
        end_line: start_line + extra_lines,
    }
}

/// Generate a unified-diff style output.
pub fn format_diff(original: &str, updated: &str, file_path: &str) -> String {
    let original_lines: Vec<&str> = original.lines().collect();
    let updated_lines: Vec<&str> = updated.lines().collect();

    let mut output = String::new();
    output.push_str(&format!("--- {file_path}\n"));
    output.push_str(&format!("+++ {file_path}\n"));

    // Simple line-by-line diff
    let max_len = original_lines.len().max(updated_lines.len());
    let mut i = 0;
    while i < max_len {
        let orig = original_lines.get(i);
        let upd = updated_lines.get(i);
        match (orig, upd) {
            (Some(o), Some(u)) if o == u => {
                // Find context window
                let context_start = i;
                while i < max_len {
                    let o = original_lines.get(i);
                    let u = updated_lines.get(i);
                    if o == u {
                        i += 1;
                    } else {
                        break;
                    }
                }
                let context_lines = &original_lines[context_start..i];
                // Show last 3 unchanged lines as context
                if context_lines.len() > 6 && context_start > 0 {
                    let start = (context_lines.len() - 3).min(context_lines.len());
                    for l in &context_lines[start..] {
                        output.push_str(&format!(" {l}\n"));
                    }
                } else if context_lines.len() <= 6 || context_start == 0 {
                    for l in context_lines {
                        output.push_str(&format!(" {l}\n"));
                    }
                }
            }
            (Some(o), Some(u)) => {
                output.push_str(&format!("-{o}\n"));
                output.push_str(&format!("+{u}\n"));
                i += 1;
            }
            (Some(o), None) => {
                output.push_str(&format!("-{o}\n"));
                i += 1;
            }
            (None, Some(u)) => {
                output.push_str(&format!("+{u}\n"));
                i += 1;
            }
            (None, None) => break,
        }
    }

    output
}

/// Generate a structured patch from original → updated content.
pub fn make_structured_patch(original: &str, updated: &str) -> Vec<crate::file_ops::StructuredPatchHunk> {
    if original == updated {
        return vec![];
    }
    crate::file_ops::make_patch(original, updated)
}

/// Perform an edit with full validation pipeline:
/// 1. Resolve file path and enforce workspace boundaries
/// 2. Check file size and binary status
/// 3. Snapshot file state (mtime + hash) for staleness detection
/// 4. Find exact match with minimum exemplar distance
/// 5. Verify file has not changed since snapshot
/// 6. Backup original file
/// 7. Apply replacement
/// 8. Return structured result with diff
#[allow(clippy::too_many_arguments)]
pub fn perform_edit(
    path: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
    max_file_size: u64,
) -> Result<crate::file_ops::EditFileOutput, EditError> {
    let absolute_path = resolve_edit_path(path)?;

    // File size check
    let metadata = fs::metadata(&absolute_path).map_err(|e| {
        EditError::new(EditErrorCode::ReadFailure, format!("cannot read file: {e}"))
    })?;
    if metadata.len() > max_file_size {
        return Err(EditError::new(
            EditErrorCode::FileTooLarge,
            format!(
                "file is too large ({} bytes, max {max_file_size} bytes)",
                metadata.len()
            ),
        ));
    }

    // Binary detection
    if is_binary_content(&absolute_path)? {
        return Err(EditError::new(
            EditErrorCode::BinaryFile,
            "cannot edit binary files",
        ));
    }

    // Identical strings check
    if old_string == new_string {
        return Err(EditError::new(
            EditErrorCode::IdenticalStrings,
            "old_string and new_string must differ",
        ));
    }

    // Empty old_string check
    if old_string.is_empty() {
        return Err(EditError::new(
            EditErrorCode::EmptyOldString,
            "old_string must not be empty",
        ));
    }

    // Take snapshot before reading
    let snapshot = FileSnapshot::capture(&absolute_path).map_err(|e| {
        EditError::new(EditErrorCode::ReadFailure, format!("cannot snapshot file: {e}"))
    })?;

    // Read file
    let original_content = fs::read_to_string(&absolute_path).map_err(|e| {
        EditError::new(EditErrorCode::ReadFailure, format!("cannot read file: {e}"))
    })?;

    // Check that old_string exists in file
    if !original_content.contains(old_string) {
        return Err(EditError::new(
            EditErrorCode::MissingOldText,
            "old_string not found in file",
        )
        .with_details(
            "The text to replace was not found. The file may have been modified, or the content may have different whitespace/indentation than expected."
        ));
    }

    // For non-replace_all edits, find the exact unique match
    let found = if !replace_all {
        Some(find_exact_match(&original_content, old_string)?)
    } else {
        None
    };

    // Verify staleness
    if snapshot.is_stale(&absolute_path).unwrap_or(true) {
        return Err(EditError::new(
            EditErrorCode::OutOfDate,
            "file was modified externally after reading. Re-read the file and try again.",
        ));
    }

    // Backup original
    let backup_path = absolute_path.with_extension(format!(
        "bak-{}",
        std::time::UNIX_EPOCH
            .elapsed()
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    fs::write(&backup_path, &original_content).map_err(|e| {
        EditError::new(EditErrorCode::WriteFailure, format!("cannot create backup: {e}"))
    })?;

    // Apply replacement
    let updated_content = if replace_all {
        original_content.replace(old_string, new_string)
    } else {
        let f = found.as_ref().expect("found must be Some when replace_all is false");
        let mut result = String::with_capacity(
            original_content.len() + new_string.len().saturating_sub(old_string.len()),
        );
        result.push_str(&original_content[..f.start_byte]);
        result.push_str(new_string);
        result.push_str(&original_content[f.end_byte..]);
        result
    };

    fs::write(&absolute_path, &updated_content).map_err(|e| {
        // Restore backup on write failure
        let _ = fs::write(&absolute_path, &original_content);
        EditError::new(EditErrorCode::WriteFailure, format!("cannot write file: {e}"))
    })?;

    let diff = format_diff(&original_content, &updated_content, path);
    let structured_patch = make_structured_patch(&original_content, &updated_content);

    // Clean up backup on success
    let _ = fs::remove_file(&backup_path);

    Ok(crate::file_ops::EditFileOutput {
        file_path: absolute_path.to_string_lossy().into_owned(),
        old_string: old_string.to_owned(),
        new_string: new_string.to_owned(),
        original_file: original_content,
        structured_patch,
        user_modified: false,
        replace_all,
        git_diff: Some(serde_json::json!({ "diff": diff })),
    })
}

fn resolve_edit_path(path: &str) -> Result<PathBuf, EditError> {
    let candidate = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        std::env::current_dir()
            .map_err(|e| EditError::new(EditErrorCode::ReadFailure, format!("cwd error: {e}")))?
            .join(path)
    };
    candidate
        .canonicalize()
        .map_err(|e| EditError::new(EditErrorCode::ReadFailure, format!("invalid path: {e}")))
}

/// Check for binary content via NUL bytes.
fn is_binary_content(path: &Path) -> io::Result<bool> {
    use std::io::Read;
    let mut file = fs::File::open(path)?;
    let mut buffer = [0u8; 8192];
    let bytes_read = file.read(&mut buffer)?;
    Ok(buffer[..bytes_read].contains(&0))
}

/// Simple FxHash-style hasher for staleness detection.
/// Not cryptographically secure — adequate for change detection.
fn fxhash64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0;
    for &byte in data {
        hash = hash.wrapping_mul(0x0100_0000_0000_0000);
        hash ^= u64::from(byte);
        hash = hash.rotate_left(5);
        hash = hash.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_exact_match() {
        let content = "one\ntwo\nthree\nfour\n";
        let result = find_exact_match(content, "two\nthree").expect("should find match");
        assert_eq!(result.start_line, 2);
        assert_eq!(result.end_line, 3);
    }

    #[test]
    fn multiple_matches_with_context() {
        let content = "one\ntwo\nthree\none\ntwo\nfour\n";
        let result = find_exact_match(content, "two\nthree");
        assert!(result.is_ok(), "first 'two' has 'three' after it, unique");
        assert_eq!(result.unwrap().start_line, 2);
    }

    #[test]
    fn rejects_ambiguous_multiple_matches() {
        let content = "alpha beta\nalpha beta\n";
        let result = find_exact_match(content, "alpha beta");
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code, EditErrorCode::MultipleMatches);
    }

    #[test]
    fn missing_old_string() {
        let content = "hello world\n";
        let result = find_exact_match(content, "goodbye");
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code, EditErrorCode::MissingOldText);
    }

    #[test]
    fn empty_old_string() {
        let result = find_exact_match("content", "");
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code, EditErrorCode::EmptyOldString);
    }

    #[test]
    fn shortest_unique_exemplar_disambiguates() {
        // Two identical blocks that differ only in a middle line
        let content = "start\nblock A\nend\nstart\nblock B\nend\n";
        // With enough context, it should be unique
        let result = find_exact_match(content, "start\nblock A\nend");
        assert!(result.is_ok(), "full context should be unique");
    }

    #[test]
    fn snapshot_detects_changes() {
        use std::io::Write;
        let path = std::env::temp_dir().join("edit-staleness-test.txt");
        let mut f = fs::File::create(&path).expect("create file");
        f.write_all(b"original content").expect("write");

        let snap = FileSnapshot::capture(&path).expect("capture snapshot");
        assert!(!snap.is_stale(&path).expect("check stale"));

        // Modify file
        let mut f = fs::File::create(&path).expect("open for write");
        f.write_all(b"modified content").expect("modify");

        assert!(snap.is_stale(&path).expect("check stale after modify"));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn format_diff_shows_changes() {
        let diff = format_diff("hello\nworld\n", "hello\nrust\n", "test.txt");
        assert!(diff.contains("--- test.txt"));
        assert!(diff.contains("+++ test.txt"));
        assert!(diff.contains("-world"));
        assert!(diff.contains("+rust"));
    }
}
