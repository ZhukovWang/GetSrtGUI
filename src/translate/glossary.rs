use serde_json::Value;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlossaryEntry {
    pub source: String,
    pub target: String,
    pub note: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Glossary {
    pub entries: Vec<GlossaryEntry>,
    pub warnings: Vec<String>,
}

impl Glossary {
    pub fn merge(&mut self, other: Vec<GlossaryEntry>) {
        for entry in other {
            let source = entry.source.trim();
            let target = entry.target.trim();
            if source.is_empty() || target.is_empty() {
                continue;
            }
            if self
                .entries
                .iter()
                .any(|existing| existing.source.eq_ignore_ascii_case(source))
            {
                continue;
            }
            self.entries.push(GlossaryEntry {
                source: source.to_owned(),
                target: target.to_owned(),
                note: entry.note.trim().to_owned(),
            });
        }
    }

    pub fn relevant(&self, texts: &[String], limit: usize) -> Vec<GlossaryEntry> {
        let haystack = texts.join("\n").to_lowercase();
        let mut matched = self
            .entries
            .iter()
            .filter(|entry| haystack.contains(&entry.source.to_lowercase()))
            .take(limit)
            .cloned()
            .collect::<Vec<_>>();
        if matched.is_empty() {
            matched = self.entries.iter().take(limit).cloned().collect();
        }
        matched
    }
}

/// Load a user glossary. Accepts JSON arrays/objects and a simple text format
/// with one `source = target` or `source<TAB>target` mapping per line.
pub fn load(path: Option<&Path>) -> Glossary {
    let Some(path) = path else {
        return Glossary::default();
    };
    if path.as_os_str().is_empty() {
        return Glossary::default();
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Glossary {
                entries: Vec::new(),
                warnings: vec![format!("无法读取术语表 {}：{error}", path.display())],
            };
        }
    };
    let text = decode_text(&bytes);
    match parse_json(&text) {
        Ok(entries) => Glossary {
            entries,
            warnings: Vec::new(),
        },
        Err(json_error) => match parse_lines(&text) {
            Ok(entries) if !entries.is_empty() => Glossary {
                entries,
                warnings: Vec::new(),
            },
            _ => Glossary {
                entries: Vec::new(),
                warnings: vec![format!(
                    "术语表 {} 格式无效：{}",
                    path.display(),
                    json_error
                )],
            },
        },
    }
}

pub fn parse_json(text: &str) -> Result<Vec<GlossaryEntry>, String> {
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| error.to_string())?;
    let items = match &value {
        Value::Array(items) => items.as_slice(),
        Value::Object(map) => map
            .get("glossary")
            .or_else(|| map.get("terms"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .ok_or_else(|| "JSON 对象需要包含 glossary 或 terms 数组".to_owned())?,
        _ => return Err("术语表必须是数组或包含 glossary 数组的对象".to_owned()),
    };
    let mut entries = Vec::new();
    for item in items {
        let entry = match item {
            Value::String(text) => parse_mapping_line(text),
            Value::Object(map) => {
                let source = map
                    .get("source")
                    .or_else(|| map.get("src"))
                    .or_else(|| map.get("term"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let target = map
                    .get("target")
                    .or_else(|| map.get("dst"))
                    .or_else(|| map.get("translation"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let note = map.get("note").and_then(Value::as_str).unwrap_or_default();
                Some(GlossaryEntry {
                    source: source.trim().to_owned(),
                    target: target.trim().to_owned(),
                    note: note.trim().to_owned(),
                })
            }
            _ => None,
        };
        if let Some(entry) = entry
            && !entry.source.is_empty()
            && !entry.target.is_empty()
        {
            entries.push(entry);
        }
    }
    if entries.is_empty() {
        return Err("没有找到有效的 source → target 条目".to_owned());
    }
    Ok(entries)
}

fn parse_lines(text: &str) -> Result<Vec<GlossaryEntry>, String> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        if let Some(entry) = parse_mapping_line(line) {
            entries.push(entry);
        }
    }
    Ok(entries)
}

fn parse_mapping_line(line: &str) -> Option<GlossaryEntry> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let (source, target) = if let Some((source, target)) = line.split_once("=>") {
        (source, target)
    } else if let Some((source, target)) = line.split_once('=') {
        (source, target)
    } else if let Some((source, target)) = line.split_once('\t') {
        (source, target)
    } else {
        return None;
    };
    let source = source.trim().trim_matches('"');
    let target = target.trim().trim_matches('"');
    if source.is_empty() || target.is_empty() {
        return None;
    }
    Some(GlossaryEntry {
        source: source.to_owned(),
        target: target.to_owned(),
        note: String::new(),
    })
}

fn decode_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.trim_start_matches('\u{feff}').to_owned(),
        Err(_) => {
            let encoding = encoding_rs::Encoding::for_bom(bytes)
                .map(|(encoding, _)| encoding)
                .unwrap_or(encoding_rs::GB18030);
            let (text, _, _) = encoding.decode(bytes);
            text.trim_start_matches('\u{feff}').to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn parses_json_array_and_object() {
        let array = parse_json(r#"[{"source":"Neo","target":"尼奥"}]"#).expect("array");
        assert_eq!(array[0].target, "尼奥");

        let object =
            parse_json(r#"{"glossary":[{"term":"Matrix","translation":"矩阵"}]}"#).expect("object");
        assert_eq!(object[0].source, "Matrix");
    }

    #[test]
    fn parses_text_mapping_lines() {
        let entries = parse_lines("Neo = 尼奥\n# comment\nMorpheus\t墨菲斯\n").expect("lines");

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].source, "Morpheus");
    }

    #[test]
    fn merges_without_overwriting_user_entries() {
        let mut glossary = Glossary {
            entries: vec![GlossaryEntry {
                source: "Neo".to_owned(),
                target: "尼奥".to_owned(),
                note: String::new(),
            }],
            warnings: Vec::new(),
        };

        glossary.merge(vec![
            GlossaryEntry {
                source: "neo".to_owned(),
                target: "安德森".to_owned(),
                note: String::new(),
            },
            GlossaryEntry {
                source: "Matrix".to_owned(),
                target: "矩阵".to_owned(),
                note: String::new(),
            },
        ]);

        assert_eq!(glossary.entries.len(), 2);
        assert_eq!(glossary.entries[0].target, "尼奥");
    }

    #[test]
    fn relevant_prefers_terms_in_batch_then_falls_back() {
        let glossary = Glossary {
            entries: vec![
                GlossaryEntry {
                    source: "Neo".to_owned(),
                    target: "尼奥".to_owned(),
                    note: String::new(),
                },
                GlossaryEntry {
                    source: "Zion".to_owned(),
                    target: "锡安".to_owned(),
                    note: String::new(),
                },
            ],
            warnings: Vec::new(),
        };

        assert_eq!(
            glossary.relevant(&["Neo is here".to_owned()], 10)[0].source,
            "Neo"
        );
        assert_eq!(glossary.relevant(&["nothing".to_owned()], 10).len(), 2);
    }

    #[test]
    fn loads_text_glossary_from_disk() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("terms.txt");
        fs::write(&path, "Neo = 尼奥\n").expect("glossary fixture");

        let glossary = load(Some(&path));

        assert!(glossary.warnings.is_empty());
        assert_eq!(glossary.entries[0].target, "尼奥");
    }
}
