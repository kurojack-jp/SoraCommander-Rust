//! Unified diff with the Python reference's matching and hunk semantics.
use super::{BoundaryResult, ReadRoots, lines_with_endings};
use serde_json::{Value, json};
use std::collections::HashMap;

const FILE_CAP: usize = 32768;
const DIFF_CHARS: usize = 16384;
const WORK_BUDGET: usize = 8_000_000;

#[derive(Clone, Copy)]
struct Block {
    a: usize,
    b: usize,
    size: usize,
}

struct Matcher<'a> {
    a: &'a [&'a str],
    b: &'a [&'a str],
    by_line: HashMap<&'a str, Vec<usize>>,
    remaining: usize,
}

impl<'a> Matcher<'a> {
    fn new(a: &'a [&'a str], b: &'a [&'a str]) -> Self {
        let mut by_line: HashMap<_, Vec<_>> = HashMap::new();
        for (i, line) in b.iter().enumerate() {
            by_line.entry(*line).or_default().push(i);
        }
        if b.len() >= 200 {
            let threshold = b.len() / 100 + 1;
            by_line.retain(|_, indices| indices.len() <= threshold);
        }
        Self { a, b, by_line, remaining: WORK_BUDGET }
    }

    fn spend(remaining: &mut usize) -> BoundaryResult<()> {
        *remaining = remaining.checked_sub(1).ok_or("Diff alignment budget exceeded.")?;
        Ok(())
    }

    fn longest(&mut self, alo: usize, ahi: usize, blo: usize, bhi: usize) -> BoundaryResult<Block> {
        let mut best = Block { a: alo, b: blo, size: 0 };
        let mut prev = HashMap::<usize, usize>::new();
        let mut curr = HashMap::<usize, usize>::new();
        for i in alo..ahi {
            Self::spend(&mut self.remaining)?;
            curr.clear();
            if let Some(indices) = self.by_line.get(self.a[i]) {
                let first = indices.partition_point(|&index| index < blo);
                for &j in indices[first..].iter().take_while(|&&index| index < bhi) {
                    Self::spend(&mut self.remaining)?;
                    let size = j.checked_sub(1).and_then(|k| prev.get(&k)).copied().unwrap_or(0) + 1;
                    curr.insert(j, size);
                    // Traversal in ascending order keeps the earliest A/B on ties.
                    if size > best.size {
                        best = Block { a: i + 1 - size, b: j + 1 - size, size };
                    }
                }
            }
            std::mem::swap(&mut prev, &mut curr);
        }
        // Popular lines cannot anchor a match but can extend it. No user junk predicate.
        while best.a > alo && best.b > blo && self.a[best.a - 1] == self.b[best.b - 1] {
            Self::spend(&mut self.remaining)?;
            best.a -= 1;
            best.b -= 1;
            best.size += 1;
        }
        while best.a + best.size < ahi && best.b + best.size < bhi
            && self.a[best.a + best.size] == self.b[best.b + best.size]
        {
            Self::spend(&mut self.remaining)?;
            best.size += 1;
        }
        Ok(best)
    }

    fn blocks(&mut self) -> BoundaryResult<Vec<Block>> {
        let mut queue = vec![(0, self.a.len(), 0, self.b.len())];
        let mut matches = Vec::new();
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            let best = self.longest(alo, ahi, blo, bhi)?;
            if best.size == 0 {
                continue;
            }
            if alo < best.a && blo < best.b {
                queue.push((alo, best.a, blo, best.b));
            }
            if best.a + best.size < ahi && best.b + best.size < bhi {
                queue.push((best.a + best.size, ahi, best.b + best.size, bhi));
            }
            matches.push(best);
        }
        matches.sort_unstable_by_key(|block| (block.a, block.b));
        let mut merged: Vec<Block> = Vec::new();
        for block in matches {
            if let Some(last) = merged.last_mut() {
                if last.a + last.size == block.a && last.b + last.size == block.b {
                    last.size += block.size;
                    continue;
                }
            }
            merged.push(block);
        }
        merged.push(Block { a: self.a.len(), b: self.b.len(), size: 0 });
        Ok(merged)
    }
}

#[derive(Clone, Copy)]
struct Span {
    equal: bool,
    alo: usize,
    ahi: usize,
    blo: usize,
    bhi: usize,
}

fn spans(a: &[&str], b: &[&str]) -> BoundaryResult<Vec<Span>> {
    let mut spans = Vec::new();
    let (mut ai, mut bi) = (0, 0);
    for block in Matcher::new(a, b).blocks()? {
        if ai < block.a || bi < block.b {
            spans.push(Span { equal: false, alo: ai, ahi: block.a, blo: bi, bhi: block.b });
        }
        ai = block.a + block.size;
        bi = block.b + block.size;
        if block.size != 0 {
            spans.push(Span { equal: true, alo: block.a, ahi: ai, blo: block.b, bhi: bi });
        }
    }
    Ok(spans)
}

fn range(lo: usize, hi: usize) -> String {
    match hi - lo {
        0 => format!("{lo},0"),
        1 => (lo + 1).to_string(),
        count => format!("{},{count}", lo + 1),
    }
}

pub(super) struct Output {
    pub(super) body: String,
    header: &'static str,
    remaining: usize,
    pub(super) truncated: bool,
}

impl Output {
    fn add(&mut self, value: &str) {
        if self.truncated {
            return;
        }
        if let Some((cut, _)) = value.char_indices().nth(self.remaining) {
            self.body.push_str(&value[..cut]);
            self.remaining = 0;
            self.truncated = true;
        } else {
            self.remaining -= value.chars().count();
            self.body.push_str(value);
        }
    }

    fn hunk(&mut self, group: &[Span], a: &[&str], b: &[&str]) {
        if !group.iter().any(|span| !span.equal) {
            return;
        }
        if self.body.is_empty() {
            self.add(self.header);
        }
        let first = group[0];
        let last = group[group.len() - 1];
        self.add(&format!("@@ -{} +{} @@\n", range(first.alo, last.ahi), range(first.blo, last.bhi)));
        for span in group {
            for line in &a[span.alo..span.ahi] {
                self.add(if span.equal { " " } else { "-" });
                self.add(line);
            }
            if !span.equal {
                for line in &b[span.blo..span.bhi] {
                    self.add("+");
                    self.add(line);
                }
            }
        }
    }
}

pub(super) fn unified(
    before: &str, after: &str, context: usize, header: &'static str, limit: usize,
) -> BoundaryResult<Output> {
    let mut result = Output { body: String::new(), header, remaining: limit, truncated: false };
    if before == after {
        return Ok(result);
    }
    let a: Vec<_> = lines_with_endings(before).collect();
    let b: Vec<_> = lines_with_endings(after).collect();
    let mut spans = spans(&a, &b)?;
    if let Some(first) = spans.first_mut().filter(|span| span.equal) {
        first.alo = first.alo.max(first.ahi.saturating_sub(context));
        first.blo = first.blo.max(first.bhi.saturating_sub(context));
    }
    if let Some(last) = spans.last_mut().filter(|span| span.equal) {
        last.ahi = last.ahi.min(last.alo + context);
        last.bhi = last.bhi.min(last.blo + context);
    }
    let mut group = Vec::new();
    for mut span in spans {
        if span.equal && span.ahi - span.alo > 2 * context {
            group.push(Span { ahi: span.alo + context, bhi: span.blo + context, ..span });
            result.hunk(&group, &a, &b);
            group.clear();
            span.alo = span.ahi - context;
            span.blo = span.bhi - context;
        }
        group.push(span);
    }
    result.hunk(&group, &a, &b);
    Ok(result)
}

impl ReadRoots {
    pub fn compare_text_files(&self, before_path: &str, after_path: &str, context: usize)
        -> BoundaryResult<Value>
    {
        if before_path.is_empty() || after_path.is_empty() || context > 8 {
            return Err("Invalid diff request.");
        }
        let before = self.read_text(before_path, FILE_CAP)?;
        let after = self.read_text(after_path, FILE_CAP)?;
        let before_text = before["content"].as_str().ok_or("Diff input unavailable.")?;
        let after_text = after["content"].as_str().ok_or("Diff input unavailable.")?;
        let display = unified(before_text, after_text, context, "--- before\n+++ after\n", DIFF_CHARS)?;
        Ok(json!({
            "before_sha256": before["sha256"], "after_sha256": after["sha256"],
            "changed": before["sha256"] != after["sha256"],
            "diff": display.body, "diff_truncated": display.truncated
        }))
    }
}
