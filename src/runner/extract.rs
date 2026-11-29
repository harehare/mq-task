//! Splitting a parsed Markdown document into headed sections and their code
//! blocks.

use mq_markdown::{Markdown, Node};

use crate::error::{Error, Result};

/// A fenced code block as written in the document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RawBlock {
    pub lang: String,
    /// The rest of the info string after the language.
    pub info: Option<String>,
    pub code: String,
    /// The line the block starts on (1-based), or 0 when unknown.
    pub line: usize,
}

/// The content under one heading, up to the next heading of any level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RawSection {
    pub title: String,
    /// The line the heading is on (1-based), or 0 when unknown.
    pub line: usize,
    pub codes: Vec<RawBlock>,
    /// The first text node of the section.
    pub description: Option<String>,
}

/// A parsed document.
pub(super) struct Document {
    nodes: Vec<Node>,
}

impl Document {
    pub fn parse(markdown: &str) -> Result<Self> {
        let md = Markdown::from_markdown_str(markdown)
            .map_err(|e| Error::Markdown(format!("Failed to parse markdown: {}", e)))?;
        Ok(Self { nodes: md.nodes })
    }

    /// The code blocks before the first heading.
    pub fn preamble_codes(&self) -> Vec<RawBlock> {
        let end = self
            .nodes
            .iter()
            .position(is_heading)
            .unwrap_or(self.nodes.len());
        code_blocks(&self.nodes[..end])
    }

    /// One section per heading, in document order.
    pub fn sections(&self) -> Vec<RawSection> {
        let mut sections = Vec::new();
        let mut rest = self.nodes.as_slice();
        while let Some(start) = rest.iter().position(is_heading) {
            let children_start = start + 1;
            let end = rest[children_start..]
                .iter()
                .position(is_heading)
                .map_or(rest.len(), |i| children_start + i);
            let children = &rest[children_start..end];
            sections.push(RawSection {
                title: rest[start].value(),
                line: start_line(&rest[start]),
                codes: code_blocks(children),
                description: children.iter().find(|n| n.is_text()).map(Node::value),
            });
            rest = &rest[end..];
        }
        sections
    }
}

fn is_heading(node: &Node) -> bool {
    matches!(node, Node::Heading(_))
}

fn start_line(node: &Node) -> usize {
    node.position().map_or(0, |p| p.start.line as usize)
}

fn code_blocks(nodes: &[Node]) -> Vec<RawBlock> {
    nodes
        .iter()
        .filter_map(|node| match node {
            Node::Code(code) => Some(RawBlock {
                lang: code.lang.clone().unwrap_or_default(),
                info: code.meta.clone(),
                code: code.value.clone(),
                line: start_line(node),
            }),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(md: &str) -> Document {
        Document::parse(md).unwrap()
    }

    #[test]
    fn every_heading_starts_a_section_of_any_level() {
        let d = doc("# A\n## B\n### C\n");
        let titles: Vec<_> = d.sections().into_iter().map(|s| s.title).collect();
        assert_eq!(titles, ["A", "B", "C"]);
    }

    #[test]
    fn a_section_holds_its_blocks_description_and_lines() {
        let d = doc("# T\n\nabout\n\n```bash\necho hi\n```\n\n```python no-run\nx\n```\n");
        let sections = d.sections();
        assert_eq!(sections.len(), 1);
        let s = &sections[0];
        assert_eq!((s.title.as_str(), s.line), ("T", 1));
        assert_eq!(s.description.as_deref(), Some("about"));
        assert_eq!(s.codes.len(), 2);
        assert_eq!(
            s.codes[0],
            RawBlock {
                lang: "bash".into(),
                info: None,
                code: "echo hi".into(),
                line: 5,
            }
        );
        assert_eq!(s.codes[1].info.as_deref(), Some("no-run"));
    }

    #[test]
    fn a_fence_without_a_language_has_an_empty_one() {
        let d = doc("# T\n\n```\nx\n```\n");
        assert_eq!(d.sections()[0].codes[0].lang, "");
    }

    #[test]
    fn setext_headings_and_inline_markup_in_titles() {
        let d = doc("Setext\n======\n\n# `code` and *em*\n");
        let titles: Vec<_> = d.sections().into_iter().map(|s| s.title).collect();
        assert_eq!(titles, ["Setext", "code and em"]);
    }

    #[test]
    fn blocks_before_the_first_heading_are_the_preamble() {
        let d = doc("```meta\na = 1\n```\n\n# T\n\n```bash\nx\n```\n");
        assert_eq!(d.preamble_codes().len(), 1);
        assert_eq!(d.preamble_codes()[0].lang, "meta");
        assert_eq!(d.sections()[0].codes.len(), 1);
    }

    #[test]
    fn code_nested_in_quotes_and_lists_is_not_a_task_block() {
        let d = doc("# T\n\n> ```bash\n> x\n> ```\n\n- item\n  ```bash\n  y\n  ```\n");
        assert!(d.sections()[0].codes.is_empty());
    }

    #[test]
    fn an_empty_document_has_no_sections() {
        let d = doc("");
        assert!(d.sections().is_empty());
        assert!(d.preamble_codes().is_empty());
    }

    #[test]
    fn crlf_line_endings_keep_code_intact() {
        let d = doc("# T\r\n\r\n```bash\r\necho\r\n```\r\n");
        assert_eq!(d.sections()[0].codes[0].code, "echo");
    }
}
