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
        let trimmed = line.trim_start();
        let candidate = if n == 0 {
            // A bare dash carries no name: the entry's keys start on the lines below it.
            if trimmed == "-" {
                continue;
            }
            trimmed.strip_prefix("- ")
        } else {
            if indent(line) != item_indent + 2 {
                continue;
            }
            Some(trimmed)
        };
        let Some(candidate) = candidate else { continue };
        // `- {name: one, listen: [web]}`: a flow mapping has to be parsed, not scanned for a
        // prefix. A flow entry written across several lines is not recognised, and the caller
        // refuses to edit that entry by name rather than replacing the wrong lines.
        if candidate.starts_with('{') {
            if let Ok(serde_yaml_ng::Value::Mapping(entry)) =
                serde_yaml_ng::from_str::<serde_yaml_ng::Value>(candidate)
            {
                if let Some(found) = entry
                    .get(serde_yaml_ng::Value::String("name".to_string()))
                    .and_then(|value| value.as_str())
                {
                    return Some(found.to_string());
                }
            }
            continue;
        }
        let Some(rest) = candidate.strip_prefix("name:") else {
            continue;
        };
        let value = unquote(strip_comment(rest.trim()));
        if !value.is_empty() {
            return Some(value);
        }
    }
    None
}

/// Cut a trailing comment off a scalar. YAML starts one at a `#` that opens the value or follows a
/// space, and never inside a quoted one, so `- name: one  # keep this note` names `one`.
fn strip_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    let mut quote = 0u8;
    for (n, byte) in bytes.iter().enumerate() {
        match (quote, *byte) {
            (0, b'#') if n == 0 || matches!(bytes[n - 1], b' ' | b'\t') => {
                return value[..n].trim_end();
            }
            (0, b'"') | (0, b'\'') => quote = *byte,
            (open, c) if open == c => quote = 0,
            _ => {}
        }
    }
    value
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
    // A file written with CRLF has to come back with CRLF: `lines()` drops the `\r` from every
    // line, so emitting a bare `\n` back would rewrite the whole file, and the operator's next
    // `git diff` of their configuration would show every line touched for the sake of one entry.
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(text.len() + replacement.len() + 1);
    let emit = |out: &mut String, line: &str| {
        out.push_str(line.strip_suffix('\r').unwrap_or(line));
        out.push_str(eol);
    };
    for line in &lines[..start] {
        emit(&mut out, line);
    }
    for line in replacement.lines() {
        emit(&mut out, line);
    }
    for line in &lines[end..] {
        emit(&mut out, line);
    }
    out
}

/// Where one `sites:` entry lives, and the indentation its dash has to keep.
#[derive(Debug)]
pub struct SiteSpan {
    pub span: Span,
    pub item_indent: usize,
    /// The `&anchor` the dash carried, if it had one: the replacement has to keep it, or anything
    /// in the file that refers to it as `*anchor` breaks.
    pub anchor: Option<String>,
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
        let trimmed = lines[i].trim_start();
        // Either `- name: one` or, as a YAML library writes an anchored entry, a bare `-` with the
        // keys on the lines below.
        if indent(lines[i]) == item_indent && (trimmed.starts_with("- ") || trimmed == "-") {
            let end = block_end(&lines, i + 1, item_indent);
            if item_name(&lines[i..end], item_indent).is_some_and(|found| found == name) {
                return Ok(SiteSpan {
                    span: Span { start: i, end },
                    item_indent,
                    anchor: trimmed
                        .strip_prefix("- ")
                        .map(str::trim)
                        .filter(|rest| rest.starts_with('&'))
                        .and_then(|rest| rest.split_whitespace().next())
                        .map(str::to_string),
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
            // A flow sequence wrapped across lines — what an editor or `yq -i` leaves behind once a
            // pool gets long — is still one value. Replacing only its opening line would orphan the
            // rest of it under the new block, so take the whole thing; if it does not close inside
            // this entry, name the shape rather than corrupting the file.
            let mut end = servers + 1;
            if inline.starts_with('[') && !inline.contains(']') {
                match (servers + 1..entry_end).find(|&i| lines[i].trim_end().ends_with(']')) {
                    Some(closed) => end = closed + 1,
                    None => {
                        return Err(format!(
                            "upstream `{upstream}`: `servers:` is a flow sequence that does not \
                             close inside this entry; write it as a block list to edit it here"
                        ));
                    }
                }
            }
            return Ok(ServersSpan {
                span: Span {
                    start: servers,
                    end,
                },
                key_indent: entry_level,
                item_indent: entry_level + 2,
            });
        }
        // Which indentation the list uses decides where it ends: items indented past the key, or
        // level with the key itself -- the latter is what a YAML library emits, so any file a tool
        // has rewritten looks like that, and `block_end` would stop at its first item and leave it
        // in the file under the replacement.
        let mut end = servers;
        let mut item_indent = None;
        let mut i = servers + 1;
        while i < lines.len() {
            if skippable(lines[i]) {
                i += 1;
                continue;
            }
            let at = indent(lines[i]);
            if at > entry_level || (at == entry_level && lines[i].trim_start().starts_with("- ")) {
                item_indent.get_or_insert(at);
                end = i + 1;
                i += 1;
                continue;
            }
            break;
        }
        let item_indent = item_indent.unwrap_or(entry_level + 2);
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
pub fn site_block(site: &serde_yaml_ng::Value, item_indent: usize, anchor: Option<&str>) -> String {
    let pad = " ".repeat(item_indent);
    let rendered = serde_yaml_ng::to_string(site).unwrap_or_default();
    let mut out = String::new();
    let mut lines = rendered.lines();
    let first = lines.next().unwrap_or_default();
    match anchor {
        // The anchor goes back on the dash line, with the entry's keys underneath it -- the shape
        // it was written in, and unambiguous, where `- &shared name: base` is not.
        Some(anchor) => {
            out.push_str(&format!("{pad}- {anchor}\n"));
            out.push_str(&format!("{pad}  {first}\n"));
        }
        None => out.push_str(&format!("{pad}- {first}\n")),
    }
    for line in lines {
        out.push_str(&format!("{pad}  {line}\n"));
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
        let block = site_block(&site, 2, None);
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

    #[test]
    fn a_servers_list_at_its_keys_own_column_is_replaced_whole() {
        // The other legal indentation for a block sequence, and the one a YAML library emits, so
        // any file a tool has rewritten looks like this.
        let text = "\
upstreams:
  app:
    servers:
    - \"127.0.0.1:19111\"
    - addr: \"127.0.0.1:19112\"
      weight: 3
    connect_timeout: 3s
";
        let span = servers_span(text, "app").expect("app is there");
        assert_eq!(span.item_indent, 4, "the items sit at the key's own column");
        let block = servers_block(
            &[ServerEntry::Plain("127.0.0.1:19200".to_string())],
            span.key_indent,
            span.item_indent,
        );
        let edited = splice(text, &span.span, &block);
        assert_eq!(
            servers_of(&edited, "app"),
            vec!["127.0.0.1:19200".to_string()],
            "{edited}"
        );
        assert!(edited.contains("connect_timeout: 3s"), "{edited}");
    }

    #[test]
    fn an_entry_named_under_a_bare_dash_a_comment_or_a_flow_style_is_rewritten_in_place() {
        let text = "\
sites:
  - {name: flowy, listen: [web]}
  -
    name: dashed
    listen: [web]
  - name: noted  # keep this note
    listen: [web]
";
        let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(text).expect("parses");
        for name in ["flowy", "dashed", "noted"] {
            let found = site_span(text, name).unwrap_or_else(|e| panic!("{name}: {e}"));
            let entry = doc["sites"]
                .as_sequence()
                .expect("a list")
                .iter()
                .find(|entry| entry["name"].as_str() == Some(name))
                .cloned()
                .unwrap_or_else(|| panic!("{name} is in the file"));
            let block = site_block(&entry, found.item_indent, found.anchor.as_deref());
            let edited = splice(text, &found.span, &block);
            let after: serde_yaml_ng::Value = serde_yaml_ng::from_str(&edited)
                .unwrap_or_else(|e| panic!("{name}: the rewrite does not parse: {e}\n{edited}"));
            let names = after["sites"]
                .as_sequence()
                .expect("a list")
                .iter()
                .map(|entry| entry["name"].as_str().unwrap_or_default().to_string())
                .collect::<Vec<_>>();
            assert_eq!(names, ["flowy", "dashed", "noted"], "{name}: {edited}");
        }
        // The comment that was not on the replaced entry survives.
        let found = site_span(text, "flowy").expect("flowy is there");
        let entry = serde_yaml_ng::from_str::<serde_yaml_ng::Value>("name: flowy\nlisten: [web]\n")
            .expect("a site mapping");
        let edited = splice(
            text,
            &found.span,
            &site_block(&entry, found.item_indent, None),
        );
        assert!(
            edited.contains("# keep this note"),
            "the third entry's comment is not ours to move: {edited}"
        );
    }

    #[test]
    fn a_crlf_file_comes_back_with_crlf() {
        let text = "sites:\r\n  - name: one\r\n    listen: [web]\r\n";
        let span = site_span(text, "one").expect("one is there");
        let edited = splice(text, &span.span, "  - name: one\n    listen: [web]\n");
        assert_eq!(edited, text, "one entry rewritten, no line ending changed");
    }

    #[test]
    fn an_anchored_entry_keeps_its_anchor() {
        let text = "\
sites:
  - &shared
    name: base
    listen: [web]
  - name: other
    listen: [web]
";
        let found = site_span(text, "base").expect("base is there");
        assert_eq!(found.anchor.as_deref(), Some("&shared"));
        let entry = serde_yaml_ng::from_str::<serde_yaml_ng::Value>("name: base\nlisten: [web]\n")
            .expect("a site mapping");
        let edited = splice(
            text,
            &found.span,
            &site_block(&entry, found.item_indent, found.anchor.as_deref()),
        );
        assert!(edited.contains("  - &shared\n"), "{edited}");
        let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&edited).expect("parses");
        assert_eq!(doc["sites"].as_sequence().expect("a list").len(), 2);
    }
}
