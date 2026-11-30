use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use comrak::nodes::{AstNode, NodeValue};
use comrak::{Arena, Options};

const DIRECT_LIMIT: usize = 50_000;
const PROBE_MARGIN: usize = 50_000;
const FIRST_STEP: usize = 1_024;
const KEPT_BREAKS: usize = 2 * super::VISIBLE_CHARS;
const TABLE_BREAKS: usize = 6;
const ROW_BREAKS: usize = 2;

type Spot = (usize, usize);

struct Line {
    start: usize,
    content: usize,
    end: usize,
}

fn lines(body: &str) -> impl Iterator<Item = Line> + '_ {
    let bytes = body.as_bytes();
    let mut start = 0;
    std::iter::from_fn(move || {
        if start >= bytes.len() {
            return None;
        }
        let content = bytes[start..]
            .iter()
            .position(|b| matches!(b, b'\n' | b'\r'))
            .map_or(bytes.len(), |at| start + at);
        let end = match bytes.get(content) {
            Some(b'\r') if bytes.get(content + 1) == Some(&b'\n') => content + 2,
            Some(_) => content + 1,
            None => content,
        };
        let line = Line {
            start,
            content,
            end,
        };
        start = end;
        Some(line)
    })
}

fn split_eol(line: &str) -> (&str, &str) {
    let content = line.trim_end_matches(['\n', '\r']);
    (content, &line[content.len()..])
}

fn cell_end(bytes: &[u8], at: usize) -> usize {
    if bytes.get(at) != Some(&b'|') {
        return 0;
    }
    1 + bytes[at + 1..]
        .iter()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count()
}

fn cells(content: &str) -> Vec<&str> {
    let bytes = content.as_bytes();
    let mut at = cell_end(bytes, 0);
    let mut found = Vec::new();
    while at < bytes.len() {
        let start = at;
        while at < bytes.len() && bytes[at] != b'|' {
            at += if bytes[at] == b'\\' { 2 } else { 1 };
        }
        at = at.min(bytes.len());
        let pipe = cell_end(bytes, at);
        if at > start || pipe > 0 {
            found.push(&content[start..at]);
        }
        if pipe == 0 {
            break;
        }
        at += pipe;
    }
    found
}

fn referring(content: &str, wanted: Range<usize>) -> Vec<&str> {
    cells(content)
        .into_iter()
        .take(wanted.end)
        .skip(wanted.start)
        .filter(|cell| cell.contains("[^"))
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Written,
    Header,
    Row,
    Cell,
}

struct Entry<'b> {
    line: usize,
    kind: Kind,
    text: Cow<'b, str>,
}

fn written_entry<'b>(written: &[&'b str], line: usize) -> Entry<'b> {
    Entry {
        line,
        kind: Kind::Written,
        text: Cow::Borrowed(written[line]),
    }
}

fn copies<'b>(
    line: usize,
    kind: Kind,
    prefix: &str,
    found: &[&str],
    eol: &str,
    width: usize,
) -> Vec<Entry<'b>> {
    let eol = if eol.is_empty() { "\n" } else { eol };
    found
        .chunks(width)
        .map(|chunk| {
            let mut text = prefix.to_owned();
            for cell in chunk {
                text.push('|');
                text.push_str(cell);
                text.push(' ');
            }
            text.push('|');
            text.push_str(eol);
            Entry {
                line,
                kind,
                text: Cow::Owned(text),
            }
        })
        .collect()
}

fn parsed<'a>(
    arena: &'a Arena<'a>,
    text: &str,
    options: &Options,
    limit: usize,
) -> Option<&'a AstNode<'a>> {
    let over = || arena.len() > limit;
    comrak::try_parse_document(arena, text, options, &over).ok()
}

fn spot<'a>(node: &'a AstNode<'a>) -> Spot {
    let start = node.data().sourcepos.start;
    (start.line, start.column)
}

fn is_definition<'a>(node: &'a AstNode<'a>) -> bool {
    matches!(node.data().value, NodeValue::FootnoteDefinition(_))
}

struct Row {
    at: usize,
    column: usize,
}

struct Table {
    header: usize,
    column: usize,
    columns: usize,
    rows: Vec<Row>,
    footnote: Option<Spot>,
}

fn tables<'a>(root: &'a AstNode<'a>, probe: &[Entry<'_>]) -> Vec<Table> {
    root.descendants()
        .filter_map(|node| {
            let data = node.data();
            let NodeValue::Table(table) = &data.value else {
                return None;
            };
            let rows = node
                .children()
                .filter_map(|row| {
                    let row = row.data();
                    let at = row.sourcepos.start.line - 1;
                    (matches!(&row.value, NodeValue::TableRow(r) if !r.header)
                        && probe[at].kind == Kind::Written)
                        .then_some(Row {
                            at,
                            column: row.sourcepos.start.column,
                        })
                })
                .collect();
            Some(Table {
                header: data.sourcepos.start.line - 1,
                column: data.sourcepos.start.column,
                columns: table.alignments.len(),
                rows,
                footnote: node.ancestors().find(|n| is_definition(n)).map(spot),
            })
        })
        .collect()
}

fn count<'t>(
    rows: &mut Vec<(&'t Table, &'t Row)>,
    breaks: &mut usize,
    table: &'t Table,
    columns: usize,
) {
    *breaks += TABLE_BREAKS + columns;
    for row in &table.rows {
        if *breaks >= KEPT_BREAKS {
            rows.push((table, row));
        }
        *breaks += columns + ROW_BREAKS;
    }
}

fn droppable(tables: &[Table], columns: impl Fn(&Table) -> usize) -> Vec<(&Table, &Row)> {
    let mut rows = Vec::new();
    let mut main = 0;
    for table in tables.iter().filter(|t| t.footnote.is_none()) {
        count(&mut rows, &mut main, table, columns(table));
    }
    let mut notes = BTreeMap::new();
    for table in tables.iter().filter(|t| t.footnote.is_some()) {
        let breaks = notes.entry(table.footnote).or_insert(main);
        count(&mut rows, breaks, table, columns(table));
    }
    rows
}

fn walk<'a>(
    container: &'a AstNode<'a>,
    named: &HashMap<String, usize>,
    order: &mut Vec<usize>,
    seen: &mut HashSet<usize>,
    totals: &mut HashMap<String, u32>,
) {
    let mut stack: Vec<_> = container.reverse_children().collect();
    while let Some(node) = stack.pop() {
        match &node.data().value {
            NodeValue::FootnoteDefinition(_) => {}
            NodeValue::FootnoteReference(r) => {
                if let Some(&at) = named.get(&r.name) {
                    *totals.entry(r.name.clone()).or_default() += 1;
                    if seen.insert(at) {
                        order.push(at);
                    }
                }
            }
            _ => stack.extend(node.reverse_children()),
        }
    }
}

fn ordered<'a, 't>(
    root: &'a AstNode<'a>,
    found: &'t [Table],
    columns: impl Fn(&Table) -> usize,
) -> (Vec<(&'t Table, &'t Row)>, HashMap<String, u32>) {
    let notes: Vec<_> = root.descendants().filter(|n| is_definition(n)).collect();
    let mut named = HashMap::new();
    for (at, note) in notes.iter().enumerate() {
        if let NodeValue::FootnoteDefinition(d) = &note.data().value {
            named.entry(d.name.clone()).or_insert(at);
        }
    }
    let (mut order, mut seen, mut totals) = (Vec::new(), HashSet::new(), HashMap::new());
    walk(root, &named, &mut order, &mut seen, &mut totals);
    let mut walked = 0;
    while let Some(&at) = order.get(walked) {
        walk(notes[at], &named, &mut order, &mut seen, &mut totals);
        walked += 1;
    }
    let mut by_note: HashMap<Spot, Vec<&Table>> = HashMap::new();
    let (mut rows, mut breaks) = (Vec::new(), 0);
    for table in found {
        match table.footnote {
            None => count(&mut rows, &mut breaks, table, columns(table)),
            Some(note) => by_note.entry(note).or_default().push(table),
        }
    }
    for at in order {
        for table in by_note.remove(&spot(notes[at])).unwrap_or_default() {
            count(&mut rows, &mut breaks, table, columns(table));
        }
    }
    for table in by_note.into_values().flatten() {
        rows.extend(table.rows.iter().map(|row| (table, row)));
    }
    (rows, totals)
}

fn narrowed(
    probe: &[Entry<'_>],
    written: &[&str],
    table: &Table,
) -> Option<(Entry<'static>, Vec<Entry<'static>>)> {
    if table
        .rows
        .first()
        .is_some_and(|row| row.at != table.header + 2)
    {
        return None;
    }
    let (line, delimiter) = (probe[table.header].line, probe[table.header + 1].line);
    let (content, eol) = split_eol(written[line]);
    let start = table.column.checked_sub(1)?;
    let prefix = content.get(..start)?;
    let found = referring(content.get(start..)?, 0..table.columns);
    let (rest, below) = split_eol(written[delimiter]);
    let indent = rest
        .find(|c: char| !matches!(c, '>' | ' ' | '\t'))
        .unwrap_or(rest.len());
    let below = if below.is_empty() && !found.is_empty() {
        "\n"
    } else {
        below
    };
    let header = Entry {
        line,
        kind: Kind::Written,
        text: Cow::Owned(format!("{prefix}a|{eol}")),
    };
    let mut lower = vec![Entry {
        line: delimiter,
        kind: Kind::Written,
        text: Cow::Owned(format!("{}|-|{below}", &rest[..indent])),
    }];
    lower.extend(copies(
        delimiter,
        Kind::Header,
        &rest[..indent],
        &found,
        below,
        1,
    ));
    Some((header, lower))
}

fn rebuild<'b>(
    probe: &mut Vec<Entry<'b>>,
    mut edits: BTreeMap<usize, Vec<Entry<'b>>>,
    fit: usize,
) -> usize {
    if edits.is_empty() {
        return fit;
    }
    let mut moved = 0;
    for (at, entry) in std::mem::take(probe).into_iter().enumerate() {
        match edits.remove(&at) {
            Some(replaced) => probe.extend(replaced),
            None => probe.push(entry),
        }
        if at + 1 == fit {
            moved = probe.len();
        }
    }
    moved
}

fn restored<'b>(
    probe: &[Entry<'b>],
    written: &[&'b str],
    headers: &[usize],
    unsplit: &BTreeSet<usize>,
) -> BTreeMap<usize, Vec<Entry<'b>>> {
    let mut edits: BTreeMap<usize, Vec<Entry<'b>>> = probe
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == Kind::Cell && unsplit.contains(&e.line))
        .map(|(at, _)| (at, Vec::new()))
        .collect();
    for &header in headers {
        let at = probe.partition_point(|e| e.line < header);
        edits.insert(at, vec![written_entry(written, header)]);
        edits.insert(at + 1, vec![written_entry(written, header + 1)]);
        for (copy, _) in probe
            .iter()
            .enumerate()
            .skip(at + 2)
            .take_while(|(_, e)| e.kind == Kind::Header && e.line == header + 1)
        {
            edits.insert(copy, Vec::new());
        }
    }
    edits
}

fn unsplit(
    split: &mut BTreeMap<usize, usize>,
    broken: &[usize],
    gone: &BTreeSet<usize>,
) -> BTreeSet<usize> {
    let mut unsplit = BTreeSet::new();
    split.retain(|line, header| {
        let kept = !broken.contains(header);
        if !kept && !gone.contains(line) {
            unsplit.insert(*line);
        }
        kept
    });
    unsplit
}

fn narrowings<'b>(
    probe: &[Entry<'b>],
    written: &[&str],
    found: &[Table],
    wide: &mut BTreeSet<usize>,
    narrow: &mut BTreeMap<usize, usize>,
) -> BTreeMap<usize, Vec<Entry<'b>>> {
    let mut edits = BTreeMap::new();
    for table in found {
        let header = probe[table.header].line;
        if table.columns == 1 || wide.contains(&header) || narrow.contains_key(&header) {
            continue;
        }
        if let Some((upper, lower)) = narrowed(probe, written, table) {
            edits.insert(table.header, vec![upper]);
            edits.insert(table.header + 1, lower);
            narrow.insert(header, table.columns);
        } else {
            wide.insert(header);
        }
    }
    edits
}

fn split_rows<'b>(
    probe: &[Entry<'b>],
    written: &[&'b str],
    (found, dropping): (&[Table], &HashSet<usize>),
    narrow: &BTreeMap<usize, usize>,
    split: &mut BTreeMap<usize, usize>,
    edits: &mut BTreeMap<usize, Vec<Entry<'b>>>,
) {
    for table in found {
        let header = probe[table.header].line;
        let Some(&columns) = narrow.get(&header) else {
            continue;
        };
        for row in &table.rows {
            let line = probe[row.at].line;
            if dropping.contains(&row.at) || split.insert(line, header).is_some() {
                continue;
            }
            if let Some(entries) = split_row(written, row, line, columns) {
                edits.insert(row.at, entries);
            }
        }
    }
}

fn split_row<'b>(
    written: &[&'b str],
    row: &Row,
    line: usize,
    columns: usize,
) -> Option<Vec<Entry<'b>>> {
    let (content, eol) = split_eol(written[line]);
    let start = row.column - 1;
    let found = referring(&content[start..], 1..columns);
    if found.is_empty() {
        return None;
    }
    let text = if eol.is_empty() {
        Cow::Owned(format!("{content}\n"))
    } else {
        Cow::Borrowed(written[line])
    };
    let mut entries = vec![Entry {
        line,
        kind: Kind::Written,
        text,
    }];
    entries.extend(copies(line, Kind::Cell, &content[..start], &found, eol, 1));
    Some(entries)
}

fn dropped_row<'b>(
    written: &[&str],
    row: &Row,
    line: usize,
    columns: usize,
    narrowed: bool,
    split: bool,
) -> Vec<Entry<'b>> {
    let (content, eol) = split_eol(written[line]);
    let start = row.column - 1;
    let first = if split { 1 } else { columns };
    let found = referring(&content[start..], 0..first);
    let width = if narrowed { 1 } else { columns };
    copies(line, Kind::Row, &content[..start], &found, eol, width)
}

fn joined(entries: &[Entry<'_>]) -> String {
    let mut text = String::new();
    for entry in entries {
        if text.ends_with('\r') && entry.text.starts_with('\n') {
            text.pop();
            text.push('\n');
        }
        text.push_str(&entry.text);
    }
    text
}

struct Dropped {
    lines: BTreeSet<usize>,
    totals: HashMap<String, u32>,
}

fn dropped_lines(body: &str, options: &Options) -> Dropped {
    let written: Vec<&str> = lines(body).map(|l| &body[l.start..l.end]).collect();
    let mut probe: Vec<Entry<'_>> = (0..written.len())
        .map(|line| written_entry(&written, line))
        .collect();
    let mut narrow: BTreeMap<usize, usize> = BTreeMap::new();
    let mut wide = BTreeSet::new();
    let mut gone = BTreeSet::new();
    let mut split: BTreeMap<usize, usize> = BTreeMap::new();
    let (mut fit, mut step, mut kept, mut bounded) = (0, FIRST_STEP, 0, true);
    loop {
        let take = (fit + step).min(probe.len());
        let text = joined(&probe[..take]);
        let arena = Arena::new();
        let limit = if bounded {
            kept + PROBE_MARGIN
        } else {
            usize::MAX
        };
        let Some(root) = parsed(&arena, &text, options, limit) else {
            if step == 1 {
                bounded = false;
            } else {
                step /= 2;
            }
            continue;
        };
        bounded = true;
        let found = tables(root, &probe);
        let headers: BTreeSet<usize> = found.iter().map(|t| probe[t.header].line).collect();
        let broken: Vec<usize> = narrow
            .range(..probe[take - 1].line)
            .map(|(&header, _)| header)
            .filter(|header| !headers.contains(header))
            .collect();
        if !broken.is_empty() {
            for header in &broken {
                narrow.remove(header);
                wide.insert(*header);
            }
            let unsplit = unsplit(&mut split, &broken, &gone);
            let edits = restored(&probe, &written, &broken, &unsplit);
            fit = rebuild(&mut probe, edits, fit);
            continue;
        }
        let mut edits = narrowings(&probe, &written, &found, &mut wide, &mut narrow);
        let columns = |t: &Table| {
            narrow
                .get(&probe[t.header].line)
                .copied()
                .unwrap_or(t.columns)
        };
        let mut rows = droppable(&found, columns);
        let dropping: HashSet<usize> = rows.iter().map(|(_, row)| row.at).collect();
        let split_found = (&found[..], &dropping);
        split_rows(
            &probe,
            &written,
            split_found,
            &narrow,
            &mut split,
            &mut edits,
        );
        if rows.is_empty() && edits.is_empty() && take == probe.len() {
            let (more, totals) = ordered(root, &found, columns);
            if more.is_empty() {
                return Dropped {
                    lines: gone,
                    totals,
                };
            }
            rows = more;
        }
        let changed = !rows.is_empty() || !edits.is_empty();
        for (table, row) in rows {
            let line = probe[row.at].line;
            let narrowed = narrow.contains_key(&probe[table.header].line);
            let split = split.contains_key(&line);
            let copied = dropped_row(&written, row, line, columns(table), narrowed, split);
            edits.insert(row.at, copied);
            gone.insert(line);
        }
        if let Some(&first) = edits.keys().next()
            && first > fit
        {
            kept = root
                .descendants()
                .filter(|n| n.data().sourcepos.start.line <= first)
                .count();
            fit = first;
        }
        fit = rebuild(&mut probe, edits, fit);
        step = step.saturating_mul(2);
        if !changed {
            (fit, kept) = (take, arena.len());
        }
    }
}

fn without_lines(body: &str, dropped: &BTreeSet<usize>) -> String {
    let mut out = String::with_capacity(body.len());
    let (mut pad, mut eol) = (0, "");
    for (at, line) in lines(body).enumerate() {
        if dropped.contains(&at) {
            pad += line.end - line.start;
            continue;
        }
        out.extend(std::iter::repeat_n(' ', pad));
        out.push_str(if pad > 0 && eol == "\r" { "\n" } else { eol });
        out.push_str(&body[line.start..line.content]);
        (pad, eol) = (0, &body[line.content..line.end]);
    }
    out.extend(std::iter::repeat_n(' ', pad));
    out.push_str(eol);
    out
}

fn format<'a>(root: &'a AstNode<'a>, options: &Options) -> String {
    let mut html = String::new();
    if comrak::format_html(root, options, &mut html).is_err() {
        html.clear();
    }
    html
}

/// The HTML that comrak renders for `body`, except that a body of more than 50 000 Markdown
/// nodes first loses each table row that comes after 400 line breaks of tables in the order
/// they render: the main text first, then each footnote in the order of its first reference.
/// Such a row only adds to what follows the 200 characters that a short description keeps, as
/// every row and cell of a table ends a line, and a footnote that no reference reaches does not
/// render. Each footnote still links back to every reference to it, those in dropped rows too.
/// The rows are found in parses of growing prefixes of the body, each stopped at 50 000 nodes
/// more than the part it last found settled, with the header and delimiter row of each table
/// found cut to one column while it stays a table, as a line is a row whatever the number of
/// columns, and each cell that names a footnote kept as a row of its own. Until the whole body
/// fits, a row of a footnote counts only the main text and its own footnote. The dropped bytes
/// become spaces at the end of the line before them, so the body keeps the length that bounds
/// comrak's reference expansion.
pub(super) fn html(body: &str, options: &Options) -> String {
    {
        let arena = Arena::new();
        if let Some(root) = parsed(&arena, body, options, DIRECT_LIMIT) {
            return format(root, options);
        }
    }
    let mut listed = options.clone();
    listed.parse.leave_footnote_definitions = true;
    let dropped = dropped_lines(body, &listed);
    let kept = without_lines(body, &dropped.lines);
    let arena = Arena::new();
    let root = comrak::parse_document(&arena, &kept, options);
    for node in root.children() {
        if let NodeValue::FootnoteDefinition(d) = &mut node.data_mut().value
            && let Some(&total) = dropped.totals.get(&d.name)
        {
            d.total_references = total;
        }
    }
    format(root, options)
}
