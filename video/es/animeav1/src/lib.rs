use std::{cmp::Ordering, collections::BTreeSet};

#[cfg(test)]
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use manatan_common::video::{byse_response, verify_stream, voe_stream};
use manatan_sdk::{
    browser::{
        self, WebViewExtractRequest, WebViewExtractResponse, WebViewRequestCapture, WebViewSession,
        WebViewSessionPersistence, WebViewWaitUntil,
    },
    client::Client,
    CatalogItem, Error, ImageRequest, Paged, Result, VideoEpisode, VideoSource, VideoStream,
};
use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;
use url::Url;

const BASE_URL: &str = "https://animeav1.com";
const STREAMTAPE_REFERER: &str = "https://streamtape.com/";
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

#[derive(Default)]
pub struct AnimeAv1;

impl AnimeAv1 {
    fn html(&self, url: &str) -> Result<String> {
        validate_site_url(url)?;
        Ok(Client::browser()
            .get(url)
            .header("Referer", format!("{BASE_URL}/"))
            .timeout_ms(30_000)
            .max_body_bytes(8 * 1024 * 1024)
            .send()?
            .error_for_status()?
            .text()?
            .to_string())
    }

    fn browse(&self, page: u32, order: &str, query: Option<&str>) -> Result<Paged<CatalogItem>> {
        let mut url = Url::parse(&format!("{BASE_URL}/catalogo")).map_err(url_error)?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("order", order);
            pairs.append_pair("page", &page.max(1).to_string());
            if let Some(query) = query.filter(|value| !value.trim().is_empty()) {
                pairs.append_pair("search", query.trim());
            }
        }
        parse_catalog(&self.html(url.as_str())?, page.max(1))
    }

    fn extract_streamtape(&self, mirror: &PlayerMirror) -> Result<Vec<VideoStream>> {
        validate_streamtape_url(&mirror.url)?;
        let html = Client::browser()
            .get(&mirror.url)
            .header("Referer", STREAMTAPE_REFERER)
            .header("User-Agent", BROWSER_USER_AGENT)
            .timeout_ms(30_000)
            .max_body_bytes(4 * 1024 * 1024)
            .send()?
            .error_for_status()?
            .text()?
            .to_string();
        let media = parse_streamtape_media_url(&html)?;
        Ok(vec![VideoStream {
            url: media,
            name: Some(format!("AnimeAv1 {} · StreamTape", mirror.language)),
            format: Some("mp4".to_string()),
            requires_proxy: true,
            preferred: mirror.language == "SUB",
            initialized: true,
            headers: [
                ("Referer".to_string(), STREAMTAPE_REFERER.to_string()),
                ("User-Agent".to_string(), BROWSER_USER_AGENT.to_string()),
            ]
            .into_iter()
            .collect(),
            ..VideoStream::default()
        }])
    }

    fn extract_mp4upload(
        &self,
        mirror: &PlayerMirror,
        episode_url: &str,
    ) -> Result<Vec<VideoStream>> {
        validate_mp4upload_url(&mirror.url)?;
        let html = Client::browser()
            .get(&mirror.url)
            .header("Referer", episode_url)
            .header("User-Agent", BROWSER_USER_AGENT)
            .timeout_ms(30_000)
            .max_body_bytes(4 * 1024 * 1024)
            .send()?
            .error_for_status()?
            .text()?
            .to_string();
        let media = parse_mp4upload_media_url(&html)?;
        ensure_full_length(&media, &mirror.url)?;
        Ok(vec![VideoStream {
            url: media,
            name: Some(format!("AnimeAv1 {} · MP4Upload", mirror.language)),
            format: Some("mp4".to_string()),
            requires_proxy: true,
            preferred: mirror.language == "SUB",
            initialized: true,
            headers: [
                ("Referer".to_string(), mirror.url.clone()),
                ("User-Agent".to_string(), BROWSER_USER_AGENT.to_string()),
            ]
            .into_iter()
            .collect(),
            ..VideoStream::default()
        }])
    }

    fn capture_dynamic_player(
        &self,
        mirror: &PlayerMirror,
        episode_url: &str,
    ) -> Result<Vec<VideoStream>> {
        validate_dynamic_player_url(&mirror.url)?;
        let response: WebViewExtractResponse = browser::extract(&WebViewExtractRequest {
            url: mirror.url.clone(),
            method: Default::default(),
            body: None,
            cookie_url: None,
            session: Some(WebViewSession {
                id: "animeav1-player".to_string(),
                persistence: WebViewSessionPersistence::Persistent,
                ..WebViewSession::default()
            }),
            headers: vec![("Referer".to_string(), episode_url.to_string())],
            user_agent: Some(BROWSER_USER_AGENT.to_string()),
            wait_until: Some(WebViewWaitUntil::DomReady),
            wait_for_selector: None,
            wait_for_event: None,
            wait_for_script: Some(
                "(() => { const media = /\\.(m3u8|mp4)(?:\\?|$)/i; document.querySelector('video')?.play?.().catch(() => {}); document.querySelector('.vjs-big-play-button, .jw-icon-playback, button[aria-label=\"Play\"]')?.click(); return performance.getEntriesByType('resource').some(e => media.test(e.name)) || performance.now() >= 12000; })()".to_string(),
            ),
            script: "(() => { const media = /\\.(m3u8|mp4)(?:\\?|$)/i; const urls = performance.getEntriesByType('resource').map(e => e.name).filter(url => media.test(url)); const video = document.querySelector('video'); const direct = video?.currentSrc || video?.src || ''; if (media.test(direct)) urls.unshift(direct); return { urls: [...new Set(urls)] }; })()".to_string(),
            timeout_ms: Some(20_000),
            cookies: true,
            headless: Some(true),
            preload_scripts: Vec::new(),
            capture_requests: vec![capture(".m3u8"), capture(".mp4")],
            capture_events: Vec::new(),
        })?;
        captured_dynamic_streams(&response, mirror)
    }

    fn extract_voe(&self, mirror: &PlayerMirror, episode_url: &str) -> Result<Vec<VideoStream>> {
        validate_dynamic_player_url(&mirror.url)?;
        let mut stream = voe_stream(&mirror.url, episode_url, BROWSER_USER_AGENT)?;
        stream.name = Some("AnimeAv1 Voe".into());
        stream.preferred = mirror.language == "SUB";
        Ok(vec![stream])
    }
    fn resolve_mirror(&self, mirror: &PlayerMirror, episode_url: &str) -> Result<Vec<VideoStream>> {
        let host = Url::parse(&mirror.url)
            .map_err(url_error)?
            .host_str()
            .unwrap_or_default()
            .to_string();
        let streams = match host.as_str() {
            "streamtape.com" => self.extract_streamtape(mirror),
            "voe.sx" => self.extract_voe(mirror, episode_url),
            "byselapuix.com" => byse_response(&mirror.url, episode_url, BROWSER_USER_AGENT)
                .and_then(|response| {
                    let frame = PlayerMirror {
                        language: mirror.language.clone(),
                        url: response.final_url.clone(),
                    };
                    captured_dynamic_streams(&response, &frame)
                }),
            "www.mp4upload.com" | "mp4upload.com" => self.extract_mp4upload(mirror, episode_url),
            _ => self.capture_dynamic_player(mirror, episode_url),
        }?;
        let mut valid = Vec::new();
        let mut errors = Vec::new();
        for mut stream in streams {
            match verify_stream(&stream) {
                Ok(()) => {
                    stream.name = Some(format!(
                        "{} · {}",
                        audio_label(&mirror.language),
                        stream.name.as_deref().unwrap_or("AnimeAv1")
                    ));
                    valid.push(stream);
                }
                Err(error) => errors.push(error.to_string()),
            }
        }
        if valid.is_empty() {
            return Err(Error::new(errors.join("; ")));
        }
        Ok(valid)
    }
}

fn parse_streamtape_media_url(html: &str) -> Result<String> {
    let expression = Regex::new(
            r#"document\.getElementById\('robotlink'\)\.innerHTML\s*=\s*'([^']+)'\s*\+\s*\('([^']+)'\)\.substring\((\d+)\)\.substring\((\d+)\)"#,
        )
        .map_err(regex_error)?
        .captures(html)
        .ok_or_else(|| Error::new("StreamTape did not expose its media expression"))?;
    let prefix = expression
        .get(1)
        .map(|value| value.as_str())
        .unwrap_or_default();
    let encoded = expression
        .get(2)
        .map(|value| value.as_str())
        .unwrap_or_default();
    let first = expression
        .get(3)
        .and_then(|value| value.as_str().parse::<usize>().ok())
        .ok_or_else(|| Error::new("StreamTape returned an invalid media expression"))?;
    let second = expression
        .get(4)
        .and_then(|value| value.as_str().parse::<usize>().ok())
        .ok_or_else(|| Error::new("StreamTape returned an invalid media expression"))?;
    let suffix = encoded
        .get(first..)
        .and_then(|value| value.get(second..))
        .ok_or_else(|| Error::new("StreamTape returned an invalid media expression"))?;
    let media = format!("https:{prefix}{suffix}");
    validate_streamtape_media_url(&media)?;
    Ok(media)
}

impl VideoSource for AnimeAv1 {
    fn refresh_episodes(
        &mut self,
        request: manatan_sdk::CatalogRefreshRequest<VideoEpisode>,
    ) -> Result<Option<manatan_sdk::CatalogRefresh<VideoEpisode>>> {
        if !request.fetch_details && !request.fetch_entries {
            return Ok(Some(manatan_sdk::CatalogRefresh::default()));
        }
        let url = item_url(&request.item.key)?;
        let body = self.html(&url)?;
        Ok(Some(manatan_sdk::CatalogRefresh {
            item: request
                .fetch_details
                .then(|| parse_details(&body, &request.item.key, &url))
                .transpose()?,
            entries: request
                .fetch_entries
                .then(|| parse_episodes(&body, &request.item.key))
                .transpose()?,
        }))
    }
    fn popular(&mut self, page: u32) -> Result<Paged<CatalogItem>> {
        self.browse(page, "popular", None)
    }

    fn latest(&mut self, page: u32) -> Result<Paged<CatalogItem>> {
        self.browse(page, "latest_released", None)
    }

    fn search(&mut self, query: &str, page: u32, _filters: &Value) -> Result<Paged<CatalogItem>> {
        self.browse(page, "popular", Some(query))
    }

    fn details(&mut self, item: CatalogItem) -> Result<CatalogItem> {
        let url = item_url(&item.key)?;
        parse_details(&self.html(&url)?, &item.key, &url)
    }

    fn episodes(&mut self, item: CatalogItem) -> Result<Vec<VideoEpisode>> {
        let url = item_url(&item.key)?;
        parse_episodes(&self.html(&url)?, &item.key)
    }

    fn streams(&mut self, item: CatalogItem, episode: VideoEpisode) -> Result<Vec<VideoStream>> {
        let episode_url = episode_url(&episode.key)?;
        if !episode
            .key
            .starts_with(&format!("{}/", item.key.trim_end_matches('/')))
        {
            return Err(Error::new("episode does not belong to this AnimeAv1 title"));
        }
        let html = self.html(&episode_url)?;
        let mut candidates = parse_player_candidates(&html)?;
        candidates.extend(parse_dynamic_candidates(&html)?);
        candidates.extend(parse_mp4upload_candidates(&html)?);
        let streams = deferred_mirrors(candidates);
        if streams.is_empty() {
            return Err(Error::new(
                "AnimeAv1 returned no supported playback mirrors",
            ));
        }
        Ok(with_automatic_choices(streams))
    }

    fn resolve_stream(
        &mut self,
        item: &CatalogItem,
        episode: &VideoEpisode,
        stream: VideoStream,
    ) -> Result<Option<VideoStream>> {
        if !episode
            .key
            .starts_with(&format!("{}/", item.key.trim_end_matches('/')))
        {
            return Err(Error::new("episode does not belong to this AnimeAv1 title"));
        }
        let url = stream
            .extra
            .get("mirrorUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::new("AnimeAv1 mirror URL is missing"))?;
        let language = stream
            .extra
            .get("audio")
            .and_then(Value::as_str)
            .filter(|language| matches!(*language, "SUB" | "DUB"))
            .ok_or_else(|| Error::new("AnimeAv1 mirror audio is missing"))?;
        let referer = episode_url(&episode.key)?;
        let alternatives = stream
            .extra
            .get("alternatives")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        let mut last_error = None;
        for candidate in std::iter::once(url).chain(alternatives).take(5) {
            let mirror = PlayerMirror {
                language: language.into(),
                url: candidate.into(),
            };
            match self.resolve_mirror(&mirror, &referer) {
                Ok(streams) => {
                    if let Some(stream) = streams.into_iter().next() {
                        return Ok(Some(stream));
                    }
                }
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error.unwrap_or_else(|| Error::new("No playable AnimeAv1 stream")))
    }

    fn handle_url(&mut self, candidate: &str) -> Result<Option<manatan_sdk::UrlResolveResult>> {
        let Some((key, episode)) = parse_link(candidate) else {
            return Ok(None);
        };
        let url = item_url(&key)?;
        let html = self.html(&url)?;
        let video_episode = if let Some(target) = episode {
            let Some(found) = parse_episodes(&html, &key)?
                .into_iter()
                .find(|ep| ep.key == target)
            else {
                return Ok(None);
            };
            Some(found)
        } else {
            None
        };
        Ok(Some(manatan_sdk::UrlResolveResult {
            item: Some(parse_details(&html, &key, &url)?),
            episode_key: video_episode.as_ref().map(|ep| ep.key.clone()),
            video_episode,
            ..Default::default()
        }))
    }

    fn item_url(&mut self, item: &CatalogItem) -> Result<Option<String>> {
        Ok(Some(item_url(&item.key)?))
    }

    fn episode_url(
        &mut self,
        _item: &CatalogItem,
        episode: &VideoEpisode,
    ) -> Result<Option<String>> {
        Ok(Some(episode_url(&episode.key)?))
    }
}

fn parse_catalog(html: &str, page: u32) -> Result<Paged<CatalogItem>> {
    let document = Html::parse_document(html);
    let cards = selector("article.group\\/item")?;
    let link = selector("a[href^='/media/']")?;
    let title = selector("header h3")?;
    let image = selector("figure img")?;
    if document.select(&cards).next().is_none() {
        if html.contains("pagination:{") && html.contains("totalPages:0,totalRecords:0}") {
            return Ok(Paged::new(Vec::new(), false));
        }
        return Err(Error::new("AnimeAv1 returned an unsupported catalog page"));
    }
    let mut items = Vec::new();
    let mut seen = BTreeSet::new();
    for card in document.select(&cards) {
        let Some(href) = card
            .select(&link)
            .next()
            .and_then(|element| element.value().attr("href"))
        else {
            continue;
        };
        let Some(key) = item_key(href) else { continue };
        if !seen.insert(key.clone()) {
            continue;
        }
        let title = card
            .select(&title)
            .next()
            .map(|element| clean(&element.text().collect::<String>()))
            .filter(|value| !value.is_empty());
        let Some(title) = title else { continue };
        let cover = card.select(&image).next().and_then(image_request);
        items.push(CatalogItem {
            key: key.clone(),
            title,
            url: Some(format!("{BASE_URL}{key}")),
            cover,
            language: Some("es".to_string()),
            content_rating: Some("suggestive".to_string()),
            ..CatalogItem::default()
        });
    }
    let next_page = format!("page={}", page + 1);
    Ok(Paged::new(items, html.contains(&next_page)))
}

fn parse_details(html: &str, key: &str, url: &str) -> Result<CatalogItem> {
    let document = Html::parse_document(html);
    let title = required_text(&document, "h1")?;
    let cover = document
        .select(&selector(
            "figure img[alt$='Poster'], article img.object-cover",
        )?)
        .next()
        .and_then(image_request);
    let description = document
        .select(&selector(".entry p")?)
        .next()
        .map(|element| clean(&element.text().collect::<String>()))
        .filter(|value| !value.is_empty());
    let tags = document
        .select(&selector("a[href^='/catalogo?genre=']")?)
        .map(|element| clean(&element.text().collect::<String>()))
        .filter(|value| !value.is_empty())
        .collect();
    Ok(CatalogItem {
        key: key.to_string(),
        title,
        url: Some(url.to_string()),
        cover,
        description,
        tags,
        initialized: true,
        language: Some("es".to_string()),
        content_rating: Some("suggestive".to_string()),
        ..CatalogItem::default()
    })
}

fn parse_episodes(html: &str, item_key: &str) -> Result<Vec<VideoEpisode>> {
    let document = Html::parse_document(html);
    let pattern = format!("a[href^='{}/']", item_key.trim_end_matches('/'));
    let anchors = selector(&pattern)?;
    let mut episodes = Vec::new();
    let mut seen = BTreeSet::new();
    // Only the selected range has rendered links. The page data lists every episode.
    let records = Regex::new(r"\{id:[0-9]+,number:([0-9]+(?:\.[0-9]+)?)\}").map_err(regex_error)?;
    let numbers = html
        .split_once("episodes:[")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(list, _)| list)
        .unwrap_or_default();
    let embedded = records
        .captures_iter(numbers)
        .map(|row| format!("{item_key}/{}", &row[1]));
    let links = document
        .select(&anchors)
        .filter_map(|anchor| anchor.value().attr("href").map(str::to_owned));
    for href in links.chain(embedded) {
        let Some(key) = episode_key(&href, item_key) else {
            continue;
        };
        if !seen.insert(key.clone()) {
            continue;
        }
        let number = key.rsplit('/').next().and_then(|value| value.parse().ok());
        episodes.push(VideoEpisode {
            key: key.clone(),
            title: number.map(|value: f32| format!("Episode {value}")),
            episode_number: number,
            url: Some(format!("{BASE_URL}{key}")),
            language: Some("es".to_string()),
            ..VideoEpisode::default()
        });
    }
    episodes.sort_by(|left, right| {
        right
            .episode_number
            .partial_cmp(&left.episode_number)
            .unwrap_or(Ordering::Equal)
    });
    Ok(episodes)
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct PlayerMirror {
    language: String,
    url: String,
}

fn audio_label(language: &str) -> &str {
    if language == "DUB" {
        "Español Latino (Doblado)"
    } else {
        "Japonés (Subtitulado)"
    }
}

// Automatic choices try only mirrors of the requested audio. Explicit choices
// still resolve exactly one provider, including when selected for a download.
fn with_automatic_choices(streams: Vec<VideoStream>) -> Vec<VideoStream> {
    let mut choices = Vec::new();
    for language in ["SUB", "DUB"] {
        let mut group = streams
            .iter()
            .filter(|stream| stream.extra["audio"] == language);
        let Some(first) = group.next() else { continue };
        let mut primary = first.clone();
        primary.preferred = choices.is_empty();
        let alternatives: Vec<_> = group
            .map(|stream| stream.extra["mirrorUrl"].clone())
            .collect();
        let multiple = !alternatives.is_empty();
        if multiple {
            primary.name = Some(format!("{} · Automático", audio_label(language)));
            primary
                .extra
                .insert("alternatives".into(), Value::Array(alternatives));
        }
        choices.push(primary);
        if multiple {
            choices.extend(
                streams
                    .iter()
                    .filter(|stream| stream.extra["audio"] == language)
                    .cloned()
                    .map(|mut stream| {
                        stream.preferred = false;
                        stream
                    }),
            );
        }
    }
    choices
}

fn deferred_mirrors(mut candidates: Vec<PlayerMirror>) -> Vec<VideoStream> {
    candidates.sort_by_key(|mirror| {
        let priority = Url::parse(&mirror.url)
            .ok()
            .map_or(5, |url| match url.host_str() {
                // Prefer a direct file before opening a dynamic player frame.
                Some("mp4upload.com" | "www.mp4upload.com") => 1,
                Some("byselapuix.com") => 2,
                Some("voe.sx" | "animeav1.uns.bio") => 3,
                Some("streamtape.com") => 4,
                _ => 5,
            });
        (mirror.language != "SUB", priority)
    });
    let mut seen = BTreeSet::new();
    candidates
        .into_iter()
        .filter_map(|mirror| {
            if !seen.insert((mirror.language.clone(), mirror.url.clone())) {
                return None;
            }
            let url = Url::parse(&mirror.url).ok()?;
            Some(VideoStream {
                name: Some(format!(
                    "{} · {}",
                    audio_label(&mirror.language),
                    url.host_str()?
                )),
                preferred: mirror.language == "SUB",
                extra: [
                    ("mirrorUrl".into(), Value::String(mirror.url)),
                    ("audio".into(), Value::String(mirror.language)),
                ]
                .into_iter()
                .collect(),
                ..VideoStream::default()
            })
        })
        .collect()
}

fn parse_player_candidates(html: &str) -> Result<Vec<PlayerMirror>> {
    let embeds = html
        .split("embeds:")
        .nth(1)
        .and_then(|value| value.split(",downloads:").next())
        .ok_or_else(|| Error::new("AnimeAv1 episode embeds were not found"))?;
    let block = Regex::new(r#"(DUB|SUB):\[([^]]*)\]"#).map_err(regex_error)?;
    let streamtape = Regex::new(
        r#"\{server:\"StreamTape\",url:\"(https://streamtape\.com/e/[A-Za-z0-9_-]+/?)\"\}"#,
    )
    .map_err(regex_error)?;
    let mut candidates = Vec::new();
    for group in block.captures_iter(embeds) {
        let language = group.get(1).map(|value| value.as_str()).unwrap_or("ES");
        let priority = usize::from(language != "SUB");
        let body = group.get(2).map(|value| value.as_str()).unwrap_or_default();
        candidates.extend(
            streamtape
                .captures_iter(body)
                .filter_map(|capture| capture.get(1).map(|value| value.as_str().to_string()))
                .filter(|url| validate_streamtape_url(url).is_ok())
                .map(|url| {
                    (
                        priority,
                        PlayerMirror {
                            language: language.to_string(),
                            url,
                        },
                    )
                }),
        );
    }
    candidates.sort();
    candidates.dedup_by(|left, right| left.1.url == right.1.url);
    Ok(candidates.into_iter().map(|(_, mirror)| mirror).collect())
}

fn parse_dynamic_candidates(html: &str) -> Result<Vec<PlayerMirror>> {
    let embeds = html
        .split("embeds:")
        .nth(1)
        .and_then(|value| value.split(",downloads:").next())
        .ok_or_else(|| Error::new("AnimeAv1 episode embeds were not found"))?;
    let block = Regex::new(r#"(DUB|SUB):\[([^]]*)\]"#).map_err(regex_error)?;
    let player = Regex::new(r#"\{server:\"(?:Voe|Byse|UPNShare)\",url:\"(https://[^\"]+)\"\}"#)
        .map_err(regex_error)?;
    let mut candidates = Vec::new();
    for group in block.captures_iter(embeds) {
        let language = group.get(1).map(|value| value.as_str()).unwrap_or("ES");
        let body = group.get(2).map(|value| value.as_str()).unwrap_or_default();
        candidates.extend(player.captures_iter(body).filter_map(|capture| {
            let url = capture.get(1)?.as_str().to_string();
            validate_dynamic_player_url(&url).ok()?;
            Some(PlayerMirror {
                language: language.to_string(),
                url,
            })
        }));
    }
    candidates.sort_by_key(|mirror| {
        let priority = Url::parse(&mirror.url)
            .ok()
            .and_then(|url| url.host_str().map(ToString::to_string))
            .map_or(9, |host| match host.as_str() {
                "voe.sx" => 0,
                "byselapuix.com" => 1,
                "animeav1.uns.bio" => 2,
                _ => 9,
            });
        (mirror.language != "SUB", priority)
    });
    candidates.dedup_by(|left, right| left.url == right.url);
    candidates.truncate(6);
    Ok(candidates)
}

fn parse_mp4upload_candidates(html: &str) -> Result<Vec<PlayerMirror>> {
    let embeds = html
        .split("embeds:")
        .nth(1)
        .and_then(|value| value.split(",downloads:").next())
        .ok_or_else(|| Error::new("AnimeAv1 episode embeds were not found"))?;
    let block = Regex::new(r#"(DUB|SUB):\[([^]]*)\]"#).map_err(regex_error)?;
    let mp4upload = Regex::new(
        r#"\{server:\"MP4Upload\",url:\"(https://(?:www\.)?mp4upload\.com/embed-[A-Za-z0-9_-]+\.html)\"\}"#,
    )
    .map_err(regex_error)?;
    let mut candidates = Vec::new();
    for group in block.captures_iter(embeds) {
        let language = group.get(1).map(|value| value.as_str()).unwrap_or("ES");
        let body = group.get(2).map(|value| value.as_str()).unwrap_or_default();
        candidates.extend(mp4upload.captures_iter(body).filter_map(|capture| {
            let url = capture.get(1)?.as_str().to_string();
            validate_mp4upload_url(&url).ok()?;
            Some(PlayerMirror {
                language: language.to_string(),
                url,
            })
        }));
    }
    candidates.sort_by_key(|mirror| mirror.language != "SUB");
    candidates.dedup_by(|left, right| left.url == right.url);
    Ok(candidates)
}

fn parse_mp4upload_media_url(html: &str) -> Result<String> {
    let document = Html::parse_document(html);
    for element in document.select(&selector("video[src], video source[src]")?) {
        if let Some(src) = element
            .value()
            .attr("src")
            .filter(|src| validate_mp4upload_media_url(src).is_ok())
        {
            return Ok(src.to_owned());
        }
    }
    // Older embeds configure the player with an inline source.

    let url = Regex::new(r#"src:\s*\"(https://[^\"]+/video\.mp4(?:\?[^\"]*)?)\""#)
        .map_err(regex_error)?
        .captures(html)
        .and_then(|capture| capture.get(1))
        .map(|value| value.as_str().to_string())
        .ok_or_else(|| Error::new("MP4Upload did not publish an MP4 source"))?;
    validate_mp4upload_media_url(&url)?;
    Ok(url)
}

fn ensure_full_length(media_url: &str, referer: &str) -> Result<()> {
    let response = Client::browser()
        .get(media_url)
        .header("Referer", referer)
        .header("User-Agent", BROWSER_USER_AGENT)
        .header("Range", "bytes=0-0")
        .timeout_ms(20_000)
        .max_body_bytes(1024 * 1024)
        .send()?
        .error_for_status()?;
    let total = response
        .header("Content-Range")
        .and_then(|value| value.rsplit('/').next())
        .and_then(|value| value.parse::<u64>().ok())
        .or_else(|| {
            response
                .header("Content-Length")
                .and_then(|value| value.parse::<u64>().ok())
        })
        .ok_or_else(|| Error::new("video host did not report the media size"))?;
    if total < 5 * 1024 * 1024 {
        return Err(Error::new("video host returned a truncated placeholder"));
    }
    Ok(())
}

fn captured_dynamic_streams(
    response: &WebViewExtractResponse,
    mirror: &PlayerMirror,
) -> Result<Vec<VideoStream>> {
    let mut urls: Vec<String> = response
        .captured_requests
        .iter()
        .map(|request| request.url.clone())
        .filter(|url| media_url(url))
        .collect();
    urls.extend(
        response
            .value
            .as_ref()
            .and_then(|value| value.get("urls"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|url| media_url(url))
            .map(ToString::to_string),
    );
    urls.sort();
    urls.dedup();
    if urls.is_empty() {
        return Err(Error::new("player did not expose a playable stream"));
    }
    Ok(urls
        .into_iter()
        .map(|url| {
            let is_hls = url.to_ascii_lowercase().contains(".m3u8");
            let mut headers = response
                .captured_requests
                .iter()
                .find(|request| request.url == url)
                .map(|request| forwarded_headers(&request.headers))
                .unwrap_or_default();
            headers.insert("Referer".to_string(), mirror.url.clone());
            headers
                .entry("User-Agent".to_string())
                .or_insert_with(|| BROWSER_USER_AGENT.to_string());
            if let Some(cookie) = cookie_header(response, &url) {
                headers.insert("Cookie".to_string(), cookie);
            }
            VideoStream {
                url,
                name: Some(format!("AnimeAv1 {}", mirror.language)),
                format: Some(if is_hls { "hls" } else { "mp4" }.to_string()),
                is_hls,
                requires_proxy: true,
                preferred: mirror.language == "SUB",
                initialized: true,
                headers,
                ..VideoStream::default()
            }
        })
        .collect())
}

fn image_request(element: ElementRef<'_>) -> Option<ImageRequest> {
    element
        .value()
        .attr("src")
        .and_then(absolute_site_or_cdn_url)
        .map(|url| ImageRequest::get(url).header("Referer", format!("{BASE_URL}/")))
}

fn parse_link(candidate: &str) -> Option<(String, Option<String>)> {
    let url = Url::parse(candidate).ok()?;
    if url.origin() != Url::parse(BASE_URL).ok()?.origin()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let path = url.path().trim_end_matches('/');
    if let Some(item) = item_key(path) {
        return Some((item, None));
    }
    let item = item_key(path.rsplit_once('/')?.0)?;
    let episode = episode_key(path, &item)?;
    Some((item, Some(episode)))
}

fn item_key(value: &str) -> Option<String> {
    let path = Url::parse(BASE_URL)
        .ok()?
        .join(value)
        .ok()?
        .path()
        .to_string();
    let parts: Vec<_> = path.split('/').filter(|part| !part.is_empty()).collect();
    (parts.len() == 2 && parts[0] == "media").then(|| format!("/media/{}", parts[1]))
}

fn episode_key(value: &str, item: &str) -> Option<String> {
    let path = Url::parse(BASE_URL)
        .ok()?
        .join(value)
        .ok()?
        .path()
        .to_string();
    let prefix = format!("{}/", item.trim_end_matches('/'));
    let suffix = path.strip_prefix(&prefix)?;
    (!suffix.is_empty() && !suffix.contains('/') && suffix.parse::<f32>().is_ok()).then_some(path)
}

fn item_url(key: &str) -> Result<String> {
    if item_key(key).as_deref() != Some(key) {
        return Err(Error::new("invalid AnimeAv1 item key"));
    }
    Ok(format!("{BASE_URL}{key}"))
}

fn episode_url(key: &str) -> Result<String> {
    let parts: Vec<_> = key.split('/').filter(|part| !part.is_empty()).collect();
    if parts.len() != 3 || parts[0] != "media" || parts[2].parse::<f32>().is_err() {
        return Err(Error::new("invalid AnimeAv1 episode key"));
    }
    Ok(format!("{BASE_URL}{key}"))
}

fn absolute_site_or_cdn_url(value: &str) -> Option<String> {
    let url = Url::parse(BASE_URL).ok()?.join(value).ok()?;
    let host = url.host_str()?;
    (url.scheme() == "https" && matches!(host, "animeav1.com" | "cdn.animeav1.com"))
        .then(|| url.to_string())
}

fn validate_site_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    if url.scheme() != "https" || url.host_str() != Some("animeav1.com") {
        return Err(Error::new("unexpected AnimeAv1 URL"));
    }
    Ok(())
}

fn validate_streamtape_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    if url.scheme() != "https"
        || url.host_str() != Some("streamtape.com")
        || !url.path().starts_with("/e/")
    {
        return Err(Error::new("unexpected AnimeAv1 player URL"));
    }
    Ok(())
}

fn validate_streamtape_media_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    if url.scheme() != "https"
        || url.host_str() != Some("streamtape.com")
        || url.path() != "/get_video"
        || url.query_pairs().all(|(key, _)| key != "id")
    {
        return Err(Error::new("StreamTape returned an unexpected media URL"));
    }
    Ok(())
}

fn validate_mp4upload_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https"
        || !matches!(host, "mp4upload.com" | "www.mp4upload.com")
        || !url.path().starts_with("/embed-")
        || !url.path().ends_with(".html")
    {
        return Err(Error::new("unexpected AnimeAv1 MP4Upload URL"));
    }
    Ok(())
}

fn validate_mp4upload_media_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https"
        || !(host == "mp4upload.com" || host.ends_with(".mp4upload.com"))
        || !url.path().ends_with("/video.mp4")
    {
        return Err(Error::new("MP4Upload returned an unexpected media URL"));
    }
    Ok(())
}

fn validate_dynamic_player_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    if url.scheme() != "https"
        || !matches!(
            url.host_str(),
            Some("voe.sx" | "byselapuix.com" | "animeav1.uns.bio")
        )
    {
        return Err(Error::new("unexpected AnimeAv1 player URL"));
    }
    Ok(())
}

fn media_url(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    let lower = value.to_ascii_lowercase();
    url.scheme() == "https"
        && host.contains('.')
        && host != "localhost"
        && url.port_or_known_default() == Some(443)
        && (lower.contains(".m3u8") || lower.contains(".mp4"))
}

fn forwarded_headers(values: &[(String, String)]) -> std::collections::BTreeMap<String, String> {
    values
        .iter()
        .filter(|(name, _)| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "cookie" | "origin" | "referer" | "user-agent"
            )
        })
        .cloned()
        .collect()
}

fn cookie_header(response: &WebViewExtractResponse, target: &str) -> Option<String> {
    let target = Url::parse(target).ok()?;
    let host = target.host_str()?;
    let path = target.path();
    let values: Vec<_> = response
        .cookies
        .iter()
        .filter(|cookie| {
            let domain = cookie.domain.trim_start_matches('.');
            (host == domain || host.ends_with(&format!(".{domain}")))
                && cookie
                    .path
                    .as_deref()
                    .is_none_or(|prefix| path.starts_with(prefix))
        })
        .map(|cookie| format!("{}={}", cookie.name, cookie.value))
        .collect();
    (!values.is_empty()).then(|| values.join("; "))
}

fn capture(needle: &str) -> WebViewRequestCapture {
    WebViewRequestCapture {
        url_contains: Some(needle.to_string()),
        limit: Some(16),
        ..WebViewRequestCapture::default()
    }
}

fn required_text(document: &Html, selector_text: &str) -> Result<String> {
    document
        .select(&selector(selector_text)?)
        .next()
        .map(|element| clean(&element.text().collect::<String>()))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::new(format!("AnimeAv1 is missing {selector_text}")))
}

fn clean(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn selector(value: &str) -> Result<Selector> {
    Selector::parse(value).map_err(|_| Error::new(format!("invalid selector {value:?}")))
}

fn regex_error(error: regex::Error) -> Error {
    Error::new(format!("invalid regex: {error}"))
}

fn url_error(error: url::ParseError) -> Error {
    Error::new(format!("invalid URL: {error}"))
}

#[cfg(target_arch = "wasm32")]
manatan_sdk::export_extension!(manatan_sdk::Extension::new().video("animeav1", AnimeAv1));

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn auto_keeps_audio_and_manual_choices_separate() {
        let choices = with_automatic_choices(deferred_mirrors(
            [("DUB", "dub"), ("SUB", "sub"), ("SUB", "backup")]
                .into_iter()
                .map(|(audio, id)| PlayerMirror {
                    language: audio.into(),
                    url: format!("https://streamtape.com/e/{id}"),
                })
                .collect(),
        ));
        assert_eq!(choices.len(), 4);
        assert!(choices[0].preferred);
        assert_eq!(
            choices[0].extra["alternatives"],
            serde_json::json!(["https://streamtape.com/e/backup"])
        );
        assert!(choices[1..]
            .iter()
            .all(|x| !x.extra.contains_key("alternatives") && !x.preferred));
        assert_eq!(choices[3].extra["audio"], "DUB");
    }

    #[test]
    fn complete_ranges_preserve_gaps_and_deduplicate_visible_links() {
        let html = r#"<a href="/media/show/1">1</a><script>data={episodes:[{id:10,number:1},{id:11,number:51},{id:12,number:220}],relations:[]}</script>"#;
        let episodes = parse_episodes(html, "/media/show").unwrap();
        let keys: Vec<_> = episodes.iter().map(|ep| ep.key.as_str()).collect();
        assert_eq!(keys, ["/media/show/220", "/media/show/51", "/media/show/1"]);
    }

    #[test]
    fn distinguish_empty_search_from_unrecognized_page() {
        let empty = parse_catalog(
            "pagination:{currentPage:1,recordsPerPage:20,totalPages:0,totalRecords:0}",
            1,
        )
        .unwrap();
        assert!(empty.entries.is_empty() && !empty.has_next_page);
        assert!(parse_catalog("<html>unavailable</html>", 1).is_err());
    }

    #[test]
    fn resolve_only_site_media_links() {
        assert_eq!(
            parse_link("https://animeav1.com/media/show/?q=1"),
            Some(("/media/show".into(), None))
        );
        assert_eq!(
            parse_link("https://animeav1.com/media/show/51#episode"),
            Some(("/media/show".into(), Some("/media/show/51".into())))
        );
        for bad in [
            "https://example.org/media/show",
            "https://animeav1.com/media/show/foo",
            "https://animeav1.com/catalogo",
        ] {
            assert!(parse_link(bad).is_none());
        }
    }

    #[test]
    fn mp4upload_accepts_video_elements_and_checks_host() {
        let url = "https://a1.mp4upload.com:183/d/movie/video.mp4";
        for html in [
            format!(r#"<video src="{url}"></video>"#),
            format!("<video><source src='{url}'></video>"),
            format!(r#"player({{src: "{url}"}})"#),
        ] {
            assert_eq!(parse_mp4upload_media_url(&html).unwrap(), url);
        }
        assert!(
            parse_mp4upload_media_url("<video src='https://example.org/video.mp4'></video>")
                .is_err()
        );
    }

    #[test]
    fn refresh_without_requested_changes_preserves_host_state() {
        let mut source = AnimeAv1;
        let result = source
            .refresh_episodes(manatan_sdk::CatalogRefreshRequest {
                item: CatalogItem::default(),
                entries: Vec::new(),
                fetch_details: false,
                fetch_entries: false,
            })
            .unwrap()
            .unwrap();
        assert!(result.item.is_none());
        assert!(result.entries.is_none());
    }
    use manatan_common::video::{parse_voe_media_url, parse_voe_redirect_url};

    #[test]
    fn deferred_mirrors_preserve_audio_and_prioritize_current_players() {
        let mirror = |language: &str, url: &str| PlayerMirror {
            language: language.into(),
            url: url.into(),
        };
        let streams = deferred_mirrors(vec![
            mirror("SUB", "https://streamtape.com/e/old"),
            mirror("DUB", "https://byselapuix.com/e/current"),
            mirror("DUB", "https://www.mp4upload.com/embed-current.html"),
            mirror("SUB", "https://byselapuix.com/e/current"),
            mirror("SUB", "https://byselapuix.com/e/current"),
            mirror("SUB", "https://www.mp4upload.com/embed-sub.html"),
        ]);
        assert_eq!(streams.len(), 5);
        assert!(streams.iter().all(|stream| stream.url.is_empty()));
        assert_eq!(
            streams[0].extra["mirrorUrl"],
            "https://www.mp4upload.com/embed-sub.html"
        );
        assert_eq!(streams[0].extra["audio"], "SUB");
        assert_eq!(
            streams[1].extra["mirrorUrl"],
            "https://byselapuix.com/e/current"
        );
        assert_eq!(streams[3].extra["audio"], "DUB");
        assert_eq!(
            streams[3].extra["mirrorUrl"],
            "https://www.mp4upload.com/embed-current.html"
        );
    }

    #[test]
    fn parses_catalog_details_episodes_and_direct_players() {
        let catalog = r#"<article class="group/item"><figure><img src="https://cdn.animeav1.com/covers/171.jpg"></figure><header><h3>Shingeki no Kyojin</h3></header><a href="/media/shingeki-no-kyojin"></a></article><a href="?page=2">Next</a>"#;
        let page = parse_catalog(catalog, 1).unwrap();
        assert_eq!(page.entries[0].title, "Shingeki no Kyojin");
        assert!(page.has_next_page);

        let details = r#"<h1>Shingeki no Kyojin</h1><figure><img alt="Shingeki Poster" src="https://cdn.animeav1.com/covers/171.jpg"></figure><div class="entry"><p>Humanity fights titans.</p></div><a href="/catalogo?genre=accion">Acción</a><a href="/media/shingeki-no-kyojin/1">Episode 1</a>"#;
        let item = parse_details(
            details,
            "/media/shingeki-no-kyojin",
            "https://animeav1.com/media/shingeki-no-kyojin",
        )
        .unwrap();
        assert_eq!(item.description.as_deref(), Some("Humanity fights titans."));
        let episodes = parse_episodes(details, &item.key).unwrap();
        assert_eq!(episodes[0].episode_number, Some(1.0));

        let episode = r#"embeds:{DUB:[{server:"HLS",url:"https://player.zilla-networks.com/play/dub123"},{server:"StreamTape",url:"https://streamtape.com/e/dub/"}],SUB:[{server:"HLS",url:"https://player.zilla-networks.com/play/sub123"},{server:"StreamTape",url:"https://streamtape.com/e/sub/"}]},downloads:{}"#;
        assert_eq!(
            parse_player_candidates(episode).unwrap(),
            vec![
                PlayerMirror {
                    language: "SUB".to_string(),
                    url: "https://streamtape.com/e/sub/".to_string(),
                },
                PlayerMirror {
                    language: "DUB".to_string(),
                    url: "https://streamtape.com/e/dub/".to_string(),
                }
            ]
        );
        let dynamic = parse_dynamic_candidates(
            r#"embeds:{DUB:[{server:"Byse",url:"https://byselapuix.com/e/dub"}],SUB:[{server:"Voe",url:"https://voe.sx/e/sub"},{server:"UPNShare",url:"https://animeav1.uns.bio/#sub"}]},downloads:{}"#,
        )
        .unwrap();
        assert_eq!(dynamic[0].language, "SUB");
        assert_eq!(dynamic[0].url, "https://voe.sx/e/sub");
        assert_eq!(
            parse_voe_redirect_url(
                "<script>window.location.href = 'https://derricknationtop.com/e/sub';</script>"
            )
            .unwrap(),
            "https://derricknationtop.com/e/sub"
        );
        let payload = r#"{"source":"https://media.example.com/master.m3u8"}"#;
        let inner = BASE64.encode(payload);
        let shifted: Vec<u8> = inner
            .bytes()
            .rev()
            .map(|byte| byte.wrapping_add(3))
            .collect();
        let outer = BASE64.encode(shifted);
        let encoded: String = outer
            .chars()
            .map(|character| match character {
                'A'..='Z' => (((character as u8 - b'A' + 13) % 26) + b'A') as char,
                'a'..='z' => (((character as u8 - b'a' + 13) % 26) + b'a') as char,
                _ => character,
            })
            .collect();
        assert_eq!(
            parse_voe_media_url(&format!(
                r#"<script type="application/json">["{encoded}"]</script>"#
            ))
            .unwrap(),
            "https://media.example.com/master.m3u8"
        );
        let mp4 = r#"embeds:{DUB:[{server:"MP4Upload",url:"https://www.mp4upload.com/embed-dub123.html"}],SUB:[{server:"MP4Upload",url:"https://www.mp4upload.com/embed-sub123.html"}]},downloads:{}"#;
        let mirrors = parse_mp4upload_candidates(mp4).unwrap();
        assert_eq!(mirrors[0].language, "SUB");
        assert_eq!(
            mirrors[0].url,
            "https://www.mp4upload.com/embed-sub123.html"
        );
        assert_eq!(
            parse_mp4upload_media_url(
                r#"player.setup({src: "https://a1.mp4upload.com:183/d/token/video.mp4"});"#
            )
            .unwrap(),
            "https://a1.mp4upload.com:183/d/token/video.mp4"
        );
        let player = r#"<script>document.getElementById('robotlink').innerHTML = '//streamtape.com/get_video?id'+ ('xcd=sub&expires=1&token=test').substring(2).substring(1);</script>"#;
        assert_eq!(
            parse_streamtape_media_url(player).unwrap(),
            "https://streamtape.com/get_video?id=sub&expires=1&token=test"
        );
    }

    #[test]
    fn rejects_cross_title_and_external_keys() {
        assert!(item_url("https://evil.example/media/foo").is_err());
        assert!(episode_url("/media/foo/not-a-number").is_err());
        assert!(validate_streamtape_url("https://streamtape.com.evil.example/e/id").is_err());
        assert!(
            validate_mp4upload_url("https://mp4upload.com.evil.example/embed-id.html").is_err()
        );
        assert!(validate_mp4upload_media_url("https://a1.mp4upload.com/d/id/video.mp4").is_ok());
        assert!(
            validate_streamtape_media_url("https://streamtape.com/get_video?id=abc&token=def")
                .is_ok()
        );
    }
}
