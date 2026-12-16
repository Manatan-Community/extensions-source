use manatan_common::video::{byse_response, unpack_player, verify_stream, voe_stream};
use std::{cmp::Ordering, collections::BTreeSet};

use manatan_sdk::{
    browser::{
        self, WebViewExtractRequest, WebViewExtractResponse, WebViewRequestCapture, WebViewSession,
        WebViewSessionPersistence, WebViewWaitUntil,
    },
    client::Client,
    CatalogItem, Error, FilterDefinition, ImageRequest, OptionItem, Paged, Result, VideoEpisode,
    VideoSource, VideoStream,
};
use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;
use url::Url;

const BASE_URL: &str = "https://www.anime-jl.net";
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";

#[derive(Default)]
pub struct AnimeJl;

impl AnimeJl {
    fn html(&self, url: &str) -> Result<String> {
        validate_site_url(url)?;
        self.remote_html(url, &format!("{BASE_URL}/"))
    }

    fn remote_html(&self, url: &str, referer: &str) -> Result<String> {
        // The host requires an explicit cookie scope to recover browser
        // challenges. Keep this confined to AnimeJL, not third-party players.
        let client = if validate_site_url(url).is_ok() {
            Client::browser().cookies_for(url)
        } else {
            Client::browser()
        };
        Ok(client
            .get(url)
            .header("Referer", referer)
            .header("User-Agent", BROWSER_USER_AGENT)
            .timeout_ms(30_000)
            .max_body_bytes(8 * 1024 * 1024)
            .send()?
            .error_for_status()?
            .text()?
            .to_string())
    }

    fn browse(
        &self,
        page: u32,
        order: &str,
        query: Option<&str>,
        dubbed: bool,
    ) -> Result<Paged<CatalogItem>> {
        let mut url = Url::parse(&format!("{BASE_URL}/animes")).map_err(url_error)?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("order", order);
            pairs.append_pair("page", &page.max(1).to_string());
            if dubbed {
                pairs.append_pair("genre[]", "46");
            }
            if let Some(query) = query.filter(|value| !value.trim().is_empty()) {
                pairs.append_pair("q", query.trim());
            }
        }
        parse_catalog(&self.html(url.as_str())?, page.max(1))
    }

    fn okru_streams(&self, embed_url: &str, episode_url: &str) -> Result<Vec<VideoStream>> {
        validate_player_url(embed_url)?;
        let body = self.remote_html(embed_url, episode_url)?;
        let master = parse_okru_stream(&body, embed_url)?;
        let response = Client::browser()
            .get(&master.url)
            .header("Referer", embed_url)
            .header("User-Agent", BROWSER_USER_AGENT)
            .timeout_ms(12000)
            .max_body_bytes(2 * 1024 * 1024)
            .send()?
            .error_for_status()?;
        let variants = okru_variants(&master, response.final_url(), response.text()?)?;
        if variants.is_empty() {
            return Ok(vec![master]);
        }
        Ok(variants)
    }

    fn embedded_mp4_stream(&self, embed_url: &str, episode_url: &str) -> Result<VideoStream> {
        validate_player_url(embed_url)?;
        let body = self.remote_html(embed_url, episode_url)?;
        let stream = parse_embedded_mp4_stream(&body, embed_url)?;
        ensure_full_length(&stream.url, embed_url)?;
        Ok(stream)
    }

    fn mp4upload_stream(&self, embed_url: &str, episode_url: &str) -> Result<VideoStream> {
        validate_player_url(embed_url)?;
        let body = self.remote_html(embed_url, episode_url)?;
        let stream = parse_mp4upload_stream(&body, embed_url)?;
        ensure_full_length(&stream.url, embed_url)?;
        Ok(stream)
    }

    fn streamtape_stream(&self, embed_url: &str, episode_url: &str) -> Result<VideoStream> {
        validate_player_url(embed_url)?;
        let body = self.remote_html(embed_url, episode_url)?;
        parse_streamtape_stream(&body, embed_url)
    }

    fn vidhide_streams(&self, embed_url: &str, episode_url: &str) -> Result<Vec<VideoStream>> {
        let response = Client::browser()
            .get(embed_url)
            .header("Referer", episode_url)
            .header("User-Agent", BROWSER_USER_AGENT)
            .timeout_ms(15_000)
            .max_body_bytes(4 * 1024 * 1024)
            .send()?
            .error_for_status()?;
        parse_vidhide_streams(response.text()?, response.final_url())
    }

    fn uqload_streams(&self, embed: &str, episode: &str) -> Result<Vec<VideoStream>> {
        validate_player_url(embed)?;
        let response = Client::browser()
            .get(embed)
            .header("Referer", episode)
            .header("User-Agent", BROWSER_USER_AGENT)
            .timeout_ms(12000)
            .max_body_bytes(4 * 1024 * 1024)
            .send()?
            .error_for_status()?;
        let html = response.text()?;
        if html.contains("File is no longer available") {
            return Err(Error::new("UQload file removed"));
        }
        if let Some(stream) = parse_uqload(html, response.final_url()) {
            return Ok(vec![stream]);
        }
        self.capture_player(embed, episode)
    }

    fn capture_player(&self, embed_url: &str, episode_url: &str) -> Result<Vec<VideoStream>> {
        validate_player_url(embed_url)?;
        let response: WebViewExtractResponse = browser::extract(&WebViewExtractRequest {
            url: embed_url.to_string(),
            method: Default::default(),
            body: None,
            cookie_url: None,
            session: Some(WebViewSession {
                id: "animejl-player".to_string(),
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
            headless: Some(true),
            capture_requests: vec![capture(".m3u8"), capture(".mp4")],
            capture_events: Vec::new(),
            cookies: true,
            preload_scripts: Vec::new(),
        })?;
        captured_streams(&response, embed_url)
    }
}

impl VideoSource for AnimeJl {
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
        self.browse(page, "rating", None, false)
    }

    fn latest(&mut self, page: u32) -> Result<Paged<CatalogItem>> {
        self.browse(page, "updated", None, false)
    }

    fn search(&mut self, query: &str, page: u32, filters: &Value) -> Result<Paged<CatalogItem>> {
        self.browse(
            page,
            "rating",
            Some(query),
            filters.get("audio").and_then(Value::as_str) == Some("dub"),
        )
    }

    fn filters(&mut self) -> Result<Vec<FilterDefinition>> {
        Ok(vec![FilterDefinition::Select {
            id: "audio".into(),
            name: "Audio".into(),
            options: [("Todos", ""), ("Doblaje (Latino / Castellano)", "dub")]
                .into_iter()
                .map(|(label, value)| OptionItem {
                    label: label.into(),
                    value: value.into(),
                })
                .collect(),
            default_index: 0,
        }])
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
            return Err(Error::new("episode does not belong to this AnimeJL title"));
        }
        let candidates = parse_player_candidates(&self.html(&episode_url)?)?;
        if candidates.is_empty() {
            return Err(Error::new("AnimeJL returned no supported playback mirrors"));
        }
        let mut errors = Vec::new();
        for candidate in &candidates {
            let host = Url::parse(candidate)
                .ok()
                .and_then(|url| url.host_str().map(ToString::to_string))
                .unwrap_or_default();
            let result = match host.as_str() {
                "voe.sx" => {
                    voe_stream(candidate, &episode_url, BROWSER_USER_AGENT).map(|mut stream| {
                        stream.name = Some("AnimeJL Voe".into());
                        vec![stream]
                    })
                }
                "vidhidepre.com" | "callistanise.com" => {
                    self.vidhide_streams(candidate, &episode_url)
                }
                "bysezoxexe.com" => byse_response(candidate, &episode_url, BROWSER_USER_AGENT)
                    .and_then(|response| captured_streams(&response, &response.final_url)),
                "sendvid.com" | "www.sendvid.com" | "www.4shared.com" => self
                    .embedded_mp4_stream(candidate, &episode_url)
                    .map(|stream| vec![stream]),
                "streamtape.com" => self
                    .streamtape_stream(candidate, &episode_url)
                    .map(|stream| vec![stream]),
                "mp4upload.com" | "www.mp4upload.com" => self
                    .mp4upload_stream(candidate, &episode_url)
                    .map(|stream| vec![stream]),
                "ok.ru" | "www.ok.ru" => {
                    retry_transport(|| self.okru_streams(candidate, &episode_url))
                }
                host if host.starts_with("uqload.") => {
                    retry_transport(|| self.uqload_streams(candidate, &episode_url))
                }
                _ => self.capture_player(candidate, &episode_url),
            };
            match result {
                Ok(streams) if !streams.is_empty() => {
                    // A master lists alternative encodes of the same video.
                    // Probe in quality order until one works, then offer the remaining choices.
                    let mut valid = Vec::new();
                    for mut stream in streams {
                        let variant = stream.quality.is_some()
                            && matches!(host.as_str(), "ok.ru" | "www.ok.ru");
                        if !variant || valid.is_empty() {
                            if let Err(error) = verify_stream(&stream) {
                                errors.push(format!("{host}: {error}"));
                                continue;
                            }
                        }
                        if variant {
                            stream.preferred = valid.is_empty();
                        }
                        stream.name = Some(format!(
                            "{} · {}",
                            edition_label(&item.title),
                            stream.name.as_deref().unwrap_or("AnimeJL")
                        ));
                        valid.push(stream);
                    }
                    if !valid.is_empty() {
                        return Ok(valid);
                    }
                }
                Ok(_) => errors.push(format!("{host} returned no media")),
                Err(error) => errors.push(format!("{host}: {error}")),
            }
        }
        Err(Error::new(format!(
            "AnimeJL playback mirrors failed: {}",
            errors.join("; ")
        )))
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
    let cards = selector("ul.ListAnimes li article.Anime")?;
    let link = selector("a[href*='/anime/']")?;
    let title = selector("h3.Title")?;
    let image = selector("div.Image figure img")?;
    if document.select(&cards).next().is_none() {
        if document
            .select(&selector("ul.ListAnimes h2")?)
            .any(|heading| {
                clean(&heading.text().collect::<String>()).contains("no se han agregado")
            })
        {
            return Ok(Paged::new(Vec::new(), false));
        }
        return Err(Error::new("AnimeJL returned an unsupported catalog page"));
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
        let Some(title) = card
            .select(&title)
            .next()
            .map(|element| clean(&element.text().collect::<String>()))
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        items.push(CatalogItem {
            key: key.clone(),
            title,
            url: Some(format!("{BASE_URL}{key}")),
            cover: card.select(&image).next().and_then(image_request),
            language: Some("es".to_string()),
            content_rating: Some("suggestive".to_string()),
            ..CatalogItem::default()
        });
    }
    let next = format!("page={}", page + 1);
    Ok(Paged::new(items, html.contains(&next)))
}

fn parse_details(html: &str, key: &str, url: &str) -> Result<CatalogItem> {
    let document = Html::parse_document(html);
    let title = required_text(&document, ".Ficha.fchlt .Container > h1.Title")?;
    let cover = document
        .select(&selector(".AnimeCover .Image figure img")?)
        .next()
        .and_then(image_request);
    let description = document
        .select(&selector("main.Main .Description")?)
        .next()
        .map(|element| clean(&element.text().collect::<String>()))
        .filter(|value| !value.is_empty());
    let tags = document
        .select(&selector("nav.Nvgnrs a")?)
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
    let payload = Regex::new(r#"(?s)var\s+episodes\s*=\s*\[(.*?)\];"#)
        .map_err(regex_error)?
        .captures(html)
        .and_then(|capture| capture.get(1))
        .map(|value| value.as_str())
        .ok_or_else(|| Error::new("AnimeJL episode registry was not found"))?;
    let record =
        Regex::new(r#"\[\s*([0-9]+(?:\.[0-9]+)?)\s*,\s*"([^"]+)""#).map_err(regex_error)?;
    let mut episodes = Vec::new();
    for capture in record.captures_iter(payload) {
        let Some(number) = capture.get(1).and_then(|value| value.as_str().parse().ok()) else {
            continue;
        };
        let Some(slug) = capture.get(2).map(|value| value.as_str()) else {
            continue;
        };
        if !valid_slug(slug) {
            continue;
        }
        let key = format!("{}/{}", item_key.trim_end_matches('/'), slug);
        episodes.push(VideoEpisode {
            key: key.clone(),
            title: Some(if slug.starts_with("episodio-") {
                format!("Episode {number}")
            } else {
                slug.replace('-', " ")
            }),
            episode_number: Some(number),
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

fn parse_player_candidates(html: &str) -> Result<Vec<String>> {
    let iframe =
        Regex::new(r#"video\[\d+\]\s*=\s*'<iframe\s+src=\"([^\"]+)\""#).map_err(regex_error)?;
    let mut candidates: Vec<_> = iframe
        .captures_iter(html)
        .filter_map(|capture| capture.get(1).map(|value| value.as_str().to_string()))
        .filter(|url| !url.contains("hqq."))
        .filter(|url| validate_player_url(url).is_ok())
        .collect();
    candidates.sort_by_key(|url| player_priority(url));
    let mut seen = BTreeSet::new();
    candidates.retain(|value| seen.insert(value.clone()));
    candidates.truncate(12);
    Ok(candidates)
}

fn edition_label(title: &str) -> &str {
    let title = title.to_lowercase();
    if title.contains("castellano") {
        "Español Castellano"
    } else if title.contains("latino") {
        "Español Latino"
    } else {
        "Japonés (Subtitulado)"
    }
}

fn parse_vidhide_streams(html: &str, referer: &str) -> Result<Vec<VideoStream>> {
    let script = unpack_player(html)?;
    let regex = Regex::new(r#"\"hls[234]\"\s*:\s*\"(https://[^\"]+)\""#).map_err(regex_error)?;
    let mut streams = Vec::new();
    for capture in regex.captures_iter(&script) {
        let url = capture[1].replace("\\/", "/");
        let parsed = Url::parse(&url).map_err(url_error)?;
        let host = parsed.host_str().unwrap_or_default();
        if parsed.scheme() != "https"
            || !(host.ends_with(".orchidcrestperformance.sbs")
                || host.ends_with(".dramiyos-cdn.com"))
        {
            continue;
        }
        streams.push(VideoStream {
            url,
            name: Some("AnimeJL VidHide".into()),
            format: Some("hls".into()),
            is_hls: true,
            requires_proxy: true,
            initialized: true,
            headers: [
                ("Referer".into(), referer.into()),
                ("User-Agent".into(), BROWSER_USER_AGENT.into()),
            ]
            .into_iter()
            .collect(),
            ..VideoStream::default()
        });
    }
    if streams.is_empty() {
        return Err(Error::new("VidHide did not publish supported HLS sources"));
    }
    Ok(streams)
}

// Only replay idempotent player lookups on a failed transport. A server
// response (including 404), policy denial or parse error goes to the next mirror.
fn retry_transport<T>(mut request: impl FnMut() -> Result<T>) -> Result<T> {
    match request() {
        Err(error) if error.message.contains("error sending request for url") => request(),
        result => result,
    }
}

fn parse_uqload(html: &str, referer: &str) -> Option<VideoStream> {
    let script = unpack_player(html).ok()?;
    uqload_source(&script, referer)
}

fn uqload_source(script: &str, referer: &str) -> Option<VideoStream> {
    let source = Regex::new(r#"sources\s*:\s*\[\s*\{\s*file\s*:\s*"([^"]+)""#).ok()?;
    let url = Url::parse(&source.captures(script)?[1]).ok()?;
    if url.scheme() != "https"
        || !url.host_str()?.ends_with(".uqload.vc")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let is_hls = url.path().ends_with(".m3u8");
    if !is_hls && !url.path().ends_with(".mp4") {
        return None;
    }
    Some(VideoStream {
        url: url.to_string(),
        name: Some("AnimeJL UQload".into()),
        format: Some(if is_hls { "hls" } else { "mp4" }.into()),
        is_hls,
        requires_proxy: true,
        preferred: true,
        initialized: true,
        headers: [
            ("Referer".into(), referer.into()),
            ("User-Agent".into(), BROWSER_USER_AGENT.into()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    })
}

fn okru_variants(master: &VideoStream, base: &str, playlist: &str) -> Result<Vec<VideoStream>> {
    if playlist.contains("#EXT-X-MEDIA:") {
        return Ok(Vec::new());
    }
    let base = Url::parse(base).map_err(url_error)?;
    let mut variants = Vec::new();
    let mut height = None;
    for line in playlist.lines().map(str::trim) {
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            height = attrs.split(',').find_map(|a| {
                a.trim()
                    .strip_prefix("RESOLUTION=")?
                    .split_once('x')?
                    .1
                    .parse::<u32>()
                    .ok()
            });
        } else if !line.is_empty() && !line.starts_with('#') {
            let Some(h) = height.take() else { continue };
            let Ok(url) = base.join(line) else { continue };
            if validate_okcdn_url(url.as_str()).is_err() || url.origin() != base.origin() {
                continue;
            }
            let label = format!("{h}p");
            variants.push((
                h,
                VideoStream {
                    url: url.to_string(),
                    quality: Some(label.clone()),
                    name: Some(format!("AnimeJL OK.ru {label}")),
                    preferred: false,
                    ..master.clone()
                },
            ));
        }
    }
    variants.sort_by_key(|(h, _)| std::cmp::Reverse(*h));
    variants.dedup_by_key(|(h, _)| *h);
    Ok(variants.into_iter().take(10).map(|(_, v)| v).collect())
}

fn parse_okru_stream(html: &str, embed_url: &str) -> Result<VideoStream> {
    let encoded = Regex::new(r#"(?:hlsManifestUrl|ondemandHls)&quot;:&quot;([^&]+)&quot;"#)
        .map_err(regex_error)?
        .captures(html)
        .and_then(|capture| capture.get(1))
        .map(|value| value.as_str())
        .ok_or_else(|| Error::new("OK.ru did not publish an HLS manifest"))?;
    let url: String = serde_json::from_str(&format!("\"{encoded}\""))
        .map_err(|error| Error::new(format!("invalid OK.ru manifest URL: {error}")))?;
    validate_okcdn_url(&url)?;
    Ok(VideoStream {
        url,
        name: Some("AnimeJL OK.ru".to_string()),
        format: Some("hls".to_string()),
        is_hls: true,
        requires_proxy: true,
        preferred: true,
        initialized: true,
        headers: [
            ("Referer".to_string(), embed_url.to_string()),
            ("User-Agent".to_string(), BROWSER_USER_AGENT.to_string()),
        ]
        .into_iter()
        .collect(),
        ..VideoStream::default()
    })
}

fn parse_mp4upload_stream(html: &str, embed_url: &str) -> Result<VideoStream> {
    let url = Regex::new(r#"src:\s*\"(https://[^\"]+/video\.mp4(?:\?[^\"]*)?)\""#)
        .map_err(regex_error)?
        .captures(html)
        .and_then(|capture| capture.get(1))
        .map(|value| value.as_str().to_string())
        .ok_or_else(|| Error::new("MP4Upload did not publish an MP4 source"))?;
    validate_mp4upload_media_url(&url)?;
    Ok(VideoStream {
        url,
        name: Some("AnimeJL MP4Upload".to_string()),
        format: Some("mp4".to_string()),
        requires_proxy: true,
        preferred: true,
        initialized: true,
        headers: [
            ("Referer".to_string(), embed_url.to_string()),
            ("User-Agent".to_string(), BROWSER_USER_AGENT.to_string()),
        ]
        .into_iter()
        .collect(),
        ..VideoStream::default()
    })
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

fn parse_embedded_mp4_stream(html: &str, embed_url: &str) -> Result<VideoStream> {
    let four_shared =
        Url::parse(embed_url).map_err(url_error)?.host_str() == Some("www.4shared.com");
    let provider = if four_shared { "4shared" } else { "Sendvid" };
    let document = Html::parse_document(html);
    let url = document
        .select(&selector("video source[src], source#video_source[src]")?)
        .filter_map(|element| element.value().attr("src"))
        .find(|url| {
            if !four_shared {
                return validate_sendvid_media_url(url).is_ok();
            }
            Url::parse(url).is_ok_and(|u| {
                u.scheme() == "https"
                    && u.port().is_none()
                    && u.username().is_empty()
                    && u.password().is_none()
                    && u.host_str()
                        .is_some_and(|host| host.ends_with(".4shared.com"))
                    && u.path().ends_with(".mp4")
            })
        })
        .ok_or_else(|| Error::new(format!("{provider} did not publish an MP4 source")))?;
    Ok(VideoStream {
        url: url.to_string(),
        name: Some(format!("AnimeJL {provider}")),
        format: Some("mp4".to_string()),
        requires_proxy: true,
        preferred: true,
        initialized: true,
        headers: [
            ("Referer".to_string(), embed_url.to_string()),
            ("User-Agent".to_string(), BROWSER_USER_AGENT.to_string()),
        ]
        .into_iter()
        .collect(),
        ..VideoStream::default()
    })
}

fn parse_streamtape_stream(html: &str, embed_url: &str) -> Result<VideoStream> {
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
    let url = format!("https:{prefix}{suffix}");
    validate_streamtape_media_url(&url)?;
    Ok(VideoStream {
        url,
        name: Some("AnimeJL StreamTape".to_string()),
        format: Some("mp4".to_string()),
        requires_proxy: true,
        preferred: true,
        initialized: true,
        headers: [
            ("Referer".to_string(), embed_url.to_string()),
            ("User-Agent".to_string(), BROWSER_USER_AGENT.to_string()),
        ]
        .into_iter()
        .collect(),
        ..VideoStream::default()
    })
}

fn captured_streams(
    response: &WebViewExtractResponse,
    embed_url: &str,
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
            headers.insert("Referer".to_string(), embed_url.to_string());
            headers
                .entry("User-Agent".to_string())
                .or_insert_with(|| BROWSER_USER_AGENT.to_string());
            if let Some(cookie) = cookie_header(response, &url) {
                headers.insert("Cookie".to_string(), cookie);
            }
            VideoStream {
                url,
                name: Some("AnimeJL mirror".to_string()),
                format: Some(if is_hls { "hls" } else { "mp4" }.to_string()),
                is_hls,
                requires_proxy: true,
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
        .and_then(absolute_site_url)
        .map(|url| ImageRequest::get(url).header("Referer", format!("{BASE_URL}/")))
}

fn item_key(value: &str) -> Option<String> {
    let url = Url::parse(BASE_URL).ok()?.join(value).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("www.anime-jl.net") {
        return None;
    }
    let parts: Vec<_> = url
        .path()
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    (parts.len() == 3 && parts[0] == "anime" && parts[1].parse::<u64>().is_ok())
        .then(|| format!("/anime/{}/{}", parts[1], parts[2]))
}

fn item_url(key: &str) -> Result<String> {
    if item_key(key).as_deref() != Some(key) {
        return Err(Error::new("invalid AnimeJL item key"));
    }
    Ok(format!("{BASE_URL}{key}"))
}

fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && slug.bytes().any(|b| b.is_ascii_alphanumeric())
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
    if !path.starts_with("/anime/") {
        return None;
    }
    if let Some(key) = item_key(path) {
        return Some((key, None));
    }
    let (parent, slug) = path.rsplit_once('/')?;
    let key = item_key(parent)?;
    (parent == key && valid_slug(slug)).then(|| (key, Some(path.to_owned())))
}

fn episode_url(key: &str) -> Result<String> {
    if !parse_link(&format!("{BASE_URL}{key}"))
        .is_some_and(|(_, episode)| episode.as_deref() == Some(key))
    {
        return Err(Error::new("invalid AnimeJL episode key"));
    }
    Ok(format!("{BASE_URL}{key}"))
}

fn absolute_site_url(value: &str) -> Option<String> {
    let url = Url::parse(BASE_URL).ok()?.join(value).ok()?;
    (url.scheme() == "https" && url.host_str() == Some("www.anime-jl.net")).then(|| url.to_string())
}

fn validate_site_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    if url.scheme() != "https" || url.host_str() != Some("www.anime-jl.net") {
        return Err(Error::new("unexpected AnimeJL URL"));
    }
    Ok(())
}

fn validate_player_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https"
        || !matches!(
            host,
            "ok.ru"
                | "www.ok.ru"
                | "uqload.com"
                | "www.uqload.com"
                | "videovard.sx"
                | "www.videovard.sx"
                | "sbfull.com"
                | "www.sbfull.com"
                | "animejl.top"
                | "www.animejl.top"
                | "sendvid.com"
                | "www.sendvid.com"
                | "www.4shared.com"
                | "streamtape.com"
                | "flaswish.com"
                | "voe.sx"
                | "uqload.io"
                | "uqload.co"
                | "uqload.ws"
                | "uqload.vc"
                | "uqload.is"
                | "uqload.net"
                | "uqload.cx"
                | "www.mp4upload.com"
                | "mp4upload.com"
                | "bysezoxexe.com"
                | "vidhidepre.com"
                | "callistanise.com"
                | "strwish.com"
                | "dhtpre.com"
                | "iplayerhls.com"
                | "listeamed.net"
                | "mivalyo.com"
                | "hglink.to"
                | "savefiles.com"
                | "mxdrop.to"
                | "powvideo.org"
                | "streamplay.to"
        )
    {
        return Err(Error::new("unexpected AnimeJL player URL"));
    }
    Ok(())
}

fn validate_okcdn_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    let host = url.host_str().unwrap_or_default();
    // OK rotates otherwise identical HLS playlists between these CDN pools.
    // Only accept its numbered edge nodes on the shared VK domain.
    let numbered = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let ok_edge = host
        .strip_suffix(".vkuser.net")
        .and_then(|node| node.strip_prefix("ok"))
        .and_then(|node| node.split_once('-'))
        .is_some_and(|(pool, edge)| numbered(pool) && numbered(edge));
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !(host == "okcdn.ru" || host.ends_with(".okcdn.ru") || ok_edge)
    {
        return Err(Error::new("OK.ru returned an unexpected media URL"));
    }
    Ok(())
}

fn player_priority(value: &str) -> u8 {
    Url::parse(value)
        .ok()
        .and_then(|url| url.host_str().map(ToString::to_string))
        .map(|host| match host.as_str() {
            "voe.sx" => 2,
            "ok.ru" | "www.ok.ru" => 1,
            "bysezoxexe.com" => 2,
            "vidhidepre.com" | "callistanise.com" => 3,
            "streamtape.com" => 3,
            "sendvid.com" | "www.sendvid.com" | "www.4shared.com" => 4,
            "mp4upload.com" | "www.mp4upload.com" => 5,
            host if host.starts_with("uqload.") => 2,
            "videovard.sx" | "www.videovard.sx" => 7,
            "sbfull.com" | "www.sbfull.com" => 8,
            _ => 9,
        })
        .unwrap_or(9)
}

fn capture(needle: &str) -> WebViewRequestCapture {
    WebViewRequestCapture {
        url_contains: Some(needle.to_string()),
        limit: Some(12),
        ..WebViewRequestCapture::default()
    }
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
        && (lower.contains(".m3u8") || lower.contains(".mp4"))
}

fn validate_sendvid_media_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https"
        || !(host == "sendvid.com" || host.ends_with(".sendvid.com"))
        || !url.path().to_ascii_lowercase().ends_with(".mp4")
    {
        return Err(Error::new("Sendvid returned an unexpected media URL"));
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

fn required_text(document: &Html, selector_text: &str) -> Result<String> {
    document
        .select(&selector(selector_text)?)
        .next()
        .map(|element| clean(&element.text().collect::<String>()))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::new(format!("AnimeJL is missing {selector_text}")))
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
manatan_sdk::export_extension!(manatan_sdk::Extension::new().video("animejl", AnimeJl));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declares_media_origins_used_by_current_mirrors() {
        let manifest: Value = serde_json::from_str(include_str!("../manifest.json")).unwrap();
        let origins = manifest["permissions"]["network"]["allow"]
            .as_array()
            .unwrap();
        for origin in [
            "https://*.vkuser.net",
            "https://*.uqload.vc",
            "https://n1mwq.org",
            "https://*.owphbf24.com",
            "https://derricknationtop.com",
            "https://*.cloudwindow-route.com",
        ] {
            assert!(
                origins.iter().any(|value| value.as_str() == Some(origin)),
                "missing media permission: {origin}"
            );
        }
        assert_eq!(manifest["sources"][0]["capabilities"]["filters"], true);
    }

    #[test]
    fn preserves_distinct_mirrors_on_the_same_host() {
        let html = r#"video[0] = '<iframe src="https://voe.sx/e/removed"></iframe>'; video[1] = '<iframe src="https://voe.sx/e/working"></iframe>';"#;
        assert_eq!(parse_player_candidates(html).unwrap().len(), 2);
    }

    #[test]
    fn extracts_vidhide_txt_playlists_and_labels_dub_editions() {
        let packed = r#"eval(function(p,a,c,k,e,d){return p}('0={"1":"https://media.orchidcrestperformance.sbs/master.txt"};',2,2,'links|hls3'.split('|')))"#;
        let streams =
            parse_vidhide_streams(packed, "https://callistanise.com/embed/example").unwrap();
        assert_eq!(
            streams[0].url,
            "https://media.orchidcrestperformance.sbs/master.txt"
        );
        assert!(streams[0].is_hls);
        assert_eq!(
            streams[0].headers["Referer"],
            "https://callistanise.com/embed/example"
        );
        assert_eq!(
            edition_label("Kanojo, Okarishimasu Temporada 5 Latino"),
            "Español Latino"
        );
        assert_eq!(
            edition_label("Dragon Ball Daima Castellano"),
            "Español Castellano"
        );
    }

    #[test]
    fn parses_catalog_details_and_episodes() {
        let catalog = r#"<ul class="ListAnimes"><li><article class="Anime"><a href="https://www.anime-jl.net/anime/512/example"><div class="Image"><figure><img src="/storage/cover.jpg"></figure></div><h3 class="Title">Example</h3></a></article></li></ul><a href="?page=2">2</a>"#;
        let page = parse_catalog(catalog, 1).unwrap();
        assert_eq!(page.entries[0].title, "Example");
        assert!(page.has_next_page);

        let details = r#"<div class="Ficha fchlt"><div class="Container"><h1 class="Title">Example</h1></div></div><div class="AnimeCover"><div class="Image"><figure><img src="/storage/cover.jpg"></figure></div></div><main class="Main"><nav class="Nvgnrs"><a>Drama</a></nav><div class="Description">A story.</div></main><script>var episodes = [[2,"episodio-2","x",""] ,[1,"episodio-1","x",""]];</script>"#;
        let item = parse_details(
            details,
            "/anime/512/example",
            "https://www.anime-jl.net/anime/512/example",
        )
        .unwrap();
        assert_eq!(item.description.as_deref(), Some("A story."));
        let episodes = parse_episodes(details, &item.key).unwrap();
        assert_eq!(episodes.len(), 2);
        assert_eq!(episodes[0].episode_number, Some(2.0));
    }

    #[test]
    fn prefers_okru_and_decodes_its_hls_manifest() {
        let html = r#"video[0] = '<iframe src="https://hqq.to/e/nope" frameborder="0"></iframe>'; video[1] = '<iframe src="https://uqload.com/embed-id.html" frameborder="0"></iframe>'; video[2] = '<iframe src="https://ok.ru/videoembed/123" frameborder="0"></iframe>';"#;
        let candidates = parse_player_candidates(html).unwrap();
        assert_eq!(candidates[0], "https://ok.ru/videoembed/123");
        assert!(!candidates.iter().any(|value| value.contains("hqq")));

        let ok = r#"hlsManifestUrl&quot;:&quot;https://vd296.okcdn.ru/video.m3u8?cmd=videoPlayerCdn\u0026id=123&quot;"#;
        let stream = parse_okru_stream(ok, &candidates[0]).unwrap();
        assert_eq!(
            stream.url,
            "https://vd296.okcdn.ru/video.m3u8?cmd=videoPlayerCdn&id=123"
        );
        assert!(stream.is_hls);
        assert_eq!(
            stream.headers.get("User-Agent").map(String::as_str),
            Some(BROWSER_USER_AGENT)
        );
    }

    #[test]
    fn selects_sendvid_fallback_and_parses_its_mp4() {
        let html = r#"video[0] = '<iframe src="https://sendvid.com/embed/09s3htlt" frameborder="0"></iframe>';"#;
        let candidates = parse_player_candidates(html).unwrap();
        assert_eq!(candidates[0], "https://sendvid.com/embed/09s3htlt");

        let player = r#"<video><source id="video_source" src="https://videos2.sendvid.com/3a/6d/09s3htlt.mp4?token=test" type="video/mp4"></video>"#;
        let stream = parse_embedded_mp4_stream(player, &candidates[0]).unwrap();
        assert_eq!(
            stream.url,
            "https://videos2.sendvid.com/3a/6d/09s3htlt.mp4?token=test"
        );
        assert_eq!(stream.format.as_deref(), Some("mp4"));
    }

    #[test]
    fn decodes_current_okru_and_mp4upload_players() {
        let ok =
            r#"ondemandHls&quot;:&quot;https://vd196.okcdn.ru/path/video.m3u8?x=1\u0026y=2&quot;"#;
        assert_eq!(
            parse_okru_stream(ok, "https://ok.ru/videoembed/123")
                .unwrap()
                .url,
            "https://vd196.okcdn.ru/path/video.m3u8?x=1&y=2"
        );
        let mp4 = r#"player.setup({src: "https://a1.mp4upload.com:183/d/token/video.mp4"});"#;
        assert_eq!(
            parse_mp4upload_stream(mp4, "https://www.mp4upload.com/embed-id.html")
                .unwrap()
                .url,
            "https://a1.mp4upload.com:183/d/token/video.mp4"
        );
    }

    #[test]
    fn distinguishes_empty_search_from_broken_pages() {
        let page = parse_catalog(r#"<ul class="ListAnimes"><h2>Aun no se han agregado juegos pc con estos filtros.</h2></ul>"#,1).unwrap();
        assert!(page.entries.is_empty() && !page.has_next_page);
        assert!(parse_catalog("<html>Site unavailable</html>", 1).is_err());
    }

    #[test]
    fn resolves_movie_and_episode_links_against_the_registry() {
        let key = "/anime/42/example";
        let html = r#"var episodes = [
            [1, "sub-espanol"],[2,"pelicula-1"],[3,"episodio-3"],[4,"../bad"],
        ];"#;
        let episodes = parse_episodes(html, key).unwrap();
        assert_eq!(episodes.len(), 3);
        for ep in episodes {
            let url = episode_url(&ep.key).unwrap();
            assert_eq!(
                parse_link(&format!("{url}/?q=1")),
                Some((key.into(), Some(ep.key)))
            );
        }
        assert_eq!(
            parse_link(&format!("{BASE_URL}{key}")),
            Some((key.into(), None))
        );
        assert!(parse_link("https://unrelated.test/anime/42/example").is_none());
        assert!(episode_url("/anime/42/example/bad/slug").is_err());
        assert!(episode_url("/anime/42/example/..").is_err());
    }

    #[test]
    fn ranks_relative_variants_and_keeps_external_audio_attached() {
        let master = VideoStream {
            is_hls: true,
            ..Default::default()
        };
        let base = "https://video.okcdn.ru/path/master.m3u8";
        let body="#EXTM3U\n#EXT-X-STREAM-INF:RESOLUTION=320x180\nlow\n#EXT-X-STREAM-INF:RESOLUTION=1280x720\nhigh\n#EXT-X-STREAM-INF:RESOLUTION=1440x900\nhttps://other.test/unrelated";
        let variants = okru_variants(&master, base, body).unwrap();
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0].url, "https://video.okcdn.ru/path/high");
        assert_eq!(variants[0].quality.as_deref(), Some("720p"));
        assert!(
            okru_variants(&master, base, &format!("#EXT-X-MEDIA:TYPE=AUDIO\n{body}"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn keeps_embedded_movie_sources_on_their_provider() {
        let player = "https://www.4shared.com/web/embed/file/example";
        let html = r#"<video><source src="https://dc1.4shared.com/path/preview.mp4"></video>"#;
        assert!(parse_embedded_mp4_stream(html, player).is_ok());
        assert!(parse_embedded_mp4_stream(
            &html.replace("4shared.com", "4shared.com.other.test"),
            player
        )
        .is_err());
        assert!(parse_embedded_mp4_stream(html, "https://sendvid.com/embed/example").is_err());
    }

    #[test]
    fn selects_only_uqload_player_media() {
        let script =
            r#"sources:[{file:"https://strm1.uqload.vc/video.m3u8"}],tracks:[{file:"/empty.srt"}]"#;
        let embed = "https://uqload.vc/embed-test.html";
        assert!(uqload_source(script, embed).unwrap().is_hls);
        assert!(uqload_source(&script.replace("uqload.vc", "uqload.vc.example"), embed).is_none());
        assert!(uqload_source(&script.replace("sources", "tracks"), embed).is_none());
        for domain in ["uqload.co", "uqload.ws"] {
            assert!(validate_player_url(&format!("https://{domain}/embed-test.html")).is_ok());
        }
    }

    #[test]
    fn only_retries_transport_errors_once() {
        for (message, expected) in [("HTTP 404", 1), ("error sending request for url", 2)] {
            let mut calls = 0;
            let result: Result<()> = retry_transport(|| {
                calls += 1;
                Err(Error::new(message))
            });
            assert!(result.is_err());
            assert_eq!(calls, expected);
        }
    }

    #[test]
    fn accepts_rotating_ok_edges_without_accepting_unrelated_vk_hosts() {
        let player = r#"ondemandHls&quot;:&quot;https://ok6-29.vkuser.net/master.m3u8&quot;"#;
        let stream = parse_okru_stream(player, "https://ok.ru/videoembed/1").unwrap();
        let playlist = "#EXTM3U\n#EXT-X-STREAM-INF:RESOLUTION=1280x720\nvideo.m3u8";
        let variants = okru_variants(&stream, &stream.url, playlist).unwrap();
        assert_eq!(variants[0].url, "https://ok6-29.vkuser.net/video.m3u8");
        for host in [
            "vkuser.net",
            "other.vkuser.net",
            "ok6-.vkuser.net",
            "ok6-29.vkuser.net.example",
            "ok6-29.vkuser.net:8080",
        ] {
            assert!(validate_okcdn_url(&format!("https://{host}/video.m3u8")).is_err());
        }
    }

    #[test]
    fn rejects_external_content_and_media_urls() {
        assert!(item_url("https://evil.example/anime/1/nope").is_err());
        assert!(validate_okcdn_url("https://okcdn.ru.evil.example/video.m3u8").is_err());
        assert!(validate_sendvid_media_url("https://sendvid.com.evil.example/a.mp4").is_err());
        assert!(
            validate_mp4upload_media_url("https://mp4upload.com.evil.example/video.mp4").is_err()
        );
        assert!(validate_player_url("https://sendvid.com/embed/id").is_ok());
        assert!(validate_player_url("https://uqload.cx/embed-id.html").is_ok());
    }
}
