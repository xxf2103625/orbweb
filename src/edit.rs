//! Point one entry of a YAML configuration file at new text, leaving the rest of the file alone.
//!
//! The Admin API could parse a file, change one value and write the whole thing back, but that
//! round trip drops every comment and reorders everything the operator arranged: an annotated
//! `orbweb.yaml` comes back from a `PUT` stripped, and the diff the UI shows is the whole file.
//! So these functions find the *lines* an entry occupies and replace exactly those, which keeps
//! the file's own shape — including the comments between the entries that were not touched.
//!
//! Only the two shapes the configuration actually uses are handled: an item of a top-level
//! `sites:` list, found by its `name:`, and the value of a `servers:` key inside one
//! `upstreams:` entry. Anything else is an error naming what it looked for, never a guess.

use crate::config::ServerEntry;

/// A range of lines: `start` is the first one, `end` is one past the last.
#[derive(Debug)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

/// Where a `servers:` list lives: the lines to replace (the `servers:` key line included) and the
/// indentation a key and its items have to be written at to stay inside that entry.
#[derive(Debug)]
pub struct ServersSpan {
    pub span: Span,
    pub key_indent: usize,
    pub item_indent: usize,
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// A line the parser skips: blank, or a comment.
fn skippable(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#')
}

/// The line a top-level `key:` starts on, at column 0.
fn top_key_line(lines: &[&str], key: &str) -> Option<usize> {
    let needle = format!("{key}:");
    (0..lines.len()).find(|&i| {
        !skippable(lines[i])
            && indent(lines[i]) == 0
            && (lines[i] == needle
                || lines[i]
                    .strip_prefix(needle.as_str())
                    .is_some_and(|rest| rest.starts_with(' ')))
    })
}

/// Indentation of the first meaningful line after `from`, i.e. the level a block under the key on
/// line `from` is written at. `None` when the key has no block below it.
fn child_indent(lines: &[&str], from: usize) -> Option<usize> {
    (from + 1..lines.len())
        .find(|&i| !skippable(lines[i]))
        .filter(|&i| indent(lines[i]) > indent(lines[from]))
        .map(|i| indent(lines[i]))
}

/// One past the last line of the block that follows line `from`: the first line at or above
/// `block_indent` that belongs to something else. Trailing blanks and comments are left out, so
/// they stay where they are instead of being swallowed by the replacement.
fn block_end(lines: &[&str], from: usize, block_indent: usize) -> usize {
    let mut stop = from;
    let mut i = from;
    while i < lines.len() {
        if skippable(lines[i]) {
            i += 1;
            continue;
        }
        if indent(lines[i]) <= block_indent {
            break;
        }
        stop = i + 1;
        i += 1;
    }
    stop
}

/// The `name:` of one `sites:` item: on the dash line (`- name: one`) or on a key line at the
/// item's own nesting level (`-` alone, then `name: one`). Keys deeper in the item are not
/// candidates — a location has no `name`, so anything that looks like one belongs to the site.
fn item_name(lines: &[&str], item_indent: usize) -> Option<String> {
    for (n, line) in lines.iter().enumerate() {
        let candidate = if n == 0 {
            line.trim_start().strip_prefix("- ")
        } else {
            if indent(line) != item_indent + 2 {
                continue;
            }
            Some(line.trim_start())
        };
        let value = candidate?
            .strip_prefix("name:")
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let Some(value) = value {
            return Some(unquote(value));
        }
    }
    None
}

/// Drop the quotes a scalar was written with, if it has a matching pair.
fn unquote(value: &str) -> String {
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(value)
        .to_string()
}

/// Replace lines `span` with `replacement`, which is expected to be a block at the indentation
/// the span had.
pub fn splice(text: &str, span: &Span, replacement: &str) -> String {
    let lines = text.lines().collect::<Vec<_>>();
    let start = span.start.min(lines.len());
    let end = span.end.clamp(start, lines.len());
    let mut out = String::with_capacity(text.len() + replacement.len() + 1);
    for line in &lines[..start] {
        out.push_str(line);
        out.push('\n');
    }
    for line in replacement.lines() {
        out.push_str(line);
        out.push('\n');
    }
    for line in &lines[end..] {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Where one `sites:` entry lives, and the indentation its dash has to keep.
#[derive(Debug)]
pub struct SiteSpan {
    pub span: Span,
    pub item_indent: usize,
}

/// The lines of the `sites:` list whose `name:` is `name`.
pub fn site_span(text: &str, name: &str) -> Result<SiteSpan, String> {
    let lines = text.lines().collect::<Vec<_>>();
    let key = top_key_line(&lines, "sites")
        .ok_or_else(|| "this file has no top-level `sites:` list".to_string())?;
    let item_indent = match child_indent(&lines, key) {
        Some(indent) => indent,
        None => {
            return Err(format!(
                "`sites:` in this file has no entries to replace ({name})"
            ));
        }
    };
    let mut i = key + 1;
    while i < lines.len() {
        if skippable(lines[i]) {
            i += 1;
            continue;
        }
        if indent(lines[i]) < item_indent {
            break; // the list is over; whatever follows is another top-level key
        }
        if indent(lines[i]) == item_indent && lines[i].trim_start().starts_with("- ") {
            let end = block_end(&lines, i + 1, item_indent);
            if item_name(&lines[i..end], item_indent).is_some_and(|found| found == name) {
                return Ok(SiteSpan {
                    span: Span { start: i, end },
                    item_indent,
                });
            }
            i = end;
            continue;
        }
        i += 1;
    }
    Err(format!(
        "no site named `{name}` in this file's `sites:` list"
    ))
}

/// The lines of one upstream's `servers:` value, plus the indentation its items should use.
pub fn servers_span(text: &str, upstream: &str) -> Result<ServersSpan, String> {
    let lines = text.lines().collect::<Vec<_>>();
    let key = top_key_line(&lines, "upstreams")
        .ok_or_else(|| "this file has no top-level `upstreams:` mapping".to_string())?;
    let name_indent = match child_indent(&lines, key) {
        Some(indent) => indent,
        None => return Err(format!("`upstreams:` in this file is empty ({upstream})")),
    };
    let prefix = format!("{upstream}:");
    let named = (key + 1..lines.len()).find(|&i| {
        !skippable(lines[i])
            && indent(lines[i]) == name_indent
            && (lines[i].trim_start() == prefix
                || lines[i]
                    .trim_start()
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.starts_with(' ')))
    });
    let named = named.ok_or_else(|| {
        format!("upstream `{upstream}` is not defined at the top level of this file")
    })?;
    let entry_end = block_end(&lines, named + 1, name_indent);
    let entry_indent = child_indent(&lines, named);

    // `servers:` written on one line is a whole value on that line; a nested list runs to the
    // first line that is not deeper than the entry's own keys.
    if let Some(entry_level) = entry_indent {
        let servers = (named + 1..entry_end).find(|&i| {
            !skippable(lines[i])
                && indent(lines[i]) == entry_level
                && lines[i]
                    .trim_start()
                    .strip_prefix("servers:")
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
        });
        let servers = servers
            .ok_or_else(|| format!("upstream `{upstream}` has no `servers:` key in this file"))?;
        let inline = lines[servers]
            .split_once(':')
            .map(|(_, rest)| rest.trim())
            .unwrap_or("")
            .to_string();
        if !inline.is_empty() {
            return Ok(ServersSpan {
                span: Span {
                    start: servers,
                    end: servers + 1,
                },
                key_indent: entry_level,
                item_indent: entry_level + 2,
            });
        }
        let end = block_end(&lines, servers + 1, entry_level);
        let item_indent = (servers + 1..end)
            .find(|&i| !skippable(lines[i]))
            .map(|i| indent(lines[i]))
            .unwrap_or(entry_level + 2);
        return Ok(ServersSpan {
            span: Span {
                start: servers,
                end,
            },
            key_indent: entry_level,
            item_indent,
        });
    }
    Err(format!(
        "upstream `{upstream}` is not written as a block in this file; edit it by hand"
    ))
}

/// One site, rendered as a `sites:` entry at `item_indent`.
///
/// The document comes back re-serialized: key order and scalars are preserved, but a comment the
/// caller put in the request body does not survive. Comments already in the file, outside the
/// entry being replaced, are untouched — only this entry's lines move.
pub fn site_block(site: &serde_yaml_ng::Value, item_indent: usize) -> String {
    let pad = " ".repeat(item_indent);
    let rendered = serde_yaml_ng::to_string(site).unwrap_or_default();
    let mut out = String::new();
    for (n, line) in rendered.lines().enumerate() {
        if n == 0 {
            out.push_str(&format!("{pad}- {line}\n"));
        } else {
            out.push_str(&format!("{pad}  {line}\n"));
        }
    }
    out
}

/// The `servers:` key line plus its list, rendered at `item_indent` for the item lines.
///
/// Plain addresses keep their one-line form; a weight is written out only when it is not the
/// default, so a list nobody weighted does not grow a `weight: 1` on every entry.
pub fn servers_block(servers: &[ServerEntry], key_indent: usize, item_indent: usize) -> String {
    let pad = " ".repeat(item_indent);
    let mut out = format!("{}servers:\n", " ".repeat(key_indent));
    for server in servers {
        match server {
            ServerEntry::Plain(addr) => {
                out.push_str(&format!("{pad}- {}\n", quote(addr)));
            }
            ServerEntry::Detailed(entry) => {
                out.push_str(&format!("{pad}- addr: {}\n", quote(&entry.addr)));
                if entry.weight != 1 {
                    out.push_str(&format!("{pad}  weight: {}\n", entry.weight));
                }
            }
        }
    }
    out
}

/// Quote a scalar the way the rest of the configuration files do it: double quotes, always, so
/// `127.0.0.1:80` and `example.com` look the same in the file.
fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../conf/conf.d/example.yaml");

    fn servers_of(text: &str, upstream: &str) -> Vec<String> {
        let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(text).expect("parses");
        doc["upstreams"][upstream]["servers"]
            .as_sequence()
            .expect("a list")
            .iter()
            .map(|entry| match entry {
                serde_yaml_ng::Value::String(addr) => addr.clone(),
                other => other["addr"].as_str().unwrap().to_string(),
            })
            .collect()
    }

    #[test]
    fn a_servers_list_is_replaced_without_touching_the_rest_of_the_file() {
        let span = servers_span(EXAMPLE, "app-a").expect("app-a has a servers list");
        let block = servers_block(
            &[
                ServerEntry::Plain("127.0.0.1:9100".to_string()),
                ServerEntry::Detailed(crate::config::DetailedServer {
                    addr: "127.0.0.1:9101".to_string(),
                    weight: 3,
                }),
            ],
            span.key_indent,
            span.item_indent,
        );
        let edited = splice(EXAMPLE, &span.span, &block);

        assert_eq!(
            servers_of(&edited, "app-a"),
            vec!["127.0.0.1:9100", "127.0.0.1:9101"],
            "the new list is what the file says now"
        );
        // The entry's own keys and the comment above them are the operator's, not ours to rewrite.
        assert!(edited.contains("    algorithm: round_robin"));
        assert!(edited.contains("# Try another backend when the current one answers like this."));
        assert!(
            !edited.contains("      - \"127.0.0.1:9001\""),
            "the replaced lines are gone: {edited}"
        );
        assert!(edited.contains("        weight: 3"));
        assert_eq!(
            servers_of(&edited, "uploads"),
            servers_of(EXAMPLE, "uploads"),
            "the other upstream's list is not ours to touch"
        );
    }

    #[test]
    fn an_inline_servers_list_is_replaced_whole() {
        let text = "upstreams:\n  app:\n    servers: [\"127.0.0.1:10001\", \"127.0.0.1:10002\"]\n    retries: 1\n";
        let span = servers_span(text, "app").expect("inline list is a value");
        assert_eq!(span.span.end - span.span.start, 1, "just that line");
        let edited = splice(
            text,
            &span.span,
            &servers_block(
                &[ServerEntry::Plain("127.0.0.1:10003".to_string())],
                span.key_indent,
                span.item_indent,
            ),
        );
        assert_eq!(servers_of(&edited, "app"), vec!["127.0.0.1:10003"]);
        assert!(edited.contains("    retries: 1"));
    }

    #[test]
    fn a_missing_upstream_names_itself_instead_of_guessing() {
        assert!(
            servers_span(EXAMPLE, "app-z")
                .unwrap_err()
                .contains("app-z")
        );
        assert!(servers_span("sites: []\n", "app").is_err());
    }

    #[test]
    fn a_site_is_found_by_name_and_only_its_lines_move() {
        let text = "\
sites:
  # the catch-all for anything unmatched
  - name: one
    server_names: [one.test]
    listen: [web]
    locations:
      - path: /
        return: {status: 200, body: \"one\\n\"}
  - name: two
    server_names: [two.test]
    listen: [web]
    locations:
      - path: /
        return: {status: 404, body: \"gone\\n\"}
";
        let found = site_span(text, "two").expect("two is there");
        assert_eq!(found.item_indent, 2);
        let replacement = "  - name: two\n    server_names: [two.test]\n    listen: [web]\n    locations:\n      - path: /\n        return: {status: 200, body: \"served\\n\"}\n";
        let edited = splice(text, &found.span, replacement);
        assert!(edited.contains("# the catch-all for anything unmatched"));
        assert!(edited.contains("body: \"one\\n\""));
        assert!(edited.contains("body: \"served\\n\""));
        assert!(!edited.contains("gone"));

        let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&edited).expect("parses");
        let sites = doc["sites"].as_sequence().expect("a list");
        assert_eq!(sites.len(), 2, "still two sites");
        assert_eq!(sites[1]["locations"][0]["return"]["status"], 200);
    }

    #[test]
    fn a_site_outside_the_list_is_not_mistaken_for_a_match() {
        // `name: two` at column 0 is another key entirely, and a site named `two` that is
        // indented deeper than the list's items is not an item of that list.
        let text = "sites:\n  - name: one\n    listen: [web]\nname: two\n";
        assert!(site_span(text, "two").is_err());
        assert!(site_span(text, "one").is_ok());
    }

    #[test]
    fn a_rendered_site_is_a_valid_entry_at_the_files_indentation() {
        let site: serde_yaml_ng::Value = serde_yaml_ng::from_str(
            "name: two\nserver_names: [two.test]\nlisten: [web]\nlocations:\n  - path: /\n    return: {status: 204, body: \"ok\\n\"}\n",
        )
        .expect("a site mapping");
        let block = site_block(&site, 2);
        assert!(block.starts_with("  - name: two\n"), "{block}");
        let text = "sites:\n  - name: one\n    listen: [web]\n";
        let span = site_span(text, "one").expect("one is there");
        let edited = splice(text, &span.span, &block);
        let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&edited).expect("parses");
        let sites = doc["sites"].as_sequence().expect("a list");
        assert_eq!(sites.len(), 1, "the replacement is one entry, not two");
        assert_eq!(sites[0]["name"], "two");
        assert_eq!(sites[0]["locations"][0]["return"]["status"], 204);
    }
}
