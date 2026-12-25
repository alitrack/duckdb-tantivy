//! The tokenizer name travels with the Tantivy schema, including after a copy.
use super::*;
use aho_corasick::AhoCorasick;
use std::collections::BTreeSet;

const MIXED: &str = "vgi_zh_v2:";
const PREFIX: &str = "vgi_zh_v1:";

fn invalid(reason: &str) -> SearchError {
    SearchError::BadQuery(format!("user_terms: {reason}"))
}

pub(super) fn compile(raw: &str, lang: &Lang) -> Result<(String, TextAnalyzer)> {
    if raw.is_empty() {
        return Ok((ANALYZER.into(), analyzer_for(lang)));
    }
    if !matches!(lang, Lang::Chinese) {
        return Err(invalid("requires Chinese"));
    }
    if raw.len() > 32768 {
        return Err(invalid("maximum 32768 UTF-8 bytes"));
    }
    let mut terms = BTreeSet::new();
    for word in raw.split(',') {
        let word = nfc(word.trim()).to_ascii_lowercase();
        let han = |c| matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}');
        if !(2..=13).contains(&word.chars().count())
            || !word.chars().any(han)
            || !word.chars().all(|c| han(c) || c.is_ascii_alphanumeric())
        {
            return Err(invalid(
                "expected 2-13 Han/ASCII alphanumeric characters including a Han character",
            ));
        }
        if !terms.insert(word) {
            return Err(invalid("duplicate term"));
        }
        if terms.len() > 1024 {
            return Err(invalid("maximum 1024 terms"));
        }
    }
    let terms: Vec<_> = terms.into_iter().collect();
    let canonical = terms.join(",");
    if canonical.len() > 32768 {
        return Err(invalid("normalized terms exceed 32768 UTF-8 bytes"));
    }
    let mixed = canonical.bytes().any(|b| b.is_ascii_alphanumeric());
    let prefix = if mixed { MIXED } else { PREFIX };
    let matcher = AhoCorasick::builder()
        .ascii_case_insensitive(mixed)
        .build(&terms)
        .map_err(|e| invalid(&e.to_string()))?;
    let mut tokenizer = JiebaTokenizer::new();
    tokenizer.terms = Some(matcher);
    Ok((format!("{prefix}{canonical}"), chinese_pipeline(tokenizer)))
}

pub(super) fn restore(index: &Index, lang: &Lang) -> Result<()> {
    let schema = index.schema();
    let body = schema
        .get_field("body")
        .map_err(|e| SearchError::Internal(e.to_string()))?;
    let tantivy::schema::FieldType::Str(opts) = schema.get_field_entry(body).field_type() else {
        return Err(invalid("invalid body field"));
    };
    let name = opts
        .get_indexing_options()
        .ok_or_else(|| invalid("body is not indexed"))?
        .tokenizer();
    let raw = if name == ANALYZER {
        ""
    } else {
        name.strip_prefix(PREFIX)
            .or_else(|| name.strip_prefix(MIXED))
            .ok_or_else(|| invalid("unknown tokenizer version"))?
    };
    let (key, analyzer) = compile(raw, lang)?;
    if key != name {
        return Err(invalid("noncanonical tokenizer"));
    }
    index.tokenizers().register(name, analyzer);
    Ok(())
}

pub(super) fn cut<'a>(jieba: &Jieba, matcher: &AhoCorasick, text: &'a str) -> Vec<&'a str> {
    let mut words = Vec::new();
    let mut start = 0;
    // Matches arrive by end offset. Keep only the longest valid match for
    // each start until no longer candidate can arrive (at most 39 bytes).
    // Filtering after leftmost-longest would lose 阳性 inside XHER2阳性.
    let mut pending = std::collections::BTreeMap::<usize, usize>::new();
    let bytes = text.as_bytes();
    let ident = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let mut emit = |from: usize, to: usize| {
        if from >= start {
            if from > start {
                words.extend(jieba.cut(&text[start..from], true));
            }
            words.push(&text[from..to]);
            start = to;
        }
    };
    for m in matcher.find_overlapping_iter(text) {
        let (a, b) = (m.start(), m.end());
        while pending
            .first_key_value()
            .is_some_and(|(&i, _)| i + matcher.max_pattern_len() < b)
        {
            if let Some((from, to)) = pending.pop_first() {
                emit(from, to);
            }
        }
        if (bytes[a].is_ascii() && a > 0 && ident(&bytes[a - 1]))
            || (bytes[b - 1].is_ascii() && bytes.get(b).is_some_and(ident))
        {
            continue;
        }
        pending.insert(a, b);
    }
    for (from, to) in pending {
        emit(from, to);
    }
    if start < text.len() {
        words.extend(jieba.cut(&text[start..], true));
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_and_canonical_form() {
        let valid = |s: &str| compile(s, &Lang::Chinese).is_ok();
        for bad in [
            " ",
            "单",
            "甲乙,",
            "甲乙, 甲乙",
            "ABC",
            "甲 乙",
            &"甲".repeat(14),
        ] {
            assert!(!valid(bad), "{bad}");
        }
        assert!(valid(&"甲".repeat(13)));
        let padded = format!("甲乙{}", " ".repeat(32768 - "甲乙".len()));
        assert!(valid(&padded));
        assert!(!valid(&format!("{padded} ")));
        let words = (0..1024)
            .map(|i| format!("甲{}", char::from_u32(0x4e00 + i).unwrap()))
            .collect::<Vec<_>>()
            .join(",");
        assert!(valid(&words));
        assert!(!valid(&format!("{words},疾病")));
        assert_eq!(
            compile("甲乙,疾病", &Lang::Chinese).unwrap().0,
            compile(" 疾病 ,甲乙", &Lang::Chinese).unwrap().0
        );
    }

    #[test]
    fn mixed_boundaries_and_fallback() {
        let (key, a) = compile("HER2阳性,阳性,乙肝2,乙肝", &Lang::Chinese).unwrap();
        assert!(key.starts_with(MIXED));
        assert!(compile("HER2阳性,her2阳性", &Lang::Chinese).is_err());
        assert_eq!(
            run_analyzer(a.clone(), "Her2阳性乙肝2"),
            ["her2阳性", "乙肝2"]
        );
        for sample in ["XHER2阳性", "_HER2阳性", "乙肝20", "乙肝2_X"] {
            let got = run_analyzer(a.clone(), sample);
            assert!(!got.iter().any(|t| t == "her2阳性" || t == "乙肝2"));
            assert!(got.iter().any(|t| t == "阳性" || t == "乙肝"));
        }
    }

    #[test]
    fn longest_and_offsets() {
        let (_, mut a) = compile("非小细胞,肺癌,非小细胞肺癌,癌症", &Lang::Chinese).unwrap();
        let text = "A非小细胞肺癌症，肺癌";
        let mut got = Vec::new();
        a.token_stream(text).process(&mut |t: &Token| {
            assert_eq!(text[t.offset_from..t.offset_to].to_lowercase(), t.text);
            got.push(t.text.clone());
        });
        assert_eq!(got, ["a", "非小细胞肺癌", "症", "肺癌"]);
    }
}
