use serde_json::Value;

/// Parse JSON that may arrive with Markdown fences or a short prose prefix.
/// This intentionally does not synthesize missing content: if the model cut
/// off mid-array, the caller retries or splits the batch instead of accepting a
/// partial translation list.
pub fn parse_loose(text: &str) -> Result<Value, String> {
    let trimmed = text.trim().trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("模型返回了空内容".to_owned());
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return Ok(value);
    }

    let fenced = strip_code_fence(trimmed);
    if fenced != trimmed
        && let Ok(value) = serde_json::from_str::<Value>(fenced.trim())
    {
        return Ok(value);
    }

    let candidate = slice_outer_json(fenced.trim()).or_else(|| slice_outer_json(trimmed));
    if let Some(candidate) = candidate {
        if let Ok(value) = serde_json::from_str::<Value>(candidate) {
            return Ok(value);
        }
        // A single trailing comma is a common model slip. Removing it is safe:
        // it never invents missing content or completes a truncated value.
        let repaired = remove_trailing_commas(candidate);
        if repaired != candidate
            && let Ok(value) = serde_json::from_str::<Value>(&repaired)
        {
            return Ok(value);
        }
    }

    Err(format!(
        "无法解析模型返回的 JSON：{}",
        preview(trimmed, 160)
    ))
}

/// Extract an array of strings from either a bare array or an object with a
/// translation array. Empty strings are rejected because a blank subtitle is
/// almost always a truncated or refused response.
pub fn parse_translation_array(value: &Value) -> Result<Vec<String>, String> {
    let items = match value {
        Value::Array(items) => items,
        Value::Object(map) => map
            .get("translations")
            .or_else(|| map.get("translated"))
            .or_else(|| map.get("result"))
            .and_then(Value::as_array)
            .ok_or_else(|| "JSON 对象中没有 translations 数组".to_owned())?,
        _ => return Err("模型返回的 JSON 不是数组或对象".to_owned()),
    };
    let mut translations = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let text = item
            .as_str()
            .ok_or_else(|| format!("第 {index} 条译文不是字符串"))?
            .trim();
        if text.is_empty() {
            return Err(format!("第 {index} 条译文为空"));
        }
        translations.push(text.to_owned());
    }
    Ok(translations)
}

fn strip_code_fence(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return text;
    };
    let rest = rest
        .strip_prefix("json")
        .or_else(|| rest.strip_prefix("JSON"))
        .unwrap_or(rest);
    let Some(body) = rest.strip_suffix("```") else {
        return text;
    };
    body.trim()
}

fn slice_outer_json(text: &str) -> Option<&str> {
    let first_object = text.find('{');
    let first_array = text.find('[');
    let start = match (first_object, first_array) {
        (Some(object), Some(array)) => object.min(array),
        (Some(object), None) => object,
        (None, Some(array)) => array,
        (None, None) => return None,
    };
    let end = text.rfind(if text.as_bytes()[start] == b'{' {
        '}'
    } else {
        ']'
    })?;
    (end > start).then(|| &text[start..=end])
}

fn remove_trailing_commas(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    let characters = text.chars().collect::<Vec<_>>();
    for (index, character) in characters.iter().copied().enumerate() {
        if in_string {
            output.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        if character == '"' {
            in_string = true;
            output.push(character);
            continue;
        }
        if character == ',' {
            let next = characters[index + 1..]
                .iter()
                .copied()
                .find(|next| !next.is_whitespace());
            if matches!(next, Some('}' | ']')) {
                continue;
            }
        }
        output.push(character);
    }
    output
}

fn preview(text: &str, max_chars: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= max_chars {
        single_line
    } else {
        let mut output = single_line.chars().take(max_chars).collect::<String>();
        output.push('…');
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_object() {
        let value = parse_loose(r#"{"translations":["一","二"]}"#).expect("parse");

        assert_eq!(
            parse_translation_array(&value).expect("array"),
            vec!["一", "二"]
        );
    }

    #[test]
    fn parses_fenced_object_with_prose_prefix() {
        let value =
            parse_loose("Here is the result:\n```json\n{\"translations\":[\"你好\"]}\n```\nDone.")
                .expect("parse fenced");

        assert_eq!(
            parse_translation_array(&value).expect("array"),
            vec!["你好"]
        );
    }

    #[test]
    fn accepts_bare_array() {
        let value = parse_loose(r#"["一","二","三"]"#).expect("parse array");

        assert_eq!(parse_translation_array(&value).expect("array").len(), 3);
    }

    #[test]
    fn rejects_empty_or_non_string_translation() {
        let value = parse_loose(r#"{"translations":["好",""]}"#).expect("parse");
        assert!(parse_translation_array(&value).is_err());

        let value = parse_loose(r#"{"translations":["好",1]}"#).expect("parse");
        assert!(parse_translation_array(&value).is_err());
    }

    #[test]
    fn rejects_truncated_json_instead_of_repairing_content() {
        let error = parse_loose(r#"{"translations":["第一条","第二条"#).expect_err("truncated");

        assert!(error.contains("无法解析"));
    }

    #[test]
    fn repairs_a_single_trailing_comma_without_touching_strings() {
        let value = parse_loose(r#"{"translations":["你好，","再见",]}"#).expect("parse");

        assert_eq!(
            parse_translation_array(&value).expect("array"),
            vec!["你好，", "再见"]
        );
    }

    #[test]
    fn strips_markdown_fence_without_language() {
        let value = parse_loose("```\n{\"translations\":[\"好\"]}\n```").expect("parse");

        assert_eq!(parse_translation_array(&value).expect("array"), vec!["好"]);
    }
}
