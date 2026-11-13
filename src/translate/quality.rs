use crate::llm::{CompletionRequest, Llm, LlmError};
use crate::settings::TranslationConfig;
use crate::translate::glossary::GlossaryEntry;
use crate::translate::json;
use crate::translate::prompt;
use serde::{Deserialize, Serialize};
use std::sync::atomic::AtomicBool;

pub enum QualityError {
    Cancelled,
    Failed(String),
}

impl From<LlmError> for QualityError {
    fn from(error: LlmError) -> Self {
        if error.is_cancelled() {
            Self::Cancelled
        } else {
            Self::Failed(error.to_string())
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewIssue {
    pub index: usize,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub suggestion: String,
}

pub struct ReviewOutcome {
    pub translations: Vec<String>,
    pub issues: Vec<ReviewIssue>,
    pub warning: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub fn polish_batch(
    llm: &dyn Llm,
    sources: &[String],
    translations: &[String],
    glossary: &[GlossaryEntry],
    context: &[(String, String)],
    following: &[String],
    notes: &str,
    config: &TranslationConfig,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<String>, QualityError> {
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let text = llm
        .complete(CompletionRequest {
            system: &prompt::polisher_system(&config.target_language),
            user: &prompt::polisher_user(
                sources,
                translations,
                glossary,
                context,
                following,
                notes,
            ),
            operation: "subtitle.polish",
            json_mode: true,
            temperature: 0.2,
            max_tokens: config.max_output_tokens,
            cancel,
        })
        .map_err(QualityError::from)?;
    let value = json::parse_loose(&text).map_err(QualityError::Failed)?;
    let polished = json::parse_translation_array(&value).map_err(QualityError::Failed)?;
    if polished.len() != sources.len() {
        return Err(QualityError::Failed(format!(
            "润色条数不一致：期望 {}，实际 {}",
            sources.len(),
            polished.len()
        )));
    }
    Ok(polished)
}

pub fn review_and_repair(
    llm: &dyn Llm,
    sources: &[String],
    translations: &[String],
    glossary: &[GlossaryEntry],
    notes: &str,
    config: &TranslationConfig,
    cancel: Option<&AtomicBool>,
) -> Result<ReviewOutcome, QualityError> {
    if sources.is_empty() {
        return Ok(ReviewOutcome {
            translations: Vec::new(),
            issues: Vec::new(),
            warning: None,
        });
    }
    let text = llm
        .complete(CompletionRequest {
            system: &prompt::reviewer_system(&config.target_language),
            user: &prompt::reviewer_user(sources, translations, glossary, notes),
            operation: "subtitle.review",
            json_mode: true,
            temperature: 0.0,
            max_tokens: config.max_output_tokens,
            cancel,
        })
        .map_err(QualityError::from)?;
    let issues = parse_review_issues(&text, sources.len()).map_err(QualityError::Failed)?;
    if issues.is_empty() {
        return Ok(ReviewOutcome {
            translations: translations.to_vec(),
            issues,
            warning: None,
        });
    }

    match repair_batch(
        llm,
        sources,
        translations,
        &issues,
        glossary,
        notes,
        config,
        cancel,
    ) {
        Ok(repaired) => Ok(ReviewOutcome {
            translations: repaired,
            issues,
            warning: None,
        }),
        Err(QualityError::Cancelled) => Err(QualityError::Cancelled),
        Err(QualityError::Failed(error)) => Ok(ReviewOutcome {
            translations: translations.to_vec(),
            issues,
            warning: Some(format!("审校发现问题的自动修正失败，保留原译文：{error}")),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn repair_batch(
    llm: &dyn Llm,
    sources: &[String],
    translations: &[String],
    issues: &[ReviewIssue],
    glossary: &[GlossaryEntry],
    notes: &str,
    config: &TranslationConfig,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<String>, QualityError> {
    let text = llm
        .complete(CompletionRequest {
            system: &prompt::repair_system(&config.target_language),
            user: &prompt::repair_user(sources, translations, issues, glossary, notes),
            operation: "subtitle.repair",
            json_mode: true,
            temperature: 0.1,
            max_tokens: config.max_output_tokens,
            cancel,
        })
        .map_err(QualityError::from)?;
    let value = json::parse_loose(&text).map_err(QualityError::Failed)?;
    let repaired = json::parse_translation_array(&value).map_err(QualityError::Failed)?;
    if repaired.len() != sources.len() {
        return Err(QualityError::Failed(format!(
            "自动修正条数不一致：期望 {}，实际 {}",
            sources.len(),
            repaired.len()
        )));
    }
    Ok(repaired)
}

pub fn parse_review_issues(text: &str, expected: usize) -> Result<Vec<ReviewIssue>, String> {
    let value = json::parse_loose(text)?;
    let object = value
        .as_object()
        .ok_or_else(|| "审校结果不是 JSON 对象".to_owned())?;
    let reviewed = object
        .get("reviewed")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "审校结果缺少 reviewed 字段".to_owned())?;
    if reviewed as usize != expected {
        return Err(format!(
            "审校结果条数不一致：期望 {expected}，实际 {reviewed}"
        ));
    }
    let items = object
        .get("issues")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "审校结果缺少 issues 数组".to_owned())?;
    let mut issues = Vec::new();
    for (position, item) in items.iter().enumerate() {
        let map = item
            .as_object()
            .ok_or_else(|| format!("第 {position} 个审校问题不是对象"))?;
        let index = map
            .get("index")
            .and_then(|value| {
                value
                    .as_u64()
                    .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
            })
            .ok_or_else(|| format!("第 {position} 个审校问题缺少有效 index"))?
            as usize;
        if index >= expected {
            return Err(format!("审校问题 index {index} 超出范围"));
        }
        let kind = map
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("issue")
            .trim();
        let kind = if kind.is_empty() { "issue" } else { kind };
        issues.push(ReviewIssue {
            index,
            kind: kind.to_owned(),
            detail: map
                .get("detail")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned(),
            suggestion: map
                .get("suggestion")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned(),
        });
        if issues.len() >= 50 {
            break;
        }
    }
    Ok(issues)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_review_issues() {
        let issues = parse_review_issues(
            r#"{"reviewed":2,"issues":[{"index":1,"type":"omission","detail":"missed a name","suggestion":"add it"}]}"#,
            2,
        )
        .expect("parse");

        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].index, 1);
        assert_eq!(issues[0].kind, "omission");
    }

    #[test]
    fn rejects_review_count_mismatch_and_out_of_range_index() {
        assert!(parse_review_issues(r#"{"reviewed":1,"issues":[]}"#, 2).is_err());
        assert!(
            parse_review_issues(r#"{"reviewed":2,"issues":[{"index":2,"type":"style"}]}"#, 2)
                .is_err()
        );
    }

    #[test]
    fn accepts_string_index() {
        let issues = parse_review_issues(
            r#"{"reviewed":1,"issues":[{"index":"0","type":"style"}]}"#,
            1,
        )
        .expect("parse");

        assert_eq!(issues[0].index, 0);
    }
}
