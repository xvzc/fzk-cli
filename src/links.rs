//! Extracts links from the body of a file.

use std::borrow::Cow;

use pulldown_cmark::{Event, LinkType, Options, Parser, Tag};

use crate::text::{join_link, link_key};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Line in the file, from 1.
    pub line: u32,
    /// A `text::join_link` path when `by_path` is set, otherwise a `text::link_key` name.
    pub target: String,
    pub by_path: bool,
}

/// No real note nests this deep. `pulldown-cmark` visits every open block quote and list
/// item for each line, so unlimited nesting would take quadratic time.
const MAX_CONTAINERS_PER_LINE: usize = 100;

/// `first_line` is the line in the file where `body` starts. Lines in `body` end with LF.
pub fn extract(src_path: &str, body: &str, first_line: u32) -> Vec<Link> {
    // Without footnotes, `[^1]: [[x]]` is a link definition and loses the link.
    let options = Options::ENABLE_WIKILINKS | Options::ENABLE_FOOTNOTES;
    let body = &limit_containers(body);
    let line_ends: Vec<usize> = body.match_indices('\n').map(|(at, _)| at).collect();
    Parser::new_ext(body, options)
        .into_offset_iter()
        .filter_map(|(event, range)| {
            let (target, by_path) = target_of(src_path, &event)?;
            let lines_before = line_ends.partition_point(|&end| end < range.start);
            Some(Link {
                line: first_line + lines_before as u32,
                target,
                by_path,
            })
        })
        .collect()
}

/// The `target` and `by_path` of a [`Link`]. `None` when `event` does not start a link to a
/// file that `fzk` checks.
fn target_of(src_path: &str, event: &Event) -> Option<(String, bool)> {
    let (link_type, dest_url, is_image) = match event {
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            ..
        }) => (link_type, dest_url, false),
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            ..
        }) => (link_type, dest_url, true),
        _ => return None,
    };
    match link_type {
        LinkType::WikiLink { .. } => link_key(dest_url).map(|name| (name, false)),
        // `<me@example.md>` has no `mailto:` here, so it looks like a relative path.
        LinkType::Email => None,
        _ => join_link(src_path, dest_url)
            .filter(|path| is_image || path.ends_with(".md"))
            .map(|path| (path, true)),
    }
}

/// Removes the markers of block quotes, list items, and footnotes above the limit from each
/// line. The line numbers and the text after the markers stay the same.
fn limit_containers(body: &str) -> Cow<'_, str> {
    let mut limited = String::new();
    let mut copied_to = 0;
    let mut line_start = 0;
    for line in body.split_inclusive('\n') {
        let mut rest = line;
        let mut markers = 0;
        let mut kept_end = line_start;
        while let Some(after) = strip_container_marker(rest) {
            rest = after;
            markers += 1;
            if markers == MAX_CONTAINERS_PER_LINE {
                kept_end = line_start + line.len() - rest.len();
            }
        }
        if markers > MAX_CONTAINERS_PER_LINE {
            limited.push_str(&body[copied_to..kept_end]);
            copied_to = line_start + line.len() - rest.len();
        }
        line_start += line.len();
    }
    if copied_to == 0 {
        return body.into();
    }
    limited.push_str(&body[copied_to..]);
    limited.into()
}

/// The text after a leading `>`, `-`, `1.`, or `[^1]:`. `None` when there is no marker.
fn strip_container_marker(line: &str) -> Option<&str> {
    let line = line.trim_start_matches([' ', '\t']);
    if let Some(after) = line.strip_prefix('>') {
        return Some(after);
    }
    if let Some(footnote) = line.strip_prefix("[^") {
        return footnote.split_once("]:").map(|(_, after)| after);
    }
    let after_digits = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let after = if after_digits.len() < line.len() {
        after_digits.strip_prefix(['.', ')'])
    } else {
        line.strip_prefix(['-', '+', '*'])
    };
    after.filter(|after| after.starts_with([' ', '\t']))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NFD_GA: &str = "\u{1100}\u{1161}";

    fn wikilink(line: u32, target: &str) -> Link {
        Link {
            line,
            target: target.to_string(),
            by_path: false,
        }
    }

    fn markdown_link(line: u32, target: &str) -> Link {
        Link {
            by_path: true,
            ..wikilink(line, target)
        }
    }

    fn assert_links(body: &str, expected: &[Link]) {
        assert_eq!(extract("dir/source.md", body, 1), expected, "{body:?}");
    }

    #[test]
    fn wikilinks_and_embeds_give_the_name() {
        for (body, name) in [
            ("[[a]]", "a"),
            ("[[a|b]]", "a"),
            ("[[a|]]", "a"),
            ("[[a#h|b]]", "a"),
            ("[[a#^block]]", "a"),
            ("[[folder/a.md]]", "a"),
            ("![[a.png]]", "a.png"),
            ("![[a.png|100]]", "a.png"),
            ("[[a_b_ *c*]]", "a_b_ *c*"),
            ("# [[a]]", "a"),
            ("- [ ] [[a]]", "a"),
            ("> [[a]]", "a"),
            ("**[[a]]**", "a"),
            ("[[a]](b.md)", "a"),
            ("[[인덱싱 성능]]", "인덱싱 성능"),
        ] {
            assert_links(body, &[wikilink(1, name)]);
        }
        assert_links(&format!("[[{NFD_GA}]]"), &[wikilink(1, "가")]);
    }

    #[test]
    fn wikilinks_without_a_file_name_are_ignored() {
        for body in [
            "[[]]",
            "[[ ]]",
            "[[#heading]]",
            "[[|b]]",
            "[[https://example.com]]",
            "\\[[a]]",
            "[[a",
        ] {
            assert_links(body, &[]);
        }
    }

    #[test]
    fn wikilink_in_a_table_may_escape_the_pipe() {
        assert_links(
            "| x | y |\n| - | - |\n| [[a\\|b]] | [[c]] |",
            &[wikilink(3, "a"), wikilink(3, "c")],
        );
    }

    #[test]
    fn colon_after_a_link_does_not_make_a_definition() {
        assert_links("[^1]: [[x]]", &[wikilink(1, "x")]);
        assert_links(
            "text[^1]\n\n[^1]: [[x]]\n    [[y]]",
            &[wikilink(3, "x"), wikilink(4, "y")],
        );
        assert_links("[[x]]: text", &[wikilink(1, "x")]);
        assert_links("[[x]]: /url", &[wikilink(1, "x")]);
    }

    #[test]
    fn code_and_html_are_ignored() {
        for body in [
            "```\n[[x]] [t](x.md)\n```",
            "~~~md\n[[x]]\n~~~",
            "```\n[[x]] in a fence that is not closed",
            "- item\n\n  ```\n  [[x]]\n  ```",
            "    [[x]]",
            "\t[[x]]",
            "`[[x]]`",
            "`` ` [[x]] ``",
            "<div>\n[[x]]\n</div>",
            "<!-- [[x]] -->",
            "<!--\n\n[[x]]\n-->",
            "text <!-- [[x]] --> text",
        ] {
            assert_links(body, &[]);
        }
    }

    #[test]
    fn markdown_between_html_tags_is_not_html() {
        assert_links("<b>[[x]]</b>", &[wikilink(1, "x")]);
        assert_links("<div>\n\n[[x]]\n\n</div>", &[wikilink(3, "x")]);
    }

    #[test]
    fn markdown_links_to_notes_and_images_give_the_path() {
        for (body, path) in [
            ("[t](a.md)", "dir/a.md"),
            ("[t](../a.md#h \"title\")", "a.md"),
            ("[t](/a.md)", "a.md"),
            ("[t](<b c.md>)", "dir/b c.md"),
            ("[t](b%20c.md)", "dir/b c.md"),
            ("[t](%ED%95%9C%EA%B8%80.md)", "dir/한글.md"),
            ("![t](a.png)", "dir/a.png"),
        ] {
            assert_links(body, &[markdown_link(1, path)]);
        }
        assert_links(
            &format!("[t]({NFD_GA}.md)"),
            &[markdown_link(1, "dir/가.md")],
        );
        assert_links(
            "[![t](a.png)](b.md)",
            &[markdown_link(1, "dir/b.md"), markdown_link(1, "dir/a.png")],
        );
    }

    #[test]
    fn reference_links_have_the_line_of_their_use() {
        assert_links(
            "[r]: a.md\n[unused]: b.md\n\n[r]\n[t][r]\n[r][]",
            &[
                markdown_link(4, "dir/a.md"),
                markdown_link(5, "dir/a.md"),
                markdown_link(6, "dir/a.md"),
            ],
        );
    }

    #[test]
    fn other_markdown_links_are_ignored() {
        for body in [
            "[t](a.pdf)",
            "[t](a)",
            "[t](#heading)",
            "[t](https://example.com/a.md)",
            "![t](https://example.com/a.png)",
            "<https://example.com/a.md>",
            "<me@example.md>",
            "[t](mailto:me@example.md)",
            "[t](../../a.md)",
        ] {
            assert_links(body, &[]);
        }
    }

    #[test]
    fn lines_count_from_the_first_line() {
        assert_eq!(
            extract("source.md", "[[a]] [[b]]\n\ntext\n가 [[c]]\n", 5),
            [wikilink(5, "a"), wikilink(5, "b"), wikilink(8, "c")]
        );
        assert_eq!(extract("source.md", "", 5), []);
    }

    #[test]
    fn repeated_links_are_all_kept() {
        assert_links("[[a]]\n[[a]]", &[wikilink(1, "a"), wikilink(2, "a")]);
    }

    #[test]
    fn container_markers_above_the_limit_are_removed() {
        for marker in ["> ", ">", "- ", "+\t", "* ", "12. ", "1) ", "[^1]: "] {
            let at_limit = marker.repeat(MAX_CONTAINERS_PER_LINE) + "[[a]]\n";
            assert!(matches!(limit_containers(&at_limit), Cow::Borrowed(_)));

            let above_limit = format!("x\n{}[[a]]\n[[b]]", marker.repeat(1_000));
            let limited = limit_containers(&above_limit);
            let kept = marker.trim_end().len();
            let removed = marker.len() * (1_000 - MAX_CONTAINERS_PER_LINE);
            assert!(limited.len() <= above_limit.len() - removed + marker.len() - kept);
            assert_links(&above_limit, &[wikilink(2, "a"), wikilink(3, "b")]);
        }
    }

    #[test]
    fn only_container_markers_are_removed() {
        for line in ["-", "|", "[[a]] ", "1", "#", "- [[a]] - ", "**"] {
            let body = line.repeat(1_000);
            assert_eq!(limit_containers(&body), body);
        }
    }

    #[test]
    fn hostile_input_is_fast() {
        let many = 50_000;
        for body in [
            "[[".repeat(many) + &"]]".repeat(many),
            "[[a|".repeat(many),
            "[a](".repeat(many),
            "![".repeat(many),
            "`".repeat(many),
            "<!--".repeat(many),
            "가".repeat(many * 10),
            "> ".repeat(many) + "a" + &"\nb".repeat(many),
            "- ".repeat(many) + "a" + &"\nb".repeat(many),
            "[^1]:> ".repeat(many) + "a" + &"\nb".repeat(many),
        ] {
            extract("source.md", &body, 1);
        }
    }
}
