//! Incremental block boundaries for long assistant messages.

const MAX_BLOCK_LINES: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Fence {
    marker: u8,
    width: usize,
    opener: String,
}

/// One contiguous source range. Synthetic fences only affect rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MarkdownBlock {
    pub(crate) start: usize,
    pub(crate) key: u64,
    pub(crate) source: String,
    prefix: Option<String>,
    close: Option<String>,
}

impl MarkdownBlock {
    pub(crate) fn prefix_len(&self) -> usize {
        self.prefix.as_ref().map_or(0, String::len)
    }

    pub(crate) fn render_source(&self) -> String {
        let mut result = String::new();
        if let Some(prefix) = &self.prefix {
            result.push_str(prefix);
        }
        result.push_str(&self.source);
        if let Some(close) = &self.close {
            result.push_str(close);
        }
        result
    }
}

/// Blocks retain a stable key separate from their byte offset in the message.
#[derive(Debug, Clone)]
pub(crate) struct MarkdownBlocks {
    frozen: Vec<MarkdownBlock>,
    active: String,
    current_line: String,
    offset: usize,
    lines: usize,
    fence: Option<Fence>,
    prefix: Option<String>,
    list: bool,
    list_blank: bool,
    active_key: u64,
    next_key: u64,
}

impl Default for MarkdownBlocks {
    fn default() -> Self {
        Self {
            frozen: Vec::new(),
            active: String::new(),
            current_line: String::new(),
            offset: 0,
            lines: 0,
            fence: None,
            prefix: None,
            list: false,
            list_blank: false,
            active_key: 0,
            next_key: 1,
        }
    }
}

impl MarkdownBlocks {
    pub(crate) fn append(&mut self, text: &str) {
        for part in text.split_inclusive('\n') {
            self.active.push_str(part);
            self.current_line.push_str(part);
            if part.ends_with('\n') {
                self.finish_line();
            }
        }
    }

    fn finish_line(&mut self) {
        if self.list_blank && !self.current_line.trim().is_empty() && !list_continuation(&self.current_line) {
            let next_line = self.active.split_off(self.active.len() - self.current_line.len());
            self.freeze();
            self.active = next_line;
        }
        let line = self.current_line.trim_end_matches(['\r', '\n']);
        let mut closed_fence = false;
        if let Some(fence) = &self.fence {
            if fence_close(line, fence) {
                self.fence = None;
                closed_fence = true;
            }
        } else if let Some(fence) = fence_open(line) {
            self.fence = Some(fence);
        } else if self.lines == 0 && list_marker(line) {
            self.list = true;
        }
        let blank = line.trim().is_empty();
        self.list_blank = self.list && blank;
        self.current_line.clear();
        self.lines += 1;
        if closed_fence || (blank && self.fence.is_none() && !self.list) || self.lines >= MAX_BLOCK_LINES {
            self.freeze();
        }
    }

    fn freeze(&mut self) {
        if self.active.is_empty() {
            return;
        }
        let close = self.fence.as_ref().map(|fence| {
            let separator = if self.active.ends_with('\n') { "" } else { "\n" };
            format!(
                "{separator}{}\n",
                char::from(fence.marker).to_string().repeat(fence.width)
            )
        });
        let source = std::mem::take(&mut self.active);
        let block = MarkdownBlock {
            start: self.offset,
            key: self.active_key,
            source,
            prefix: self.prefix.take(),
            close,
        };
        self.offset += block.source.len();
        self.frozen.push(block);
        self.active_key = self.next_key;
        self.next_key += 1;
        self.prefix = self.fence.as_ref().map(|fence| fence.opener.clone());
        self.lines = 0;
        self.list = false;
        self.list_blank = false;
    }

    pub(crate) fn frozen(&self) -> &[MarkdownBlock] {
        &self.frozen
    }

    pub(crate) fn source(&self) -> String {
        let mut source = String::new();
        for block in &self.frozen {
            source.push_str(&block.source);
        }
        source.push_str(&self.active);
        source
    }

    pub(crate) fn active(&self) -> MarkdownBlock {
        MarkdownBlock {
            start: self.offset,
            key: self.active_key,
            source: self.active.clone(),
            prefix: self.prefix.clone(),
            close: None,
        }
    }

    pub(crate) fn finish(&mut self) {
        self.freeze();
    }

    /// Reparse earlier source while retaining a key for every previously loaded block.
    pub(crate) fn prepend_preserving(prefix: &str, old: &Self) -> Option<Self> {
        if prefix.is_empty() {
            return Some(old.clone());
        }
        let mut rebuilt = Self {
            active_key: old.next_key,
            next_key: old.next_key.checked_add(1)?,
            ..Self::default()
        };
        rebuilt.append(prefix);
        for (index, block) in old.frozen.iter().enumerate() {
            let start = rebuilt.offset + rebuilt.active.len();
            rebuilt.append(&block.source);
            rebuilt.preserve_key_at(start, block.key)?;
            if !rebuilt.current_line.is_empty() && index + 1 < old.frozen.len() {
                return None;
            }
            rebuilt.freeze();
        }
        if old.active.is_empty() {
            rebuilt.active_key = old.active_key;
        } else {
            let start = rebuilt.offset + rebuilt.active.len();
            rebuilt.append(&old.active);
            rebuilt.preserve_key_at(start, old.active_key)?;
        }
        Some(rebuilt)
    }

    fn preserve_key_at(&mut self, offset: usize, key: u64) -> Option<()> {
        if let Some(block) = self
            .frozen
            .iter_mut()
            .find(|block| block.start <= offset && offset < block.start + block.source.len())
        {
            block.key = key;
            Some(())
        } else if self.offset <= offset && offset < self.offset + self.active.len() {
            self.active_key = key;
            Some(())
        } else {
            None
        }
    }
}

fn list_marker(line: &str) -> bool {
    let line = line.trim_start_matches(' ');
    let bytes = line.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'-' | b'+' | b'*') && bytes[1].is_ascii_whitespace() {
        return true;
    }
    let digits = bytes.iter().take_while(|byte| byte.is_ascii_digit()).count();
    digits > 0
        && digits <= 9
        && bytes.get(digits).is_some_and(|byte| matches!(byte, b'.' | b')'))
        && bytes.get(digits + 1).is_some_and(u8::is_ascii_whitespace)
}

fn list_continuation(line: &str) -> bool {
    list_marker(line) || line.starts_with("  ") || line.starts_with('\t')
}

fn fence_open(line: &str) -> Option<Fence> {
    let original = line;
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let line = trimmed;
    let marker = *line.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let width = line.bytes().take_while(|byte| *byte == marker).count();
    if width < 3 || (marker == b'`' && line[width..].contains('`')) {
        return None;
    }
    Some(Fence {
        marker,
        width,
        opener: format!("{original}\n"),
    })
}

fn fence_close(line: &str, fence: &Fence) -> bool {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return false;
    }
    let line = trimmed;
    let width = line.bytes().take_while(|byte| *byte == fence.marker).count();
    width >= fence.width && line[width..].trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_long_stream_and_preserves_original() {
        let mut blocks = MarkdownBlocks::default();
        let mut source = String::new();
        for index in 0..2_000 {
            let line = format!("行 {index}\n");
            source.push_str(&line);
            blocks.append(&line);
            assert!(blocks.active().source.lines().count() < MAX_BLOCK_LINES);
        }
        let reconstructed =
            blocks.frozen().iter().map(|b| b.source.as_str()).collect::<String>() + &blocks.active().source;
        assert_eq!(reconstructed, source);
        assert_eq!(blocks.frozen().len(), 2_000 / MAX_BLOCK_LINES);
    }

    #[test]
    fn continued_fence_keeps_language_and_source() {
        let mut blocks = MarkdownBlocks::default();
        let source = format!("```rust\n{}```\n", "let x = 1;\n".repeat(2_000));
        for chunk in source.as_bytes().chunks(7) {
            blocks.append(std::str::from_utf8(chunk).unwrap());
        }
        blocks.finish();
        assert!(blocks.frozen().len() >= 3);
        assert!(blocks.frozen()[1].render_source().starts_with("```rust\n"));
        assert_eq!(
            blocks.frozen().iter().map(|b| b.source.as_str()).collect::<String>(),
            source
        );
    }

    #[test]
    fn offsets_do_not_depend_on_event_boundaries() {
        let source = format!("first paragraph\n\n{}", "long line\n".repeat(1_100));
        let mut whole = MarkdownBlocks::default();
        whole.append(&source);
        let mut pieces = MarkdownBlocks::default();
        for line in source.split_inclusive('\n') {
            pieces.append(line);
        }
        assert_eq!(whole.frozen(), pieces.frozen());
        assert_eq!(whole.active(), pieces.active());
    }

    #[test]
    fn list_with_blank_line_stays_together() {
        let mut blocks = MarkdownBlocks::default();
        blocks.append("- first\n\n- second\n\nnext paragraph\n");
        assert_eq!(blocks.frozen().len(), 1);
        assert_eq!(blocks.frozen()[0].source, "- first\n\n- second\n\n");
        assert_eq!(blocks.active().source, "next paragraph\n");
    }

    #[test]
    fn complex_history_prefix_keeps_old_block_keys() {
        let mut old = MarkdownBlocks::default();
        old.append(&"line\n".repeat(1_200));
        let old_keys: Vec<_> = old
            .frozen()
            .iter()
            .map(|block| block.key)
            .chain(std::iter::once(old.active().key))
            .collect();
        let prefix = "earlier\n\n```rust\nlet value = 1;\n";
        let rebuilt = MarkdownBlocks::prepend_preserving(prefix, &old).unwrap();
        let keys: Vec<_> = rebuilt
            .frozen()
            .iter()
            .map(|block| block.key)
            .chain(std::iter::once(rebuilt.active().key))
            .collect();
        let mut position = 0;
        for key in keys {
            if old_keys.get(position) == Some(&key) {
                position += 1;
            }
        }
        assert_eq!(position, old_keys.len());
        assert_eq!(rebuilt.source(), format!("{prefix}{}", old.source()));
    }
}
