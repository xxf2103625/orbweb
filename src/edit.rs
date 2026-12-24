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

/// The text to splice in for a site block: the caller's own text, moved to the file's indentation.
///
/// The editor sends back the lines it read, so the normal case is a shift of zero and every
/// comment and formatting choice in them is written out exactly as typed. Rendering the parsed
/// value instead — which is what this used to do — silently dropped the comments an operator left
/// inside the entry, and reflowed `server_names: [a.test]` into a block sequence: a save that
/// loses half the file's explanation is not the "only this line changed" behaviour the whole
/// module exists to give.
///
/// A body without the leading dash (a bare mapping, as a script or `GET /sites/{name}`-less tool
/// would send) gets one. The block moves as a unit, so nested lists and block scalars keep their
/// relative indentation.
///
/// `anchor` is the `&anchor` the entry's dash carried in the file: a body that does not repeat it
/// gets it put back, because the file may refer to the entry as `*anchor` and a save that drops the
/// anchor breaks that reference without saying so. A body carrying its own anchor wins -- the
/// caller's text is the source of what the entry now is.
pub fn site_text(body: &str, item_indent: usize, anchor: Option<&str>) -> String {
    let mut lines: Vec<&str> = body.lines().collect();
    while lines.first().is_some_and(|line| line.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return String::new();
    }
    let indent_of = |line: &str| line.len() - line.trim_start().len();
    let base = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| indent_of(line))
        .min()
        .unwrap_or(0);
    let first = lines[0].trim_start();
    let has_dash = first == "-" || first.starts_with("- ");
    // A bare mapping's first key sits where the entry's *fields* sit, one step inside the dash.
    let target = if has_dash {
        item_indent
    } else {
        item_indent + 2
    };
    let delta = target as isize - base as isize;
    let mut out = String::new();
    for (number, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            out.push('\n');
            continue;
        }
        let shifted = if delta >= 0 {
            format!("{}{line}", " ".repeat(delta as usize))
        } else {
            let drop = (-delta) as usize;
            let given = indent_of(line);
            format!(
                "{}{}",
                " ".repeat(given - drop.min(given)),
                line.trim_start()
            )
        };
        if number == 0 {
            // The dash line is the one line that can carry the anchor; the rest go back as they came.
            let dash_line = if has_dash {
                shifted
            } else {
                format!("{}- {}", " ".repeat(item_indent), shifted.trim_start())
            };
            out.push_str(&carry_anchor(&dash_line, anchor));
            out.push('\n');
        } else {
            out.push_str(&shifted);
            out.push('\n');
        }
    }
    out
}

/// Put an entry's `&anchor` back on its dash line. The anchor names the whole mapping, so losing it
/// silently breaks every `*anchor` elsewhere in the file -- and a body written as a bare mapping
/// never had it to begin with.
fn carry_anchor(dash_line: &str, anchor: Option<&str>) -> String {
    let Some(anchor) = anchor else {
        return dash_line.to_string();
    };
    let pad = dash_line.len() - dash_line.trim_start().len();
    // A bare `-` has nothing after the dash to anchor to; there the anchor, if the file had one,
    // sits on a line of its own below and is part of the body.
    let Some(after_dash) = dash_line[pad..].strip_prefix("- ") else {
        return dash_line.to_string();
    };
    if after_dash.starts_with('&') {
        return dash_line.to_string();
    }
    let spaces = " ".repeat(pad);
    if after_dash.is_empty() {
        return format!("{spaces}- {anchor}");
    }
    // The anchor goes on the dash line alone with the entry's first key under it -- the shape a YAML
    // library writes for an anchored entry. `- &shared name: base` is not read the same way
    // everywhere: serde_yaml_ng anchors the key scalar there, so `*shared` would come back as the
    // string `name` instead of the entry.
    format!("{spaces}- {anchor}\n{spaces}  {after_dash}")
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

/// Point one site block's `enabled:` key at `true`/`false` and change nothing else.
///
/// A block that never said `enabled` gets the key written right after its `name:` -- that is where
/// a reader looks, and it keeps a UI toggle to the one line it claims to be. A block written as a
/// flow mapping (`- {name: app, …}`) is refused instead of rewritten: regenerating it from parsed
/// YAML would drop the comments of everyone who annotated that file, which is the whole thing this
/// module exists to avoid.
pub fn set_enabled(block: &str, enabled: bool) -> Result<String, String> {
    let lines: Vec<&str> = block.lines().collect();
    let Some(first) = lines.first() else {
        return Err("the site block is empty".into());
    };
    let dash = indent(first);
    let field = dash + 2;
    let written = format!("{}enabled: {enabled}", " ".repeat(field));
    // The entry's first field, which is on the dash line (`- name: app`, possibly after an
    // `&anchor`) or on the line under a bare dash.
    let first_field = |line: &str| -> String {
        let Some(rest) = line.trim_start().strip_prefix("- ") else {
            return line.trim_start().to_string();
        };
        match rest.split_once(char::is_whitespace) {
            Some((token, after)) if token.starts_with('&') => after.trim_start().to_string(),
            _ => rest.trim_start().to_string(),
        }
    };
    let mut name_line = None;
    let mut existing = None;
    for (i, line) in lines.iter().enumerate() {
        if skippable(line) {
            continue;
        }
        let depth = indent(line);
        if i > 0 && depth <= dash {
            break; // the next entry has started
        }
        let text = if i == 0 {
            first_field(line)
        } else {
            line.trim_start().to_string()
        };
        if text.starts_with('{') {
            return Err(
                "this site is written as a one-line flow mapping, so there is no `enabled:` line \
                 to change; edit the file"
                    .into(),
            );
        }
        if name_line.is_none() {
            if text.starts_with("name:") {
                name_line = Some(i);
            }
            continue;
        }
        if depth == field && text.starts_with("enabled:") {
            existing = Some(i);
            break;
        }
    }
    let name_line =
        name_line.ok_or("this site block has no `name:` line, so `enabled` has nowhere to go")?;
    let mut out: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
    match existing {
        // A trailing comment belongs to the line, not to the old value: keep it.
        Some(i) => match lines[i].split_once(" #") {
            Some((_, comment)) => out[i] = format!("{written} # {}", comment.trim()),
            None => out[i] = written,
        },
        None => out.insert(name_line + 1, written),
    }
    let mut text = out.join("\n");
    if block.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}

/// Quote a scalar the way the rest of the configuration files do it: double quotes, always, so
/// `127.0.0.1:80` and `example.com` look the same in the file.
fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod enabled_tests {
    use super::*;

    const SITE: &str = "  - name: app\n    server_names: [app.test]\n    locations:\n      - path: /\n        return:\n          status: 200\n";

    #[test]
    fn a_site_that_never_said_enabled_gets_the_key_after_its_name() {
        let edited = set_enabled(SITE, false).expect("the block has a name to anchor to");
        assert_eq!(
            edited,
            "  - name: app\n    enabled: false\n    server_names: [app.test]\n    locations:\n      - path: /\n        return:\n          status: 200\n"
        );
    }

    #[test]
    fn an_existing_key_is_changed_in_place_and_the_rest_is_untouched() {
        let block = "  - name: app\n    enabled: true   # take it out to drain\n    locations:\n      - path: /\n";
        let edited = set_enabled(block, false).expect("the key is there");
        assert_eq!(
            edited,
            "  - name: app\n    enabled: false # take it out to drain\n    locations:\n      - path: /\n"
        );
    }

    #[test]
    fn a_bare_dash_entry_still_gets_its_key_at_the_field_indent() {
        let block = "  -\n    name: app\n    locations: []\n";
        assert_eq!(
            set_enabled(block, true).expect("the name is on the line under the dash"),
            "  -\n    name: app\n    enabled: true\n    locations: []\n"
        );
    }

    #[test]
    fn a_flow_mapping_is_refused_rather_than_regenerated() {
        let block = "  - {name: app, locations: []}\n";
        let error = set_enabled(block, false).expect_err("one line has no key to change");
        assert!(error.contains("flow mapping"), "{error}");
    }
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
    fn a_bare_mapping_body_lands_as_an_entry_at_the_files_indentation() {
        // A script posts the mapping with no dash and no indentation of its own; the file's list
        // items sit at column 2, so that is where the entry has to end up.
        let body = "name: two\nserver_names: [two.test]\nlisten: [web]\nlocations:\n  - path: /\n    return: {status: 204, body: \"ok\\n\"}\n";
        let block = site_text(body, 2, None);
        assert!(block.starts_with("  - name: two\n"), "{block}");
        // 字段落在 dash 里一格(item_indent 2 → 字段 4),整块一起移动,嵌套的 `locations:` 跟着走
        assert!(block.contains("    server_names: [two.test]\n"), "{block}");
        assert!(block.contains("      - path: /\n"), "{block}");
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
    fn a_bare_body_written_over_an_anchored_entry_keeps_the_anchor() {
        // A script PUTs the mapping without the dash and without the anchor. Writing that text back
        // verbatim deletes the anchor, and every `*shared` elsewhere in the file then fails to
        // resolve -- at load time, with the previous configuration still in place.
        let text = "\
sites:
  - &shared
    name: base
    listen: [web]
  - name: other
    listen: [web]
";
        let found = site_span(text, "base").expect("base is there");
        let body = "name: base\nlisten: [web, internal]\n";
        let edited = splice(
            text,
            &found.span,
            &site_text(body, found.item_indent, found.anchor.as_deref()),
        );
        // 锚点回到它原来那一行,正文的第一个键跟在下面:它锚的是整个 mapping
        assert!(edited.contains("  - &shared\n    name: base\n"), "{edited}");
        let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&edited).expect("parses");
        assert_eq!(doc["sites"].as_sequence().expect("a list").len(), 2);
        assert_eq!(
            doc["sites"][0]["listen"]
                .as_sequence()
                .expect("a list")
                .len(),
            2
        );
        // The point of keeping it: something else in the file refers to the entry by name.
        let with_alias: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&format!("{edited}\nprobe: *shared\n"))
                .expect("the anchor still resolves");
        assert_eq!(with_alias["probe"]["name"], "base", "{with_alias:?}");
    }

    #[test]
    fn a_body_naming_its_own_anchor_is_not_rewritten() {
        // The caller's text decides what the entry is; the file's old anchor is not stamped over it.
        let text = "sites:\n  - &shared\n    name: base\n    listen: [web]\n";
        let found = site_span(text, "base").expect("base is there");
        let body = "  - &renamed\n    name: base\n    listen: [web]\n";
        let block = site_text(body, found.item_indent, found.anchor.as_deref());
        assert!(block.contains("- &renamed"), "{block}");
        assert!(!block.contains("shared"), "{block}");
    }

    #[test]
    fn a_comment_typed_into_the_body_comes_back_out_of_the_file() {
        // The regression this exists for: the editor sends the entry's own lines plus a comment,
        // and rendering the parsed value instead of writing that text dropped the comment and
        // reflowed every flow sequence in the entry.
        let text = "\
sites:
  - name: docs
    server_names: [docs.test]
    listen: [web]
";
        let span = site_span(text, "docs").expect("docs is there");
        let body = "  - name: docs\n    # 为什么只挂一个后端:见 ops 手册\n    server_names: [docs.test]\n    listen: [web]\n";
        let edited = splice(text, &span.span, &site_text(body, span.item_indent, None));
        assert!(
            edited.contains("# 为什么只挂一个后端:见 ops 手册"),
            "{edited}"
        );
        assert!(
            edited.contains("server_names: [docs.test]"),
            "flow style kept: {edited}"
        );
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
        for name in ["flowy", "dashed", "noted"] {
            let found = site_span(text, name).unwrap_or_else(|e| panic!("{name}: {e}"));
            // 发回去的就是文件里的那几行,这也是编辑器实际做的事
            let body = text
                .lines()
                .skip(found.span.start)
                .take(found.span.end - found.span.start)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            let edited = splice(
                text,
                &found.span,
                &site_text(&body, found.item_indent, None),
            );
            let after: serde_yaml_ng::Value = serde_yaml_ng::from_str(&edited)
                .unwrap_or_else(|e| panic!("{name}: the rewrite does not parse: {e}\n{edited}"));
            let names = after["sites"]
                .as_sequence()
                .expect("a list")
                .iter()
                .map(|entry| entry["name"].as_str().unwrap_or_default().to_string())
                .collect::<Vec<_>>();
            assert_eq!(names, ["flowy", "dashed", "noted"], "{name}: {edited}");
            // 原样发回去就该一字不动:形状、注释、键顺序都是别人的
            assert_eq!(
                edited, text,
                "{name}: rewriting an entry with its own text moved something: {edited}"
            );
        }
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
        // 锚点在正文里,所以它跟着回去;丢掉它,文件里任何 `*shared` 都会断
        let body = "  - &shared\n    name: base\n    listen: [web]\n";
        let edited = splice(
            text,
            &found.span,
            &site_text(body, found.item_indent, found.anchor.as_deref()),
        );
        assert!(edited.contains("  - &shared\n"), "{edited}");
        let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&edited).expect("parses");
        assert_eq!(doc["sites"].as_sequence().expect("a list").len(), 2);
    }
}
