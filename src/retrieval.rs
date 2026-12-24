//! Selection strategies for persistent indexes.
use super::*;
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use tantivy::query::{AllQuery, BooleanQuery, EnableScoring, Query, TermQuery};

fn err(e: impl fmt::Display) -> SearchError {
    SearchError::Internal(e.to_string())
}

// The smallest item is the worst hit. Reverse only the ID tie-break.
#[derive(PartialEq)]
struct Ranked(f32, Reverse<i64>);
impl Eq for Ranked {}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .partial_cmp(&other.0)
            .unwrap_or(Ordering::Equal)
            .then(self.1.cmp(&other.1))
    }
}

/// Keep only K scores for a single arm. In RRF every rank can affect the
/// result, so keep every match, but still read the ID from the column.
pub(super) fn scored(
    searcher: &Searcher,
    query: &dyn Query,
    limit: Option<usize>,
) -> Result<Vec<(i64, f64)>> {
    let weight = query
        .weight(EnableScoring::enabled_from_searcher(searcher))
        .map_err(err)?;
    let mut heap = BinaryHeap::new();
    let mut all = Vec::new();
    for seg in searcher.segment_readers() {
        let ids = seg.fast_fields().i64("id").map_err(err)?;
        let mut invalid = false;
        // Match TopDocs' scoring path. Boolean unions can sum f32 terms in
        // a different order in for_each, breaking ties by a single ULP.
        // Never raise the threshold: equal scores still compete by ID.
        weight
            .for_each_pruning(f32::MIN, seg, &mut |doc, score| {
                if seg.is_deleted(doc) {
                    return f32::MIN;
                }
                let Some(id) = ids.first(doc) else {
                    invalid = true;
                    return f32::MIN;
                };
                if !score.is_finite() {
                    invalid = true;
                    return f32::MIN;
                }
                if let Some(k) = limit {
                    let entry = Reverse(Ranked(score, Reverse(id)));
                    if heap.len() < k {
                        heap.push(entry);
                    } else if let Some(mut worst) = heap.peek_mut() {
                        if entry < *worst {
                            *worst = entry;
                        }
                    }
                } else {
                    all.push((id, f64::from(score)));
                }
                f32::MIN
            })
            .map_err(err)?;
        if invalid {
            return Err(err("missing fast id or invalid score"));
        }
    }
    all.extend(
        heap.into_iter()
            .map(|Reverse(Ranked(sc, Reverse(id)))| (id, f64::from(sc))),
    );
    Ok(all)
}

/// Necessary conditions only. Three grams bound the query tree even for
/// very long literals. The stored NFC text is authoritative for all matches.
pub fn literal(idx: &PersistentIndex, query: &str, k: usize) -> Result<Vec<Hit>> {
    check_text_len(query)?;
    if query.is_empty() {
        return Err(SearchError::BadQuery("empty literal".into()));
    }
    let searcher = &idx.searcher_handle;
    let schema = searcher.index().schema();
    let unsupported =
        || SearchError::BadQuery("exact requires rebuild with store_body and ngrams".into());
    let field = idx.ngram_field.ok_or_else(unsupported)?;
    if !schema.get_field_entry(idx.body_field).is_stored()
        || !(1..=5).contains(&idx.ngram_min)
        || !(idx.ngram_min..=5).contains(&idx.ngram_max)
    {
        return Err(unsupported());
    }
    let text = nfc(query);
    let n = text.chars().count().min(idx.ngram_max);
    let filter: Box<dyn Query> = if n < idx.ngram_min {
        Box::new(AllQuery)
    } else {
        // Keep three tokens, even for a multi-megabyte query.
        let last = text.chars().count() - n;
        let mut selected = std::collections::BTreeSet::new();
        let mut analyzer = ngram_analyzer(n, n);
        let mut stream = analyzer.token_stream(&text);
        let mut pos = 0;
        stream.process(&mut |token| {
            if pos == 0 || pos == last.div_ceil(2) || pos == last {
                selected.insert(token.text.clone());
            }
            pos += 1;
        });
        if pos != last + 1 {
            return Err(err("unexpected ngram count"));
        }
        let terms = selected
            .iter()
            .map(|g| {
                Box::new(TermQuery::new(
                    Term::from_field_text(field, g),
                    IndexRecordOption::Basic,
                )) as Box<dyn Query>
            })
            .collect();
        Box::new(BooleanQuery::intersection(terms))
    };
    let weight = filter
        .weight(EnableScoring::disabled_from_searcher(searcher))
        .map_err(err)?;
    let mut best = BinaryHeap::new();
    for seg in searcher.segment_readers() {
        let ids = seg.fast_fields().i64("id").map_err(err)?;
        let store = seg.get_store_reader(4).map_err(err)?;
        let mut failure = None;
        weight
            .for_each_no_score(seg, &mut |docs| {
                for &doc in docs {
                    if failure.is_some() {
                        return;
                    }
                    if seg.is_deleted(doc) {
                        continue;
                    }
                    let Some(id) = ids.first(doc) else {
                        failure = Some(err("missing fast id"));
                        return;
                    };
                    if best.len() == k && best.peek().is_some_and(|&worst| id >= worst) {
                        continue;
                    }
                    let stored: TantivyDocument = match store.get(doc) {
                        Ok(d) => d,
                        Err(e) => {
                            failure = Some(err(e));
                            return;
                        }
                    };
                    let Some(body) = stored.get_first(idx.body_field).and_then(|v| v.as_str())
                    else {
                        failure = Some(err("missing stored body"));
                        return;
                    };
                    if body.contains(&text) {
                        best.push(id);
                        if best.len() > k {
                            best.pop();
                        }
                    }
                }
            })
            .map_err(err)?;
        if let Some(e) = failure {
            return Err(e);
        }
    }
    Ok(best
        .into_sorted_vec()
        .into_iter()
        .map(|doc_id| Hit { doc_id, score: 1.0 })
        .collect())
}
