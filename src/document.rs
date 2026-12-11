use std::{
    any::TypeId,
    collections::BTreeSet,
    fs,
    io::Read as _,
    ops::Range,
    path::{Path, PathBuf},
};

use sha2::{Digest as _, Sha256};

use anyhow::{Context as _, Result, bail};
use egui::{
    Color32, FontId, Stroke, TextBuffer,
    text::{ByteIndex, CharIndex, LayoutJob, LayoutSection, TextFormat},
};
use lsp_types::{Position, PositionEncodingKind, Range as LspRange};
use ropey::Rope;
use streaming_iterator::StreamingIterator as _;
use tree_sitter::{InputEdit, Parser, Point, Query, QueryCursor, Tree};

const EDITOR_FONT_SIZE: f32 = 14.0;

/// One rope mutation recorded against the document state at that point in a
/// sequence. Positions are precomputed for both common LSP encodings because
/// the negotiated encoding is only known to the LSP actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedLspEdit {
    pub start_line: u32,
    pub start_utf16: u32,
    pub start_utf8: u32,
    pub end_line: u32,
    pub end_utf16: u32,
    pub end_utf8: u32,
    pub text: String,
}

impl RecordedLspEdit {
    pub fn new(start: (u32, u32, u32), end: (u32, u32, u32), text: String) -> Self {
        Self {
            start_line: start.0,
            start_utf16: start.1,
            start_utf8: start.2,
            end_line: end.0,
            end_utf16: end.1,
            end_utf8: end.2,
            text,
        }
    }

    pub fn to_lsp_range(&self, encoding: &PositionEncodingKind) -> LspRange {
        let column = |utf16: u32, utf8: u32| {
            if *encoding == PositionEncodingKind::UTF8 {
                utf8
            } else {
                utf16
            }
        };
        LspRange::new(
            Position::new(
                self.start_line,
                column(self.start_utf16, self.start_utf8),
            ),
            Position::new(self.end_line, column(self.end_utf16, self.end_utf8)),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticDecoration {
    pub range: Range<usize>,
    pub color: Color32,
}

/// An egui-compatible text buffer whose source of truth is a Rope.
///
/// egui requires contiguous text for layout, so `rendered` is a display cache.
/// Every edit is applied to both the rope and that cache, and is also recorded
/// as a tree-sitter InputEdit for incremental parsing.
pub struct RopeBuffer {
    rope: Rope,
    rendered: String,
    edits: Vec<InputEdit>,
    lsp_edits: Vec<RecordedLspEdit>,
    revision: u64,
}

impl RopeBuffer {
    pub fn new(text: impl Into<String>) -> Self {
        let rendered = text.into();
        let rope = Rope::from_str(&rendered);
        Self {
            rope,
            rendered,
            edits: Vec::new(),
            lsp_edits: Vec::new(),
            revision: 0,
        }
    }

    pub fn text(&self) -> &str {
        &self.rendered
    }

    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn replace_all(&mut self, text: &str) {
        <Self as TextBuffer>::replace_with(self, text);
    }

    fn take_edits(&mut self) -> Vec<InputEdit> {
        std::mem::take(&mut self.edits)
    }

    pub fn take_lsp_edits(&mut self) -> Vec<RecordedLspEdit> {
        std::mem::take(&mut self.lsp_edits)
    }

    fn lsp_position(rope: &Rope, char_index: usize) -> (u32, u32, u32) {
        let line = rope.char_to_line(char_index);
        let line_start = rope.line_to_char(line);
        let utf16 = rope.char_to_utf16_cu(char_index) - rope.char_to_utf16_cu(line_start);
        let utf8 = rope.char_to_byte(char_index) - rope.line_to_byte(line);
        (
            u32::try_from(line).unwrap_or(u32::MAX),
            u32::try_from(utf16).unwrap_or(u32::MAX),
            u32::try_from(utf8).unwrap_or(u32::MAX),
        )
    }

    fn point_at_char(rope: &Rope, char_index: usize) -> Point {
        let line = rope.char_to_line(char_index);
        let column = rope.char_to_byte(char_index) - rope.line_to_byte(line);
        Point::new(line, column)
    }

    fn record_edit(&mut self, edit: InputEdit) {
        self.edits.push(edit);
        self.revision = self.revision.wrapping_add(1);
    }
}

impl From<&str> for RopeBuffer {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl TextBuffer for RopeBuffer {
    fn is_mutable(&self) -> bool {
        true
    }

    fn as_str(&self) -> &str {
        self.text()
    }

    fn insert_text(&mut self, text: &str, char_index: CharIndex) -> usize {
        let char_index = char_index.0.min(self.rope.len_chars());
        if text.is_empty() {
            return 0;
        }

        let start_byte = self.rope.char_to_byte(char_index);
        let start_position = Self::point_at_char(&self.rope, char_index);
        let lsp_start = Self::lsp_position(&self.rope, char_index);
        self.rope.insert(char_index, text);
        self.rendered.insert_str(start_byte, text);

        let new_end_byte = start_byte + text.len();
        let new_end_char = char_index + text.chars().count();
        let new_end_position = Self::point_at_char(&self.rope, new_end_char);
        self.record_edit(InputEdit {
            start_byte,
            old_end_byte: start_byte,
            new_end_byte,
            start_position,
            old_end_position: start_position,
            new_end_position,
        });
        self.lsp_edits
            .push(RecordedLspEdit::new(lsp_start, lsp_start, text.to_owned()));

        new_end_char - char_index
    }

    fn delete_char_range(&mut self, char_range: Range<CharIndex>) {
        let start = char_range.start.0.min(self.rope.len_chars());
        let end = char_range.end.0.min(self.rope.len_chars());
        if start >= end {
            return;
        }

        let start_byte = self.rope.char_to_byte(start);
        let old_end_byte = self.rope.char_to_byte(end);
        let start_position = Self::point_at_char(&self.rope, start);
        let old_end_position = Self::point_at_char(&self.rope, end);
        let lsp_start = Self::lsp_position(&self.rope, start);
        let lsp_end = Self::lsp_position(&self.rope, end);
        self.rope.remove(start..end);
        self.rendered.replace_range(start_byte..old_end_byte, "");

        self.record_edit(InputEdit {
            start_byte,
            old_end_byte,
            new_end_byte: start_byte,
            start_position,
            old_end_position,
            new_end_position: start_position,
        });
        self.lsp_edits
            .push(RecordedLspEdit::new(lsp_start, lsp_end, String::new()));
    }

    fn replace_with(&mut self, text: &str) {
        let old_end_byte = self.rope.len_bytes();
        let old_end_char = self.rope.len_chars();
        let old_end_position = Self::point_at_char(&self.rope, old_end_char);
        let lsp_end = Self::lsp_position(&self.rope, old_end_char);

        self.rope = Rope::from_str(text);
        self.rendered.clear();
        self.rendered.push_str(text);

        let new_end_position = Self::point_at_char(&self.rope, self.rope.len_chars());
        self.record_edit(InputEdit {
            start_byte: 0,
            old_end_byte,
            new_end_byte: text.len(),
            start_position: Point::new(0, 0),
            old_end_position,
            new_end_position,
        });
        self.lsp_edits.push(RecordedLspEdit::new(
            (0, 0, 0),
            lsp_end,
            text.to_owned(),
        ));
    }

    fn type_id(&self) -> TypeId {
        TypeId::of::<Self>()
    }
}

/// Find the counterpart of the bracket at `cursor_char` (or immediately
/// before it, where cursors usually sit after typing a bracket).
/// Returns char indices of the pair. Naive scan over `(){}[]` — brackets
/// inside strings/comments are not skipped (v1); angle brackets are
/// excluded because they are operators/generic markers in most grammars.
pub fn matching_bracket(text: &str, cursor_char: usize) -> Option<(usize, usize)> {
    fn pair_of(character: char) -> Option<(char, char)> {
        match character {
            '(' => Some(('(', ')')),
            '{' => Some(('{', '}')),
            '[' => Some(('[', ']')),
            ')' => Some(('(', ')')),
            '}' => Some(('{', '}')),
            ']' => Some(('[', ']')),
            _ => None,
        }
    }
    let chars: Vec<char> = text.chars().collect();
    for start in [cursor_char, cursor_char.saturating_sub(1)] {
        let Some(&character) = chars.get(start) else {
            continue;
        };
        let Some((open, close)) = pair_of(character) else {
            continue;
        };
        if character == open {
            let mut depth = 0usize;
            for (index, next) in chars.iter().enumerate().skip(start + 1) {
                if *next == open {
                    depth += 1;
                } else if *next == close {
                    if depth == 0 {
                        return Some((start, index));
                    }
                    depth -= 1;
                }
            }
        } else {
            let mut depth = 0usize;
            for index in (0..start).rev() {
                let previous = chars[index];
                if previous == close {
                    depth += 1;
                } else if previous == open {
                    if depth == 0 {
                        return Some((index, start));
                    }
                    depth -= 1;
                }
            }
        }
    }
    None
}

pub fn parse_has_error(path: &Path, text: &str) -> Option<bool> {
    let grammar = grammar_for_path(path)?;
    let mut parser = Parser::new();
    parser.set_language(&grammar.language).ok()?;
    let tree = parser.parse(text, None)?;
    Some(tree.root_node().has_error())
}

struct SyntaxState {
    parser: Parser,
    tree: Tree,
    query: Query,
}

struct Grammar {
    language: tree_sitter::Language,
    highlights: &'static str,
    name: &'static str,
}

fn grammar_for_path(path: &Path) -> Option<Grammar> {
    let grammar = match path.extension().and_then(|value| value.to_str())? {
        "rs" => Grammar {
            language: tree_sitter_rust::LANGUAGE.into(),
            highlights: tree_sitter_rust::HIGHLIGHTS_QUERY,
            name: "Rust",
        },
        "py" | "pyi" => Grammar {
            language: tree_sitter_python::LANGUAGE.into(),
            highlights: tree_sitter_python::HIGHLIGHTS_QUERY,
            name: "Python",
        },
        "js" | "mjs" | "cjs" | "jsx" => Grammar {
            language: tree_sitter_javascript::LANGUAGE.into(),
            highlights: tree_sitter_javascript::HIGHLIGHT_QUERY,
            name: "JavaScript",
        },
        "ts" => Grammar {
            language: tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            highlights: tree_sitter_typescript::HIGHLIGHTS_QUERY,
            name: "TypeScript",
        },
        "tsx" => Grammar {
            language: tree_sitter_typescript::LANGUAGE_TSX.into(),
            highlights: tree_sitter_typescript::HIGHLIGHTS_QUERY,
            name: "TSX",
        },
        "json" => Grammar {
            language: tree_sitter_json::LANGUAGE.into(),
            highlights: tree_sitter_json::HIGHLIGHTS_QUERY,
            name: "JSON",
        },
        _ => return None,
    };
    Some(grammar)
}

impl SyntaxState {
    fn new(path: &Path, text: &str) -> Result<Option<Self>> {
        let Some(grammar) = grammar_for_path(path) else {
            return Ok(None);
        };

        let mut parser = Parser::new();
        parser
            .set_language(&grammar.language)
            .with_context(|| format!("failed to select the {} tree-sitter grammar", grammar.name))?;
        let tree = parser
            .parse(text, None)
            .context("tree-sitter did not return a syntax tree")?;
        let query = Query::new(&grammar.language, grammar.highlights)
            .with_context(|| format!("failed to compile the {} highlight query", grammar.name))?;
        Ok(Some(Self {
            parser,
            tree,
            query,
        }))
    }

    fn apply_edits(&mut self, text: &str, edits: &[InputEdit]) -> Result<()> {
        for edit in edits {
            self.tree.edit(edit);
        }
        self.tree = self
            .parser
            .parse(text, Some(&self.tree))
            .context("tree-sitter did not return an updated syntax tree")?;
        Ok(())
    }

    fn highlight(&self, text: &str, font_size: f32, dark: bool) -> LayoutJob {
        let mut job = LayoutJob::default();
        let mut spans = Vec::new();
        let mut cursor = QueryCursor::new();
        let mut captures = cursor.captures(&self.query, self.tree.root_node(), text.as_bytes());

        while let Some((query_match, capture_index)) = captures.next() {
            let capture = query_match.captures[*capture_index];
            let name = self.query.capture_names()[capture.index as usize];
            let Some(color) = capture_color(name, dark) else {
                continue;
            };
            let range = capture.node.byte_range();
            if range.start < range.end {
                spans.push((range, color));
            }
        }

        // Prefer the outer capture when grammar queries overlap. All ranges are
        // UTF-8 boundaries supplied by tree-sitter.
        spans.sort_by_key(|(range, _)| (range.start, std::cmp::Reverse(range.end)));
        let mut offset = 0;
        for (range, color) in spans {
            if range.start < offset || range.end > text.len() {
                continue;
            }
            append_text(&mut job, &text[offset..range.start], plain_color(dark), font_size);
            append_text(&mut job, &text[range.clone()], color, font_size);
            offset = range.end;
        }
        append_text(&mut job, &text[offset..], plain_color(dark), font_size);
        job
    }
}

pub struct Document {
    pub path: PathBuf,
    pub buffer: RopeBuffer,
    syntax: Option<SyntaxState>,
    rendered_revision: u64,
    layout: LayoutJob,
    dirty: bool,
    lsp_version: i64,
    diagnostics: Vec<DiagnosticDecoration>,
    diagnostics_revision: u64,
    rendered_diagnostics_revision: u64,
    /// SHA-256 of the file contents as last loaded from / written to disk.
    /// `None` means the document was created without a disk counterpart
    /// (not used by the editor-open path today). Compared at save time so
    /// external changes are never silently overwritten (Forge 0.17).
    disk_hash: Option<String>,
    /// Read-only preview documents (binary / over-limit files, Forge 0.23):
    /// never editable in the UI and never savable, so a preview can never
    /// overwrite the original bytes.
    read_only: bool,
    /// Editor font size in points (Settings, Forge 0.22); layout jobs are
    /// rebuilt with it on change.
    font_size: f32,
    /// Syntax/plain palettes follow the app theme (dark default).
    dark: bool,
}

/// Hex SHA-256 of `text` encoded as UTF-8 — the same bytes `atomic_write`
/// persists, so buffer/disk hashes are directly comparable.
pub fn text_hash(text: &str) -> String {
    hash_bytes(text.as_bytes())
}

pub fn hash_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveFailure {
    Io(String),
    /// The file on disk changed (or was deleted/created) since this buffer
    /// was loaded or last saved. Nothing was written.
    Conflict,
}

impl std::fmt::Display for SaveFailure {
    fn fmt(&self, writer: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SaveFailure::Io(message) => writer.write_str(message),
            SaveFailure::Conflict => {
                writer.write_str("file changed on disk since it was opened")
            }
        }
    }
}

impl std::error::Error for SaveFailure {}

/// Upper bound on disk bytes hashed for a save conflict check. Editor files
/// are capped well below this, so anything larger is a certain mismatch.
const MAX_CONFLICT_CHECK_BYTES: u64 = 4 * 1024 * 1024;

impl Document {
    pub fn new(path: PathBuf, text: String) -> Result<Self> {
        let syntax = SyntaxState::new(&path, &text)?;
        let layout = match &syntax {
            Some(syntax) => syntax.highlight(&text, EDITOR_FONT_SIZE, true),
            None => plain_layout(&text, EDITOR_FONT_SIZE, true),
        };
        let disk_hash = Some(text_hash(&text));
        Ok(Self {
            path,
            buffer: RopeBuffer::new(text),
            syntax,
            rendered_revision: 0,
            layout,
            dirty: false,
            lsp_version: 1,
            diagnostics: Vec::new(),
            diagnostics_revision: 0,
            rendered_diagnostics_revision: 0,
            disk_hash,
            read_only: false,
            font_size: EDITOR_FONT_SIZE,
            dark: true,
        })
    }

    pub fn dirty(&self) -> bool {
        self.dirty
    }

    pub fn lsp_version(&self) -> i64 {
        self.lsp_version
    }

    pub fn bump_lsp_version(&mut self) {
        self.lsp_version = self.lsp_version.saturating_add(1);
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn mark_clean(&mut self) {
        self.dirty = false;
        self.disk_hash = Some(text_hash(self.buffer.text()));
    }

    pub fn disk_hash(&self) -> Option<&str> {
        self.disk_hash.as_deref()
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    pub fn font_size(&self) -> f32 {
        self.font_size
    }

    pub fn dark_mode(&self) -> bool {
        self.dark
    }

    /// Change the editor font size; the next `refresh_syntax` rebuilds the
    /// layout at the new size (forced via the rendered-revision sentinel).
    pub fn set_font_size(&mut self, font_size: f32) {
        if (font_size - self.font_size).abs() > f32::EPSILON {
            self.font_size = font_size;
            self.rendered_revision = u64::MAX;
        }
    }

    /// Switch syntax/plain palettes between dark and light themes.
    pub fn set_dark_mode(&mut self, dark: bool) {
        if dark != self.dark {
            self.dark = dark;
            self.rendered_revision = u64::MAX;
        }
    }

    pub fn take_lsp_edits(&mut self) -> Vec<RecordedLspEdit> {
        self.buffer.take_lsp_edits()
    }

    pub fn layout(&self) -> &LayoutJob {
        &self.layout
    }

    pub fn set_diagnostic_decorations(&mut self, diagnostics: Vec<DiagnosticDecoration>) {
        if self.diagnostics != diagnostics {
            self.diagnostics = diagnostics;
            self.diagnostics_revision = self.diagnostics_revision.wrapping_add(1);
        }
    }

    pub fn refresh_syntax(&mut self) -> Result<()> {
        if self.rendered_revision == self.buffer.revision()
            && self.rendered_diagnostics_revision == self.diagnostics_revision
        {
            return Ok(());
        }

        let edits = self.buffer.take_edits();
        match &mut self.syntax {
            Some(syntax) => syntax.apply_edits(self.buffer.text(), &edits)?,
            None => {}
        }
        let base_layout = match &self.syntax {
            Some(syntax) => syntax.highlight(self.buffer.text(), self.font_size, self.dark),
            None => plain_layout(self.buffer.text(), self.font_size, self.dark),
        };
        self.layout = overlay_diagnostics(base_layout, &self.diagnostics);
        self.rendered_revision = self.buffer.revision();
        self.rendered_diagnostics_revision = self.diagnostics_revision;
        Ok(())
    }

    pub fn replace_all(&mut self, text: &str) {
        self.buffer.replace_all(text);
        self.dirty = true;
        self.bump_lsp_version();
    }

    /// Save using a sibling temporary file and atomic rename where supported.
    /// Unconditional: overwrites whatever is on disk (used after an explicit
    /// conflict "Overwrite" choice and by batch-apply bookkeeping via
    /// `mark_clean`). Interactive saves go through `save_checked` instead.
    pub fn save(&mut self) -> Result<()> {
        if self.read_only {
            bail!("read-only document cannot be saved");
        }
        atomic_write(&self.path, self.buffer.text())?;
        self.dirty = false;
        self.disk_hash = Some(text_hash(self.buffer.text()));
        Ok(())
    }

    /// Save only if the file on disk still matches the hash captured when
    /// this buffer was loaded/last saved. A mismatch (external edit,
    /// deletion, or unexpected creation) is a `SaveFailure::Conflict` and
    /// nothing is written — the caller drives Reload / Save As / Overwrite.
    pub fn save_checked(&mut self) -> Result<(), SaveFailure> {
        if self.read_only {
            return Err(SaveFailure::Io(
                "read-only document (binary or large-file preview) cannot be saved".to_owned(),
            ));
        }
        let disk = self.current_disk_hash()?;
        let unchanged = match (&self.disk_hash, &disk) {
            (Some(base), Some(current)) => base == current,
            (None, None) => true,
            _ => false,
        };
        if !unchanged {
            return Err(SaveFailure::Conflict);
        }
        self.save().map_err(|error| SaveFailure::Io(error.to_string()))
    }

    fn current_disk_hash(&self) -> Result<Option<String>, SaveFailure> {
        let mut file = match fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(SaveFailure::Io(format!(
                    "cannot inspect {}: {error}",
                    self.path.display()
                )))
            }
        };
        let mut bytes = Vec::new();
        file.by_ref()
            .take(MAX_CONFLICT_CHECK_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| {
                SaveFailure::Io(format!("cannot read {}: {error}", self.path.display()))
            })?;
        if bytes.len() as u64 > MAX_CONFLICT_CHECK_BYTES {
            // Far beyond the editor's own size cap: certainly not the base.
            return Ok(Some(String::new()));
        }
        Ok(Some(hash_bytes(&bytes)))
    }

    /// Discard buffer edits and reload from disk, rebasing the disk hash.
    pub fn reload_from_disk(&mut self) -> Result<()> {
        let bytes = fs::read(&self.path)
            .with_context(|| format!("cannot read {}", self.path.display()))?;
        let text = String::from_utf8(bytes)
            .with_context(|| format!("{} is not valid UTF-8 text", self.path.display()))?;
        self.replace_all(&text);
        self.dirty = false;
        self.disk_hash = Some(text_hash(&text));
        Ok(())
    }

    /// Write the buffer to a *different* path (Save As) and adopt it. The
    /// caller is responsible for LSP close/open bookkeeping for old/new.
    pub fn save_to(&mut self, path: &Path) -> Result<()> {
        atomic_write(path, self.buffer.text())?;
        self.path = path.to_path_buf();
        self.dirty = false;
        self.disk_hash = Some(text_hash(self.buffer.text()));
        Ok(())
    }
}

pub fn atomic_write(path: &Path, text: &str) -> Result<()> {
    let parent = path
        .parent()
        .context("cannot save a file without a parent directory")?;
    if !parent.is_dir() {
        bail!("parent directory does not exist: {}", parent.display());
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("invalid destination file name")?;
    let temporary = path.with_file_name(format!(
        ".{file_name}.forge-{}.tmp",
        std::process::id()
    ));

    fs::write(&temporary, text)
        .with_context(|| format!("failed to write {}", temporary.display()))?;
    if let Ok(metadata) = fs::metadata(path) {
        fs::set_permissions(&temporary, metadata.permissions()).with_context(|| {
            format!("failed to preserve permissions for {}", path.display())
        })?;
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("failed to replace {}", path.display()));
    }
    Ok(())
}

fn overlay_diagnostics(mut job: LayoutJob, diagnostics: &[DiagnosticDecoration]) -> LayoutJob {
    if diagnostics.is_empty() || job.text.is_empty() {
        return job;
    }
    let mut boundaries = BTreeSet::new();
    boundaries.insert(0);
    boundaries.insert(job.text.len());
    for section in &job.sections {
        boundaries.insert(section.byte_range.start.0);
        boundaries.insert(section.byte_range.end.0);
    }
    for diagnostic in diagnostics {
        boundaries.insert(diagnostic.range.start.min(job.text.len()));
        boundaries.insert(diagnostic.range.end.min(job.text.len()));
    }
    let boundaries: Vec<_> = boundaries.into_iter().collect();
    let mut sections = Vec::with_capacity(boundaries.len());
    for window in boundaries.windows(2) {
        let start = window[0];
        let end = window[1];
        if start >= end {
            continue;
        }
        let Some(section) = job
            .sections
            .iter()
            .find(|section| start >= section.byte_range.start.0 && start < section.byte_range.end.0)
        else {
            continue;
        };
        let mut format = section.format.clone();
        if let Some(diagnostic) = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.range.start <= start && start < diagnostic.range.end)
            .min_by_key(|diagnostic| diagnostic.range.end - diagnostic.range.start)
        {
            format.background = diagnostic.color.gamma_multiply(0.35);
            format.underline = Stroke::new(1.25, diagnostic.color);
        }
        let is_first = start == section.byte_range.start.0;
        sections.push(LayoutSection {
            leading_space: if is_first { section.leading_space } else { 0.0 },
            wrap_indent: if is_first { section.wrap_indent } else { 0.0 },
            byte_range: ByteIndex(start)..ByteIndex(end),
            format,
        });
    }
    if !sections.is_empty() {
        job.sections = sections;
    }
    job
}

fn append_text(job: &mut LayoutJob, text: &str, color: Color32, font_size: f32) {
    if text.is_empty() {
        return;
    }
    job.append(
        text,
        0.0,
        TextFormat {
            font_id: FontId::monospace(font_size),
            color,
            ..Default::default()
        },
    );
}

fn plain_layout(text: &str, font_size: f32, dark: bool) -> LayoutJob {
    let mut job = LayoutJob::default();
    append_text(&mut job, text, plain_color(dark), font_size);
    job
}

fn plain_color(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(210, 214, 224)
    } else {
        Color32::from_rgb(32, 36, 48)
    }
}

fn capture_color(name: &str, dark: bool) -> Option<Color32> {
    let color = match name {
        name if name.starts_with("keyword") => {
            if dark { Color32::from_rgb(198, 120, 221) } else { Color32::from_rgb(122, 31, 160) }
        }
        name if name.starts_with("function") || name == "macro" => {
            if dark { Color32::from_rgb(97, 175, 239) } else { Color32::from_rgb(18, 92, 180) }
        }
        name if name.starts_with("type") || name == "namespace" => {
            if dark { Color32::from_rgb(229, 192, 123) } else { Color32::from_rgb(146, 96, 0) }
        }
        name if name.starts_with("string") || name == "char" => {
            if dark { Color32::from_rgb(152, 195, 121) } else { Color32::from_rgb(26, 110, 30) }
        }
        name if name.starts_with("comment") => {
            if dark { Color32::from_rgb(111, 125, 140) } else { Color32::from_rgb(105, 115, 130) }
        }
        name if name.starts_with("constant") || name == "number" || name == "boolean" => {
            if dark { Color32::from_rgb(209, 154, 102) } else { Color32::from_rgb(166, 82, 0) }
        }
        name if name.starts_with("attribute") => {
            if dark { Color32::from_rgb(86, 182, 194) } else { Color32::from_rgb(0, 110, 130) }
        }
        name if name.starts_with("property") || name == "variable.parameter" => {
            if dark { Color32::from_rgb(224, 108, 117) } else { Color32::from_rgb(170, 30, 60) }
        }
        name if name.starts_with("operator") || name.starts_with("punctuation") => {
            if dark { Color32::from_rgb(171, 178, 191) } else { Color32::from_rgb(70, 80, 100) }
        }
        _ => return None,
    };
    Some(color)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rope_buffer_handles_unicode_insert_delete_and_replace() {
        let mut buffer = RopeBuffer::new("let emoji = \"🦀\";\n");
        let inserted_at = buffer.text().chars().count();
        assert_eq!(buffer.insert_text("// ok\n", CharIndex(inserted_at)), 6);
        assert_eq!(buffer.rope.to_string(), buffer.rendered);

        buffer.delete_char_range(CharIndex(0)..CharIndex(4));
        assert_eq!(buffer.rope.to_string(), buffer.rendered);
        assert!(!buffer.text().starts_with("let "));

        buffer.replace_all("fn main() { println!(\"🦀\"); }\n");
        assert_eq!(buffer.rope.to_string(), buffer.rendered);
        assert_eq!(buffer.edits.len(), 3);
    }

    #[test]
    fn recorded_lsp_edits_replay_sequentially_with_unicode_positions() {
        let mut buffer = RopeBuffer::new("let x = \"🦀\";\n");
        let insert_at = buffer.text().chars().position(|c| c == '🦀').unwrap() + 1;
        buffer.insert_text("y", CharIndex(insert_at));
        buffer.delete_char_range(CharIndex(4)..CharIndex(5));
        let edits = buffer.take_lsp_edits();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0].text, "y");
        assert_eq!(edits[0].to_lsp_range(&PositionEncodingKind::UTF16).start.character, 11);
        assert_eq!(edits[0].to_lsp_range(&PositionEncodingKind::UTF8).start.character, 13);
        assert!(edits[1].text.is_empty());
        assert!(buffer.take_lsp_edits().is_empty());

        // Replaying the recorded ranges against the initial snapshot yields
        // the live buffer.
        let mut replay = Rope::from_str("let x = \"🦀\";\n");
        for edit in &edits {
            let range = edit.to_lsp_range(&PositionEncodingKind::UTF16);
            let start = crate::text_position::position_to_char(
                &replay,
                range.start,
                &PositionEncodingKind::UTF16,
            );
            let end = crate::text_position::position_to_char(
                &replay,
                range.end,
                &PositionEncodingKind::UTF16,
            );
            replay.remove(start..end);
            replay.insert(start, &edit.text);
        }
        assert_eq!(replay.to_string(), buffer.text());
    }

    #[test]
    fn rust_document_reparses_incrementally() {
        let path = PathBuf::from("example.rs");
        let mut document = Document::new(path, "fn main() {}\n".to_owned()).unwrap();
        assert!(document.syntax.is_some());

        let char_index = document.buffer.text().find("{}").unwrap() + 1;
        document
            .buffer
            .insert_text("println!(\"hi\");", CharIndex(char_index));
        document.refresh_syntax().unwrap();

        assert!(document.buffer.text().contains("println!"));
        assert!(!document.layout.text.is_empty());
        assert!(!document.syntax.as_ref().unwrap().tree.root_node().has_error());
    }

    #[test]
    fn diagnostic_decorations_split_layout_without_changing_text() {
        let mut document = Document::new(PathBuf::from("example.rs"), "fn main() {}\n".to_owned()).unwrap();
        document.set_diagnostic_decorations(vec![DiagnosticDecoration {
            range: 3..7,
            color: Color32::from_rgb(240, 130, 140),
        }]);
        document.refresh_syntax().unwrap();
        assert_eq!(document.layout.text, "fn main() {}\n");
        assert!(document
            .layout
            .sections
            .iter()
            .any(|section| section.byte_range.start.0 >= 3
                && section.byte_range.end.0 <= 7
                && section.format.underline.width > 0.0));
        document.layout.debug_sanity_check();
    }

    #[test]
    fn additional_grammars_parse_and_reparse_incrementally() {
        let cases = [
            ("main.py", "def answer():\n    return 42\n"),
            ("main.js", "function answer() { return 42; }\n"),
            ("main.ts", "function answer(): number { return 42; }\n"),
            ("main.tsx", "export const View = () => <div>{42}</div>;\n"),
            ("data.json", "{\"answer\": 42}\n"),
        ];
        for (name, source) in cases {
            let mut document = Document::new(PathBuf::from(name), source.to_owned()).unwrap();
            assert!(document.syntax.is_some(), "missing grammar for {name}");
            assert!(!document.syntax.as_ref().unwrap().tree.root_node().has_error(), "parse error in {name}");
            let char_index = document.buffer.text().chars().count();
            document.buffer.insert_text("\n", CharIndex(char_index));
            document.refresh_syntax().unwrap();
            assert!(!document.syntax.as_ref().unwrap().tree.root_node().has_error(), "reparse error in {name}");
        }
    }

    #[test]
    fn plain_files_still_use_the_rope_editor() {
        let mut document = Document::new(PathBuf::from("notes.txt"), "hello".to_owned()).unwrap();
        assert!(document.syntax.is_none());
        document.replace_all("hello, forge");
        document.refresh_syntax().unwrap();
        assert_eq!(document.layout.text, "hello, forge");
    }

    fn disk_document(directory: &Path, name: &str, text: &str) -> (PathBuf, Document) {
        let path = directory.join(name);
        fs::write(&path, text).unwrap();
        let document = Document::new(path.clone(), text.to_owned()).unwrap();
        (path, document)
    }

    #[test]
    fn checked_save_succeeds_when_disk_is_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let (path, mut document) = disk_document(directory.path(), "a.txt", "one\n");
        document.replace_all("one\ntwo\n");
        document.save_checked().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        assert!(!document.dirty());
        // A second edit saves cleanly against the rebased hash.
        document.replace_all("one\ntwo\nthree\n");
        document.save_checked().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\nthree\n");
    }

    #[test]
    fn checked_save_rejects_external_change_without_overwriting() {
        let directory = tempfile::tempdir().unwrap();
        let (path, mut document) = disk_document(directory.path(), "a.txt", "one\n");
        fs::write(&path, "external edit\n").unwrap();
        document.replace_all("buffer edit\n");
        assert_eq!(document.save_checked(), Err(SaveFailure::Conflict));
        // Disk content and dirty flag both preserved.
        assert_eq!(fs::read_to_string(&path).unwrap(), "external edit\n");
        assert!(document.dirty());

        // Explicit overwrite after the conflict rebases the hash.
        document.save().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "buffer edit\n");
        document.replace_all("next\n");
        document.save_checked().unwrap();
    }

    #[test]
    fn checked_save_detects_external_deletion() {
        let directory = tempfile::tempdir().unwrap();
        let (path, mut document) = disk_document(directory.path(), "a.txt", "one\n");
        fs::remove_file(&path).unwrap();
        document.replace_all("buffer\n");
        assert_eq!(document.save_checked(), Err(SaveFailure::Conflict));
        assert!(!path.exists());
    }

    #[test]
    fn reload_from_disk_discards_buffer_and_rebases() {
        let directory = tempfile::tempdir().unwrap();
        let (path, mut document) = disk_document(directory.path(), "a.txt", "one\n");
        fs::write(&path, "from disk\n").unwrap();
        document.replace_all("unsaved\n");
        document.reload_from_disk().unwrap();
        assert_eq!(document.buffer.text(), "from disk\n");
        assert!(!document.dirty());
        document.replace_all("after reload\n");
        document.save_checked().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "after reload\n");
    }

    #[test]
    fn save_to_adopts_new_path_and_rebases_hash() {
        let directory = tempfile::tempdir().unwrap();
        let (path, mut document) = disk_document(directory.path(), "a.txt", "one\n");
        let copy = directory.path().join("a-copy.txt");
        document.replace_all("copy\n");
        document.save_to(&copy).unwrap();
        assert_eq!(document.path, copy);
        assert_eq!(fs::read_to_string(&copy).unwrap(), "copy\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\n");
        document.replace_all("copy v2\n");
        document.save_checked().unwrap();
    }

    #[test]
    fn matching_bracket_finds_pairs_at_and_before_cursor() {
        assert_eq!(matching_bracket("(a)", 0), Some((0, 2)));
        assert_eq!(matching_bracket("(a)", 3), Some((0, 2))); // cursor after ')'
        assert_eq!(matching_bracket("(a)", 2), Some((0, 2))); // cursor on ')'
        assert_eq!(matching_bracket("{a[b]c}", 2), Some((2, 4)));
        assert_eq!(matching_bracket("{a[b]c}", 0), Some((0, 6)));
        assert_eq!(matching_bracket("fn f(x) { y }", 8), Some((8, 12)));
        // Cursor in plain text away from any bracket.
        assert_eq!(matching_bracket("hello", 2), None);
        assert_eq!(matching_bracket("(ab)", 2), None);
        // Unmatched brackets and empty text.
        assert_eq!(matching_bracket("(a", 0), None);
        assert_eq!(matching_bracket("a)", 2), None);
        assert_eq!(matching_bracket("", 0), None);
    }

    #[test]
    fn read_only_documents_refuse_saves() {
        let directory = tempfile::tempdir().unwrap();
        let (path, mut document) = disk_document(directory.path(), "bin.dat", "preview");
        document.set_read_only(true);
        document.replace_all("tampered");
        assert!(document.save().is_err());
        assert_eq!(
            document.save_checked(),
            Err(SaveFailure::Io(
                "read-only document (binary or large-file preview) cannot be saved".to_owned()
            ))
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "preview");
    }

    #[test]
    fn font_size_and_dark_mode_relayout_with_new_styling() {
        let mut document =
            Document::new(PathBuf::from("notes.txt"), "hello".to_owned()).unwrap();
        document.set_font_size(20.0);
        document.refresh_syntax().unwrap();
        let section = &document.layout.sections[0];
        assert!(
            (section.format.font_id.size - 20.0).abs() < f32::EPSILON,
            "expected 20pt, got {:?}",
            section.format.font_id
        );
        assert_eq!(section.format.color, plain_color(true));

        document.set_dark_mode(false);
        document.refresh_syntax().unwrap();
        let section = &document.layout.sections[0];
        assert_eq!(section.format.color, plain_color(false));
        assert!(document.font_size() == 20.0 && !document.dark_mode());
    }

    #[test]
    fn mark_clean_rebases_disk_hash_for_batch_applied_text() {
        let directory = tempfile::tempdir().unwrap();
        let (path, mut document) = disk_document(directory.path(), "a.txt", "one\n");
        // Simulate batch apply: disk written externally, buffer replaced.
        fs::write(&path, "batched\n").unwrap();
        document.replace_all("batched\n");
        document.mark_clean();
        assert_eq!(document.disk_hash(), Some(text_hash("batched\n").as_str()));
        document.replace_all("after batch\n");
        document.save_checked().unwrap();
    }
}
