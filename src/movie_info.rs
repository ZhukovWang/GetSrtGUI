use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
const API_BASE: &str = "https://api.themoviedb.org/3";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Movie,
    Tv,
}

impl MediaType {
    fn api_path(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Tv => "tv",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Movie => "电影",
            Self::Tv => "剧集",
        }
    }

    fn from_tmdb(value: &str) -> Option<Self> {
        match value {
            "movie" => Some(Self::Movie),
            "tv" => Some(Self::Tv),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchCandidate {
    pub id: u64,
    pub title: String,
    pub original_title: String,
    pub year: String,
    pub media_type: MediaType,
    pub overview: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MovieInfo {
    pub id: u64,
    pub media_type: MediaType,
    pub title: String,
    pub original_title: String,
    pub year: String,
    pub overview: String,
    pub genres: Vec<String>,
    pub countries: Vec<String>,
    pub runtime_minutes: Option<u32>,
    pub seasons: Option<u32>,
    pub episodes: Option<u32>,
    pub directors: Vec<String>,
    pub actors: Vec<String>,
    pub rating: Option<f32>,
    pub rating_count: Option<u64>,
    pub aka: Vec<String>,
    pub tagline: String,
    pub url: String,
    pub imdb_id: Option<String>,
}

impl MovieInfo {
    pub fn summary(&self) -> String {
        let mut summary = format!("《{}》", self.title);
        if !self.original_title.trim().is_empty() && self.original_title != self.title {
            summary.push_str(self.original_title.trim());
        }
        if !self.year.trim().is_empty() {
            summary.push_str(&format!(" ({})", self.year.trim()));
        }
        summary.push_str(&format!(" · {}", self.media_type.label()));
        if let Some(rating) = self.rating {
            summary.push_str(&format!(" · TMDB {rating:.1}"));
        }
        summary
    }

    /// A readable, editable note that is also useful to the translation model.
    /// Fields are intentionally compact so the note stays within the prompt
    /// budget; the user can edit the result before saving.
    pub fn to_note(&self) -> String {
        let mut lines = Vec::new();
        lines.push(format!("【TMDB 资料】{}", self.summary()));
        if !self.genres.is_empty() {
            lines.push(format!("类型：{}", self.genres.join(" / ")));
        }
        if !self.countries.is_empty() {
            lines.push(format!("国家/地区：{}", self.countries.join(" / ")));
        }
        if let Some(runtime) = self.runtime_minutes {
            lines.push(format!("片长：{runtime} 分钟"));
        }
        if self.seasons.is_some() || self.episodes.is_some() {
            let mut parts = Vec::new();
            if let Some(seasons) = self.seasons {
                parts.push(format!("{seasons} 季"));
            }
            if let Some(episodes) = self.episodes {
                parts.push(format!("{episodes} 集"));
            }
            lines.push(format!("剧集信息：{}", parts.join(" / ")));
        }
        if !self.directors.is_empty() {
            let label = if self.media_type == MediaType::Tv {
                "主创"
            } else {
                "导演"
            };
            lines.push(format!("{label}：{}", self.directors.join("、")));
        }
        if !self.actors.is_empty() {
            let actors = self.actors.iter().take(8).cloned().collect::<Vec<_>>();
            lines.push(format!("主演：{}", actors.join("、")));
        }
        if let Some(rating) = self.rating {
            let count = self
                .rating_count
                .map(|count| format!("（{count} 人评价）"))
                .unwrap_or_default();
            lines.push(format!("TMDB 评分：{rating:.1}{count}"));
        }
        if !self.aka.is_empty() {
            let aka = self.aka.iter().take(5).cloned().collect::<Vec<_>>();
            lines.push(format!("又名：{}", aka.join("、")));
        }
        if !self.tagline.trim().is_empty() {
            lines.push(format!("标语：{}", self.tagline.trim()));
        }
        if !self.overview.trim().is_empty() {
            lines.push("剧情简介：".to_owned());
            lines.push(compress_text(self.overview.trim(), 1_200));
        }
        if !self.url.trim().is_empty() {
            lines.push(format!("TMDB：{}", self.url.trim()));
        }
        if let Some(imdb_id) = &self.imdb_id
            && !imdb_id.trim().is_empty()
        {
            lines.push(format!(
                "IMDb：https://www.imdb.com/title/{}/",
                imdb_id.trim()
            ));
        }
        lines.join("\n")
    }
}

/// Search TMDB by a user-edited title (which may already contain a year).
/// At most two HTTP requests are made; this runs on a background thread.
pub fn lookup(query: &str, api_key: &str) -> Result<MovieInfo> {
    let query = query.trim();
    if query.is_empty() {
        bail!("请先填写要搜索的片名");
    }
    let cache_key = query.to_lowercase();
    if let Some(cached) = cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(&cache_key).cloned())
    {
        return Ok(cached);
    }
    let info = lookup_at(query, api_key, API_BASE)?;
    if let Ok(mut cache) = cache().lock() {
        cache.insert(cache_key, info.clone());
    }
    Ok(info)
}

fn lookup_at(query: &str, api_key: &str, base: &str) -> Result<MovieInfo> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        bail!("请先在翻译设置里填写 TMDB API Key");
    }
    let (cleaned_title, year) = clean_filename(query);
    let title = if cleaned_title.is_empty() {
        query.to_owned()
    } else {
        cleaned_title
    };
    let candidates = search_at(&title, api_key, base)?;
    if candidates.is_empty() {
        bail!("TMDB 没有找到与“{title}”匹配的影视条目");
    }
    let candidate = choose_candidate(
        &candidates,
        &title,
        year.as_deref(),
        looks_like_episode(query),
    );
    fetch_detail_at(&candidate, api_key, base)
}

pub fn search(title: &str, api_key: &str) -> Result<Vec<SearchCandidate>> {
    search_at(title, api_key, API_BASE)
}

fn search_at(title: &str, api_key: &str, base: &str) -> Result<Vec<SearchCandidate>> {
    let bearer = is_bearer_token(api_key).then_some(api_key);
    let mut url = format!(
        "{base}/search/multi?language=zh-CN&include_adult=false&query={}",
        url_encode(title)
    );
    if bearer.is_none() {
        url.push_str(&format!("&api_key={}", url_encode(api_key)));
    }
    let display = format!("{base}/search/multi?query={}", url_encode(title));
    let value = get_json(&url, &display, bearer)?;
    let response: TmdbSearchResponse =
        serde_json::from_value(value).context("解析 TMDB 搜索结果")?;
    let candidates = response
        .results
        .into_iter()
        .filter_map(|item| {
            let media_type = item.media_type.as_deref().and_then(MediaType::from_tmdb)?;
            let title = if item.title.trim().is_empty() {
                item.name
            } else {
                item.title
            };
            let original_title = if item.original_title.trim().is_empty() {
                item.original_name
            } else {
                item.original_title
            };
            let date = if item.release_date.trim().is_empty() {
                item.first_air_date
            } else {
                item.release_date
            };
            Some(SearchCandidate {
                id: item.id,
                title,
                original_title,
                year: year_from_date(&date),
                media_type,
                overview: item.overview,
            })
        })
        .collect::<Vec<_>>();
    Ok(candidates)
}

fn fetch_detail_at(candidate: &SearchCandidate, api_key: &str, base: &str) -> Result<MovieInfo> {
    let kind = candidate.media_type.api_path();
    let bearer = is_bearer_token(api_key).then_some(api_key);
    let mut url = format!(
        "{base}/{kind}/{}?language=zh-CN&append_to_response=credits,alternative_titles,external_ids",
        candidate.id
    );
    if bearer.is_none() {
        url.push_str(&format!("&api_key={}", url_encode(api_key)));
    }
    let display = format!("{base}/{kind}/{}", candidate.id);
    let value = get_json(&url, &display, bearer)?;
    let mut detail: TmdbDetail = serde_json::from_value(value).context("解析 TMDB 详情")?;

    if detail.overview.trim().is_empty() {
        // Chinese overviews are sometimes missing; English still gives the
        // translator useful plot/character context.
        let mut fallback_url = format!(
            "{base}/{kind}/{}?language=en-US&append_to_response=credits,alternative_titles,external_ids",
            candidate.id
        );
        if bearer.is_none() {
            fallback_url.push_str(&format!("&api_key={}", url_encode(api_key)));
        }
        if let Ok(value) = get_json(&fallback_url, &display, bearer)
            && let Ok(fallback) = serde_json::from_value::<TmdbDetail>(value)
        {
            detail.overview = fallback.overview;
            if detail.tagline.trim().is_empty() {
                detail.tagline = fallback.tagline;
            }
        }
    }

    Ok(build_info(candidate, detail))
}

fn build_info(candidate: &SearchCandidate, detail: TmdbDetail) -> MovieInfo {
    let title = first_nonempty([&detail.title, &detail.name, &candidate.title]);
    let original_title = first_nonempty([
        &detail.original_title,
        &detail.original_name,
        &candidate.original_title,
    ]);
    let year = year_from_date(if candidate.media_type == MediaType::Movie {
        &detail.release_date
    } else {
        &detail.first_air_date
    });
    let year = if year.is_empty() {
        candidate.year.clone()
    } else {
        year
    };
    let directors = match candidate.media_type {
        MediaType::Movie => detail
            .credits
            .as_ref()
            .map(|credits| {
                credits
                    .crew
                    .iter()
                    .filter(|member| member.job.eq_ignore_ascii_case("Director"))
                    .map(|member| member.name.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        MediaType::Tv => detail
            .created_by
            .iter()
            .map(|person| person.name.clone())
            .collect::<Vec<_>>(),
    };
    let mut actors = detail
        .credits
        .as_ref()
        .map(|credits| {
            credits
                .cast
                .iter()
                .map(|member| (member.order.unwrap_or(u32::MAX), member.name.clone()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    actors.sort_by_key(|(order, _)| *order);
    let actors = actors
        .into_iter()
        .map(|(_, name)| name)
        .filter(|name| !name.trim().is_empty())
        .collect::<Vec<_>>();

    let runtime_minutes = if candidate.media_type == MediaType::Movie {
        detail.runtime.filter(|runtime| *runtime > 0)
    } else {
        detail
            .episode_run_time
            .iter()
            .copied()
            .find(|runtime| *runtime > 0)
    };
    let mut aka = Vec::new();
    if let Some(alternative) = &detail.alternative_titles {
        aka.extend(alternative.titles.iter().map(|title| title.title.clone()));
        aka.extend(alternative.results.iter().map(|title| title.title.clone()));
    }
    let mut seen = HashSet::new();
    aka.retain(|title| {
        let title = title.trim();
        !title.is_empty() && seen.insert(title.to_lowercase())
    });

    let url = format!(
        "https://www.themoviedb.org/{}/{}",
        candidate.media_type.api_path(),
        candidate.id
    );

    MovieInfo {
        id: candidate.id,
        media_type: candidate.media_type,
        title,
        original_title,
        year,
        overview: detail.overview,
        genres: detail
            .genres
            .into_iter()
            .map(|genre| genre.name)
            .filter(|name| !name.trim().is_empty())
            .collect(),
        countries: detail
            .production_countries
            .into_iter()
            .map(|country| country.name)
            .filter(|name| !name.trim().is_empty())
            .collect(),
        runtime_minutes,
        seasons: detail.number_of_seasons,
        episodes: detail.number_of_episodes,
        directors,
        actors,
        rating: detail.vote_average.filter(|rating| *rating > 0.0),
        rating_count: detail.vote_count.filter(|count| *count > 0),
        aka,
        tagline: detail.tagline,
        url,
        imdb_id: detail
            .external_ids
            .as_ref()
            .and_then(|external| external.imdb_id.clone())
            .filter(|id| !id.trim().is_empty()),
    }
}

fn get_json(url: &str, display_url: &str, bearer: Option<&str>) -> Result<Value> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .build()
        .into();
    let mut request = agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json");
    if let Some(token) = bearer {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let response = request.call().map_err(|error| {
        anyhow::anyhow!(
            "请求 TMDB 失败（{}）：{display_url}",
            safe_transport_error(&error)
        )
    })?;
    let status = response.status().as_u16();
    let body = response
        .into_body()
        .read_to_string()
        .with_context(|| format!("读取 TMDB 响应失败：{display_url}"))?;
    if !(200..300).contains(&status) {
        let message = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("status_message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| {
                body.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(200)
                    .collect()
            });
        let hint = match status {
            401 => "（TMDB API Key 无效）",
            404 => "（TMDB 没有找到该条目）",
            429 => "（TMDB 请求过于频繁，请稍后再试）",
            _ => "",
        };
        bail!("TMDB 返回 HTTP {status}{hint}：{message}");
    }
    serde_json::from_str(&body).with_context(|| format!("TMDB 响应不是有效 JSON：{display_url}"))
}

/// Pick the candidate most likely to match the filename. Exact title or
/// original-title matches win; year and movie/tv type break ties. The user
/// still reviews the result before it is written into the notes.
pub fn choose_candidate(
    candidates: &[SearchCandidate],
    query: &str,
    year: Option<&str>,
    episode: bool,
) -> SearchCandidate {
    let query_key = normalize(query);
    let mut best = candidates[0].clone();
    let mut best_score = i32::MIN;
    for candidate in candidates {
        let title_key = normalize(&candidate.title);
        let original_key = normalize(&candidate.original_title);
        let mut score = 0;
        if !title_key.is_empty() && (title_key == query_key || original_key == query_key) {
            score += 100;
        } else if !title_key.is_empty()
            && (title_key.contains(&query_key) || query_key.contains(&title_key))
        {
            score += 60;
        } else if !original_key.is_empty()
            && (original_key.contains(&query_key) || query_key.contains(&original_key))
        {
            score += 50;
        }
        if let Some(year) = year
            && candidate.year.trim() == year.trim()
        {
            score += 30;
        }
        let is_tv = candidate.media_type == MediaType::Tv;
        if episode == is_tv {
            score += 10;
        }
        if score > best_score {
            best_score = score;
            best = candidate.clone();
        }
    }
    best
}

/// Turn a typical release filename into a searchable title and optional year.
/// This is deliberately heuristic; the user can edit the search box.
pub fn clean_filename(stem: &str) -> (String, Option<String>) {
    let original = stem.trim();
    if original.is_empty() {
        return (String::new(), None);
    }
    let year = find_year(original);
    let mut normalized = original.to_owned();
    for (from, to) in [
        ("h.264", "h264"),
        ("x.264", "x264"),
        ("h.265", "h265"),
        ("x.265", "x265"),
        ("ddp5.1", "ddp"),
        ("dd5.1", "dd"),
        ("aac2.0", "aac"),
    ] {
        normalized = replace_ascii_case_insensitive(&normalized, from, to);
    }
    let normalized = normalized.replace(['.', '_', '+'], " ");
    let mut unbracketed = String::new();
    let mut depth = 0usize;
    for character in normalized.chars() {
        match character {
            '[' | '(' | '【' => depth += 1,
            ']' | ')' | '】' => depth = depth.saturating_sub(1),
            _ if depth == 0 => unbracketed.push(character),
            _ => {}
        }
    }

    let mut title_tokens = Vec::new();
    for token in unbracketed.split_whitespace() {
        if is_release_tag(token) {
            continue;
        }
        let token = strip_group_suffix(token);
        if token.is_empty() || is_release_tag(token) {
            continue;
        }
        if let Some(year) = &year
            && token.contains(year.as_str())
        {
            continue;
        }
        title_tokens.push(token.to_owned());
    }
    let mut title = title_tokens
        .join(" ")
        .trim_matches(|character: char| {
            character.is_whitespace() || matches!(character, '-' | '.' | '_' | '—')
        })
        .to_owned();
    if title.is_empty() {
        title = original.to_owned();
    }
    (title, year)
}

fn find_year(text: &str) -> Option<String> {
    let mut candidates = Vec::new();
    let mut digits = String::new();
    for character in text.chars().chain(std::iter::once(' ')) {
        if character.is_ascii_digit() {
            digits.push(character);
        } else {
            if digits.len() == 4
                && let Ok(year) = digits.parse::<u32>()
                && (1900..=2099).contains(&year)
            {
                candidates.push(digits.clone());
            }
            digits.clear();
        }
    }
    let candidate = candidates.last()?.clone();
    if text.trim() == candidate {
        None
    } else {
        Some(candidate)
    }
}

fn strip_group_suffix(token: &str) -> &str {
    if let Some((head, tail)) = token.rsplit_once('-')
        && head.len() >= 2
        && tail.len() >= 2
        && tail
            .chars()
            .all(|character| character.is_ascii_uppercase() || character.is_ascii_digit())
    {
        return head;
    }
    token
}

fn is_release_tag(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    if is_resolution(&lower) || is_episode_token(&lower) {
        return true;
    }
    const TAGS: &[&str] = &[
        "bluray",
        "blu-ray",
        "brrip",
        "bdrip",
        "webrip",
        "web-dl",
        "webdl",
        "hdtv",
        "hdrip",
        "dvdrip",
        "remux",
        "x264",
        "x265",
        "h264",
        "h265",
        "hevc",
        "avc",
        "aac",
        "ac3",
        "eac3",
        "dts",
        "truehd",
        "atmos",
        "ddp",
        "dd",
        "10bit",
        "8bit",
        "hdr",
        "hdr10",
        "dv",
        "dolby",
        "vision",
        "proper",
        "repack",
        "extended",
        "unrated",
        "remastered",
        "imax",
        "multi",
        "dual",
        "subs",
        "sub",
        "dubbed",
        "dub",
        "chs",
        "cht",
        "eng",
        "chi",
        "jpn",
        "kor",
        "fre",
        "ger",
        "spa",
        "rus",
        "nf",
        "amzn",
        "dsnp",
        "hmax",
        "atvp",
        "pcok",
        "itunes",
    ];
    TAGS.iter().any(|tag| lower == *tag)
        || lower.contains("x264")
        || lower.contains("x265")
        || lower.contains("h264")
        || lower.contains("h265")
        || lower.contains("hevc")
        || lower.contains("webrip")
        || lower.contains("web-dl")
        || lower.contains("bluray")
        || lower.contains("blu-ray")
}

fn is_resolution(lower: &str) -> bool {
    matches!(lower, "4k" | "8k" | "uhd")
        || (lower.len() >= 4
            && lower.ends_with('p')
            && lower[..lower.len() - 1]
                .chars()
                .all(|character| character.is_ascii_digit()))
}

fn is_episode_token(lower: &str) -> bool {
    if let Some(rest) = lower.strip_prefix('s')
        && let Some((season, episode)) = rest.split_once('e')
        && !season.is_empty()
        && !episode.is_empty()
        && season.chars().all(|character| character.is_ascii_digit())
        && episode.chars().all(|character| character.is_ascii_digit())
    {
        return true;
    }
    lower.strip_prefix('e').is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|character| character.is_ascii_digit())
    })
}

fn looks_like_episode(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("s01e")
        || lower.contains("s02e")
        || (lower.contains("第") && lower.contains('集'))
        || lower.contains(" episode ")
}

fn normalize(text: &str) -> String {
    text.chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn year_from_date(date: &str) -> String {
    let date = date.trim();
    if date.len() >= 4
        && date[..4]
            .chars()
            .all(|character| character.is_ascii_digit())
    {
        date[..4].to_owned()
    } else {
        String::new()
    }
}

fn first_nonempty<const N: usize>(values: [&String; N]) -> String {
    values
        .iter()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .unwrap_or_default()
        .to_owned()
}

fn replace_ascii_case_insensitive(text: &str, from: &str, to: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(position) = lower[cursor..].find(from) {
        let start = cursor + position;
        output.push_str(&text[cursor..start]);
        output.push_str(to);
        cursor = start + from.len();
    }
    output.push_str(&text[cursor..]);
    output
}

fn is_bearer_token(token: &str) -> bool {
    token.trim().starts_with("eyJ")
}

fn safe_transport_error(error: &ureq::Error) -> &'static str {
    match error {
        ureq::Error::Timeout(_) => "请求超时",
        ureq::Error::HostNotFound => "找不到服务器",
        ureq::Error::ConnectionFailed => "连接失败",
        ureq::Error::Io(_) => "网络读写失败",
        ureq::Error::Protocol(_) => "HTTP 协议错误",
        ureq::Error::Tls(_) => "TLS 错误",
        _ => "网络错误",
    }
}

fn url_encode(text: &str) -> String {
    let mut output = String::new();
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(*byte as char)
            }
            b' ' => output.push_str("%20"),
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

fn compress_text(text: &str, max_chars: usize) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.chars().count() <= max_chars {
        return text;
    }
    let mut output = text.chars().take(max_chars).collect::<String>();
    output.push('…');
    output
}

fn cache() -> &'static Mutex<HashMap<String, MovieInfo>> {
    static CACHE: OnceLock<Mutex<HashMap<String, MovieInfo>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Deserialize)]
struct TmdbSearchResponse {
    #[serde(default)]
    results: Vec<TmdbSearchItem>,
}

#[derive(Deserialize)]
struct TmdbSearchItem {
    id: u64,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    original_title: String,
    #[serde(default)]
    original_name: String,
    #[serde(default)]
    release_date: String,
    #[serde(default)]
    first_air_date: String,
    #[serde(default)]
    overview: String,
}

#[derive(Deserialize)]
struct TmdbDetail {
    #[serde(default)]
    title: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    original_title: String,
    #[serde(default)]
    original_name: String,
    #[serde(default)]
    overview: String,
    #[serde(default)]
    tagline: String,
    #[serde(default)]
    release_date: String,
    #[serde(default)]
    first_air_date: String,
    #[serde(default)]
    runtime: Option<u32>,
    #[serde(default)]
    episode_run_time: Vec<u32>,
    #[serde(default)]
    number_of_seasons: Option<u32>,
    #[serde(default)]
    number_of_episodes: Option<u32>,
    #[serde(default)]
    genres: Vec<Genre>,
    #[serde(default)]
    production_countries: Vec<Country>,
    #[serde(default)]
    credits: Option<Credits>,
    #[serde(default)]
    alternative_titles: Option<AlternativeTitles>,
    #[serde(default)]
    external_ids: Option<ExternalIds>,
    #[serde(default)]
    vote_average: Option<f32>,
    #[serde(default)]
    vote_count: Option<u64>,
    #[serde(default)]
    created_by: Vec<Person>,
}

#[derive(Deserialize)]
struct Genre {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct Country {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct Credits {
    #[serde(default)]
    cast: Vec<CastMember>,
    #[serde(default)]
    crew: Vec<CrewMember>,
}

#[derive(Deserialize)]
struct CastMember {
    #[serde(default)]
    name: String,
    #[serde(default)]
    order: Option<u32>,
}

#[derive(Deserialize)]
struct CrewMember {
    #[serde(default)]
    name: String,
    #[serde(default)]
    job: String,
}

#[derive(Deserialize)]
struct Person {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct AlternativeTitles {
    #[serde(default)]
    titles: Vec<AltTitle>,
    #[serde(default)]
    results: Vec<AltTitle>,
}

#[derive(Deserialize)]
struct AltTitle {
    #[serde(default)]
    title: String,
}

#[derive(Deserialize)]
struct ExternalIds {
    #[serde(default)]
    imdb_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_common_release_names() {
        assert_eq!(
            clean_filename("The.Matrix.1999.1080p.BluRay.x264-GROUP"),
            ("The Matrix".to_owned(), Some("1999".to_owned()))
        );
        assert_eq!(
            clean_filename("Spider-Man.No.Way.Home.2021.2160p.WEB-DL.DDP5.1.H.264"),
            ("Spider-Man No Way Home".to_owned(), Some("2021".to_owned()))
        );
        assert_eq!(
            clean_filename("[Group] 黑客帝国.The.Matrix.1999.1080p"),
            ("黑客帝国 The Matrix".to_owned(), Some("1999".to_owned()))
        );
        assert_eq!(
            clean_filename("Show.Name.S01E02.1080p.WEB-DL"),
            ("Show Name".to_owned(), None)
        );
        assert_eq!(clean_filename("1917"), ("1917".to_owned(), None));
    }

    #[test]
    fn chooses_exact_title_and_year() {
        let candidates = vec![
            SearchCandidate {
                id: 2,
                title: "黑客帝国2：重装上阵".to_owned(),
                original_title: "The Matrix Reloaded".to_owned(),
                year: "2003".to_owned(),
                media_type: MediaType::Movie,
                overview: String::new(),
            },
            SearchCandidate {
                id: 1,
                title: "黑客帝国".to_owned(),
                original_title: "The Matrix".to_owned(),
                year: "1999".to_owned(),
                media_type: MediaType::Movie,
                overview: String::new(),
            },
        ];

        let selected = choose_candidate(&candidates, "The Matrix", Some("1999"), false);

        assert_eq!(selected.id, 1);
    }

    #[test]
    fn parses_tmdb_search_and_builds_readable_note() {
        let response: TmdbSearchResponse = serde_json::from_str(
            r#"{"results":[{"id":603,"media_type":"movie","title":"黑客帝国","original_title":"The Matrix","release_date":"1999-03-31","overview":"一名黑客发现了真相。"},{"id":1399,"media_type":"tv","name":"权力的游戏","original_name":"Game of Thrones","first_air_date":"2011-04-17","overview":"维斯特洛大陆。"},{"id":123,"media_type":"person","name":"Someone"}]}"#,
        )
        .expect("parse search");
        assert_eq!(response.results.len(), 3);
        let candidates = response
            .results
            .into_iter()
            .filter_map(|item| {
                let media_type = item.media_type.as_deref().and_then(MediaType::from_tmdb)?;
                let title = if item.title.trim().is_empty() {
                    item.name
                } else {
                    item.title
                };
                let original_title = if item.original_title.trim().is_empty() {
                    item.original_name
                } else {
                    item.original_title
                };
                let date = if item.release_date.trim().is_empty() {
                    item.first_air_date
                } else {
                    item.release_date
                };
                Some(SearchCandidate {
                    id: item.id,
                    title,
                    original_title,
                    year: year_from_date(&date),
                    media_type,
                    overview: item.overview,
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].year, "1999");

        let info = MovieInfo {
            id: 603,
            media_type: MediaType::Movie,
            title: candidates[0].title.clone(),
            original_title: candidates[0].original_title.clone(),
            year: candidates[0].year.clone(),
            overview: "一名黑客发现了真相。".to_owned(),
            genres: vec!["动作".to_owned(), "科幻".to_owned()],
            countries: vec!["美国".to_owned()],
            runtime_minutes: Some(136),
            seasons: None,
            episodes: None,
            directors: vec!["莉莉·沃卓斯基".to_owned()],
            actors: vec!["基努·里维斯".to_owned()],
            rating: Some(8.2),
            rating_count: Some(25_000),
            aka: vec!["骇客任务".to_owned()],
            tagline: "Welcome to the real world.".to_owned(),
            url: "https://www.themoviedb.org/movie/603".to_owned(),
            imdb_id: Some("tt0133093".to_owned()),
        };

        let note = info.to_note();

        assert!(note.contains("【TMDB 资料】《黑客帝国》The Matrix (1999) · 电影"));
        assert!(note.contains("类型：动作 / 科幻"));
        assert!(note.contains("片长：136 分钟"));
        assert!(note.contains("剧情简介："));
        assert!(note.contains("IMDb：https://www.imdb.com/title/tt0133093/"));
    }

    #[test]
    fn parses_tmdb_detail_into_info() {
        let detail: TmdbDetail = serde_json::from_str(
            r#"{
                "id": 603,
                "title": "黑客帝国",
                "original_title": "The Matrix",
                "overview": "一名黑客发现了真相。",
                "tagline": "Welcome to the real world.",
                "release_date": "1999-03-31",
                "runtime": 136,
                "genres": [{"id": 28, "name": "动作"}, {"id": 878, "name": "科幻"}],
                "production_countries": [{"iso_3166_1": "US", "name": "美国"}],
                "credits": {
                    "cast": [
                        {"name": "基努·里维斯", "character": "Neo", "order": 0},
                        {"name": "劳伦斯·菲什伯恩", "character": "Morpheus", "order": 1}
                    ],
                    "crew": [{"name": "莉莉·沃卓斯基", "job": "Director"}]
                },
                "alternative_titles": {"titles": [{"iso_3166_1": "TW", "title": "骇客任务", "type": ""}]},
                "external_ids": {"imdb_id": "tt0133093"},
                "vote_average": 8.2,
                "vote_count": 25000,
                "homepage": ""
            }"#,
        )
        .expect("parse detail");
        let candidate = SearchCandidate {
            id: 603,
            title: "黑客帝国".to_owned(),
            original_title: "The Matrix".to_owned(),
            year: "1999".to_owned(),
            media_type: MediaType::Movie,
            overview: String::new(),
        };

        let info = build_info(&candidate, detail);

        assert_eq!(info.title, "黑客帝国");
        assert_eq!(info.original_title, "The Matrix");
        assert_eq!(info.year, "1999");
        assert_eq!(info.runtime_minutes, Some(136));
        assert_eq!(info.directors, vec!["莉莉·沃卓斯基"]);
        assert_eq!(info.actors[0], "基努·里维斯");
        assert_eq!(info.aka, vec!["骇客任务"]);
        assert_eq!(info.imdb_id.as_deref(), Some("tt0133093"));
        assert_eq!(info.url, "https://www.themoviedb.org/movie/603");
    }

    #[test]
    fn lookup_at_reads_search_and_detail_from_local_server() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake TMDB");
        let address = listener.local_addr().expect("fake TMDB address");
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept request");
                let mut buffer = [0u8; 8192];
                let read = stream.read(&mut buffer).expect("read request");
                let request = String::from_utf8_lossy(&buffer[..read]);
                let body = if request.contains("/search/multi") {
                    r#"{"results":[{"id":603,"media_type":"movie","title":"黑客帝国","original_title":"The Matrix","release_date":"1999-03-31","overview":"一名黑客发现了真相。"}]}"#
                } else {
                    r#"{"id":603,"title":"黑客帝国","original_title":"The Matrix","overview":"一名黑客发现了真相。","release_date":"1999-03-31","runtime":136,"genres":[{"name":"动作"},{"name":"科幻"}],"production_countries":[{"name":"美国"}],"credits":{"cast":[{"name":"基努·里维斯","order":0}],"crew":[{"name":"莉莉·沃卓斯基","job":"Director"}]},"external_ids":{"imdb_id":"tt0133093"},"vote_average":8.2,"vote_count":25000}"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .expect("write response");
            }
        });

        let info =
            lookup_at("The Matrix 1999", "test-key", &format!("http://{address}")).expect("lookup");
        server.join().expect("server thread");

        assert_eq!(info.title, "黑客帝国");
        assert_eq!(info.year, "1999");
        assert_eq!(info.directors, vec!["莉莉·沃卓斯基"]);
        assert_eq!(info.actors, vec!["基努·里维斯"]);
        assert_eq!(info.imdb_id.as_deref(), Some("tt0133093"));
    }

    #[test]
    fn url_encodes_chinese_and_spaces() {
        assert_eq!(
            url_encode("黑客帝国 The Matrix"),
            "%E9%BB%91%E5%AE%A2%E5%B8%9D%E5%9B%BD%20The%20Matrix"
        );
    }
}
