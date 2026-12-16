use std::collections::BTreeSet;

use manatan_sdk::{
    browser::{
        self, WebViewExtractRequest, WebViewExtractResponse, WebViewRequestCapture, WebViewSession,
        WebViewSessionPersistence, WebViewWaitUntil,
    },
    client::Client,
    CatalogItem, Error, FilterDefinition, ImageRequest, MediaTrack, OptionItem, Paged, Result,
    VideoEpisode, VideoSource, VideoStream,
};
use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;
use url::Url;

const BASE_URL: &str = "https://asianctv.in";

#[derive(Default)]
pub struct AsianCtv;

impl AsianCtv {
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

    fn listing_page(&self, url: &str) -> Result<Paged<CatalogItem>> {
        let html = self.html(url)?;
        parse_catalog_page(&html)
    }

    fn latest_page(&self, url: &str) -> Result<Paged<CatalogItem>> {
        let html = self.html(url)?;
        parse_latest_page(&html)
    }

    fn capture_player(&self, player_url: &str, episode_url: &str) -> Result<Vec<VideoStream>> {
        validate_player_url(player_url)?;
        if player_host(player_url)? == "catalog.dramavibe.cfd" {
            return self.dramavibe_streams(player_url, episode_url);
        }
        if let Ok(streams) = self.player_api_streams(player_url, episode_url) {
            return Ok(streams);
        }
        let response: WebViewExtractResponse = browser::extract(&WebViewExtractRequest {
            url: player_url.to_string(),
            method: Default::default(),
            body: None,
            cookie_url: None,
            session: Some(WebViewSession {
                id: "vidbasic-player".to_string(),
                persistence: WebViewSessionPersistence::Persistent,
                ..WebViewSession::default()
            }),
            headers: vec![("Referer".to_string(), episode_url.to_string())],
            user_agent: None,
            wait_until: Some(WebViewWaitUntil::DomReady),
            wait_for_selector: None,
            wait_for_event: None,
            wait_for_script: Some(
                "performance.getEntriesByType('resource').some(e => e.name.includes('.m3u8') || e.name.includes('.mpd')) || performance.now() >= 12000"
                    .to_string(),
            ),
            script: "(() => { const v = document.querySelector('video'); const resources = performance.getEntriesByType('resource').map(e => e.name); return { url: v?.currentSrc || v?.src || '', urls: Array.from(new Set(resources.filter(u => typeof u === 'string' && (u.includes('.m3u8') || u.includes('.mpd'))))) }; })()".to_string(),
            timeout_ms: Some(45_000),
            headless: Some(true),
            capture_requests: vec![capture(".m3u8"), capture(".mpd"), capture(".vtt")],
            capture_events: Vec::new(),
            cookies: false,
            preload_scripts: Vec::new(),
        })?;
        streams_from_capture(&response, &player_origin(player_url)?)
    }

    fn dramavibe_streams(&self, player_url: &str, episode_url: &str) -> Result<Vec<VideoStream>> {
        let html = Client::browser()
            .get(player_url)
            .header("Referer", episode_url)
            .timeout_ms(30_000)
            .max_body_bytes(4 * 1024 * 1024)
            .send()?
            .error_for_status()?
            .text()?
            .to_string();
        let mut player = parse_dramavibe_player(&html)?;
        if let Some(episode) = &player.source_episode {
            let mut api = Url::parse(player_url).map_err(url_error)?;
            let requested_episode = api
                .query_pairs()
                .find(|(key, _)| key == "episode")
                .map(|(_, value)| value.into_owned());
            if requested_episode.as_deref() != Some(episode.as_str()) {
                return Err(Error::new(
                    "DramaVibe source API did not match the requested episode",
                ));
            }
            api.set_path("/player_source.php");
            api.set_query(None);
            api.query_pairs_mut().append_pair("episode", episode);
            let value: Value = Client::browser()
                .get(api.as_str())
                .cookies_for(player_url)
                .header("Referer", player_url)
                .header("Accept", "application/json")
                .timeout_ms(30_000)
                .max_body_bytes(512 * 1024)
                .send()?
                .error_for_status()?
                .json()?;
            player.streams = parse_dramavibe_sources(&value)?;
        }
        let subtitles = player
            .subtitle_api
            .and_then(|url| {
                Client::browser()
                    .get(url)
                    .header("Referer", player_url)
                    .timeout_ms(30_000)
                    .max_body_bytes(2 * 1024 * 1024)
                    .send()
                    .ok()?
                    .error_for_status()
                    .ok()?
                    .json::<Value>()
                    .ok()
            })
            .and_then(|value| parse_dramavibe_subtitles(&value).ok())
            .unwrap_or_default();
        Ok(player
            .streams
            .into_iter()
            .enumerate()
            .map(|(index, url)| VideoStream {
                url,
                name: Some(if index == 0 {
                    "DramaVibe".to_string()
                } else {
                    format!("DramaVibe mirror {}", index + 1)
                }),
                format: Some("hls".to_string()),
                is_hls: true,
                requires_proxy: true,
                preferred: index == 0,
                initialized: true,
                headers: media_headers(player_url),
                subtitles: subtitles.clone(),
                ..VideoStream::default()
            })
            .collect())
    }

    fn player_api_streams(&self, player_url: &str, episode_url: &str) -> Result<Vec<VideoStream>> {
        let id = player_id(player_url)?;
        let value: Value = Client::browser()
            .get(format!(
                "https://vidbasic.live/stream/getSources?id={id}&id={id}"
            ))
            .header("Referer", episode_url)
            .header("Origin", "https://vidbasic.live")
            .timeout_ms(30_000)
            .max_body_bytes(2 * 1024 * 1024)
            .send()?
            .error_for_status()?
            .json()?;
        streams_from_player_api(&value, &player_origin(player_url)?)
    }
}

impl VideoSource for AsianCtv {
    fn refresh_episodes(
        &mut self,
        request: manatan_sdk::CatalogRefreshRequest<VideoEpisode>,
    ) -> Result<Option<manatan_sdk::CatalogRefresh<VideoEpisode>>> {
        if !request.fetch_details && !request.fetch_entries {
            return Ok(Some(manatan_sdk::CatalogRefresh::default()));
        }
        let slug = validate_slug(&request.item.key)?;
        let body = self.html(&format!("{BASE_URL}/series/{slug}/"))?;
        Ok(Some(manatan_sdk::CatalogRefresh {
            item: request
                .fetch_details
                .then(|| parse_details(&body, slug))
                .transpose()?,
            entries: request
                .fetch_entries
                .then(|| parse_episodes(&body))
                .transpose()?,
        }))
    }
    fn popular(&mut self, page: u32) -> Result<Paged<CatalogItem>> {
        self.listing_page(&paged_url("/most-popular-drama/", page))
    }

    fn latest(&mut self, page: u32) -> Result<Paged<CatalogItem>> {
        self.latest_page(&paged_url("/", page))
    }

    fn search(&mut self, query: &str, page: u32, filters: &Value) -> Result<Paged<CatalogItem>> {
        if let Some(genre) = filters
            .get("genre")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            return self.listing_page(&paged_url(&format!("/genres/{genre}/"), page));
        }
        let mut url = Url::parse(BASE_URL).map_err(url_error)?;
        url.query_pairs_mut()
            .append_pair("s", query.trim())
            .append_pair("type", "movies")
            .append_pair("paged", &page.max(1).to_string());
        self.listing_page(url.as_str())
    }

    fn details(&mut self, item: CatalogItem) -> Result<CatalogItem> {
        let slug = validate_slug(&item.key)?;
        parse_details(&self.html(&format!("{BASE_URL}/series/{slug}/"))?, slug)
    }

    fn episodes(&mut self, item: CatalogItem) -> Result<Vec<VideoEpisode>> {
        let slug = validate_slug(&item.key)?;
        parse_episodes(&self.html(&format!("{BASE_URL}/series/{slug}/"))?)
    }

    fn streams(&mut self, item: CatalogItem, episode: VideoEpisode) -> Result<Vec<VideoStream>> {
        validate_slug(&item.key)?;
        let episode_url = canonical_episode_url(&episode.key)?;
        let allowed = self
            .episodes(item)?
            .into_iter()
            .any(|candidate| candidate.key == episode.key);
        if !allowed {
            return Err(Error::new(
                "episode does not belong to this AsianCTV series",
            ));
        }
        let player = parse_player_url(&self.html(&episode_url)?)?;
        self.capture_player(&player, &episode_url)
    }

    fn filters(&mut self) -> Result<Vec<FilterDefinition>> {
        Ok(vec![FilterDefinition::Select {
            id: "genre".to_string(),
            name: "Genre".to_string(),
            options: [
                ("All", ""),
                ("Action", "action"),
                ("Comedy", "comedy"),
                ("Drama", "drama"),
                ("Fantasy", "fantasy"),
                ("Historical", "historical"),
                ("Horror", "horror"),
                ("Mystery", "mystery"),
                ("Romance", "romance"),
                ("Thriller", "thriller"),
                ("Wuxia", "wuxia"),
            ]
            .into_iter()
            .map(|(label, value)| OptionItem {
                label: label.to_string(),
                value: value.to_string(),
            })
            .collect(),
            default_index: 0,
        }])
    }

    fn handle_url(&mut self, value: &str) -> Result<Option<manatan_sdk::UrlResolveResult>> {
        if validate_site_url(value).is_err() {
            return Ok(None);
        }
        if let Some(key) = series_slug(value) {
            let item = self.details(CatalogItem {
                key,
                ..Default::default()
            })?;
            return Ok(Some(manatan_sdk::UrlResolveResult {
                item: Some(item),
                ..Default::default()
            }));
        }
        let Some(slug) = episode_to_series_slug(value) else {
            return Ok(None);
        };
        let key = episode_slug(value).unwrap();
        // Episode permalinks can include a release year omitted from the series permalink.
        for candidate in std::iter::once(slug.as_str()).chain(without_year(&slug)) {
            let html = self.html(&format!("{BASE_URL}/series/{candidate}/"))?;
            if let Some(episode) = parse_episodes(&html)?.into_iter().find(|e| e.key == key) {
                return Ok(Some(manatan_sdk::UrlResolveResult {
                    item: Some(parse_details(&html, candidate)?),
                    episode_key: Some(key),
                    video_episode: Some(episode),
                    ..Default::default()
                }));
            }
        }
        Ok(None)
    }

    fn item_url(&mut self, item: &CatalogItem) -> Result<Option<String>> {
        Ok(Some(format!(
            "{BASE_URL}/series/{}/",
            validate_slug(&item.key)?
        )))
    }

    fn episode_url(
        &mut self,
        _item: &CatalogItem,
        episode: &VideoEpisode,
    ) -> Result<Option<String>> {
        Ok(episode.url.clone())
    }
}

fn parse_catalog_page(html: &str) -> Result<Paged<CatalogItem>> {
    let document = Html::parse_document(html);
    let series_anchor = selector(".content-left .list-episode-item a[href*='/series/'], .content-left .list-episode-item-2 a[href*='/series/']")?;
    let heading = selector("h2, h3")?;
    let image_selector = selector("img")?;
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();

    for anchor in document.select(&series_anchor) {
        let Some(url) = anchor.value().attr("href").and_then(absolute) else {
            continue;
        };
        let Some(slug) = series_slug(&url) else {
            continue;
        };
        if !seen.insert(slug.clone()) {
            continue;
        }
        let title = anchor
            .value()
            .attr("title")
            .map(clean)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                anchor
                    .select(&heading)
                    .next()
                    .map(|h| clean(&h.text().collect::<String>()))
            })
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        entries.push(CatalogItem {
            key: slug,
            title,
            url: Some(url),
            cover: anchor
                .select(&image_selector)
                .next()
                .and_then(image_from_element),
            content_rating: Some("suggestive".to_string()),
            ..CatalogItem::default()
        });
    }

    if entries.is_empty() {
        return parse_episode_cards(&document);
    }
    let next = selector(".content-left a.next")?;
    Ok(Paged::new(entries, document.select(&next).next().is_some()))
}

fn parse_latest_page(html: &str) -> Result<Paged<CatalogItem>> {
    let document = Html::parse_document(html);
    parse_episode_cards(&document)
}

fn parse_episode_cards(document: &Html) -> Result<Paged<CatalogItem>> {
    let anchors = selector(
        ".content-left .list-episode-item a[href*='episode'], .content-left .list-episode-item-2 a[href*='episode']",
    )?;
    let image_selector = selector("img")?;
    let title_selector = selector("h2, h3")?;
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for anchor in document.select(&anchors) {
        let href = anchor.value().attr("href").unwrap_or_default();
        let Some(slug) = episode_to_series_slug(href) else {
            continue;
        };
        if !seen.insert(slug.clone()) {
            continue;
        }
        let title = anchor
            .select(&title_selector)
            .next()
            .map(|element| clean(&element.text().collect::<String>()))
            .or_else(|| anchor.value().attr("title").map(clean))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| title_from_slug(&slug));
        entries.push(CatalogItem {
            key: slug.clone(),
            title: strip_episode_suffix(&title),
            url: Some(format!("{BASE_URL}/series/{slug}/")),
            cover: anchor
                .select(&image_selector)
                .next()
                .and_then(image_from_element),
            content_rating: Some("suggestive".to_string()),
            ..CatalogItem::default()
        });
    }
    let next = selector(".content-left a.next")?;
    Ok(Paged::new(entries, document.select(&next).next().is_some()))
}

fn parse_details(html: &str, slug: &str) -> Result<CatalogItem> {
    let document = Html::parse_document(html);
    let root = document
        .select(&selector(".details")?)
        .next()
        .ok_or_else(|| Error::new("AsianCTV series details were not found"))?;
    let title = text(&root, "h1")?;
    let cover = root
        .select(&selector(".img img")?)
        .next()
        .and_then(image_from_element);
    let tags = root
        .select(&selector("a[href*=\"/genres/\"]")?)
        .map(|element| clean(&element.text().collect::<String>()))
        .filter(|value| !value.is_empty())
        .collect();
    let mut description = Vec::new();
    let mut in_description = false;
    let mut status = None;
    let label = selector("span")?;
    for paragraph in root.select(&selector(".info p")?) {
        let field = paragraph
            .select(&label)
            .next()
            .map(|el| clean(&el.text().collect::<String>()));
        let content = clean(&paragraph.text().collect::<String>());
        let mut value = content.as_str();
        if let Some(field) = field {
            value = content.strip_prefix(&field).unwrap_or(&content).trim();
            in_description = field.eq_ignore_ascii_case("Description:");
            if field.eq_ignore_ascii_case("Status:") {
                status = match value.to_ascii_lowercase().as_str() {
                    "ongoing" => Some(Value::from("ONGOING")),
                    "completed" | "complete" => Some(Value::from("COMPLETED")),
                    _ => None,
                };
            }
        }
        if in_description && !value.is_empty() {
            description.push(value.to_string());
        }
    }
    Ok(CatalogItem {
        key: slug.to_string(),
        title,
        url: Some(format!("{BASE_URL}/series/{slug}/")),
        cover,
        description: (!description.is_empty()).then(|| description.join("\n\n")),
        status,
        tags,
        initialized: true,
        language: Some("en".to_string()),
        content_rating: Some("suggestive".to_string()),
        ..CatalogItem::default()
    })
}

fn parse_episodes(html: &str) -> Result<Vec<VideoEpisode>> {
    let document = Html::parse_document(html);
    let anchors = selector(".all-episode a[href], .list-episode-item-2 a[href]")?;
    let number = Regex::new(r"(?i)episode[- ]+(\d+(?:\.\d+)?)").map_err(regex_error)?;
    let mut episodes = Vec::new();
    let mut seen = BTreeSet::new();
    for anchor in document.select(&anchors) {
        let href = anchor.value().attr("href").unwrap_or_default();
        let Some(url) = absolute(href) else {
            continue;
        };
        let Some(key) = episode_slug(&url) else {
            continue;
        };
        if !seen.insert(key.clone()) {
            continue;
        }
        let title = anchor
            .select(&selector("h3, h2")?)
            .next()
            .map(|element| clean(&element.text().collect::<String>()))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| title_from_slug(&key));
        let episode_number = number
            .captures(&title)
            .and_then(|capture| capture.get(1))
            .and_then(|value| value.as_str().parse().ok());
        episodes.push(VideoEpisode {
            key,
            title: Some(title),
            episode_number,
            url: Some(url),
            language: Some("en".to_string()),
            ..VideoEpisode::default()
        });
    }
    episodes.sort_by(|left, right| {
        right
            .episode_number
            .partial_cmp(&left.episode_number)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(episodes)
}

fn parse_player_url(html: &str) -> Result<String> {
    let document = Html::parse_document(html);
    for selector_text in ["#block-tab-video iframe[src]", "[data-video]"] {
        let selector = selector(selector_text)?;
        for element in document.select(&selector) {
            if let Some(value) = element
                .value()
                .attr("src")
                .or_else(|| element.value().attr("data-video"))
            {
                validate_player_url(value)?;
                return Ok(value.to_string());
            }
        }
    }
    Err(Error::new("AsianCTV episode returned no video server"))
}

#[derive(Debug, PartialEq)]
struct DramaVibePlayer {
    streams: Vec<String>,
    subtitle_api: Option<String>,
    source_episode: Option<String>,
}

fn parse_dramavibe_player(html: &str) -> Result<DramaVibePlayer> {
    let html = html.replace("\\/", "/");
    let stream_regex =
        Regex::new(r#"https://[^\"'\\\s]+\.m3u8(?:\?[^\"'\\\s]*)?"#).map_err(regex_error)?;
    let mut seen = BTreeSet::new();
    let streams = stream_regex
        .find_iter(&html)
        .map(|value| value.as_str().to_string())
        .filter(|url| validate_dramavibe_media_url(url).is_ok())
        .filter(|url| seen.insert(url.clone()))
        .collect::<Vec<_>>();
    let source_episode =
        Regex::new(r#"fetch\s*\(\s*["']/player_source\.php\?episode=["']\s*\+\s*(\d{1,12})\b"#)
            .map_err(regex_error)?
            .captures(&html)
            .and_then(|captures| captures.get(1).map(|value| value.as_str().to_string()));
    if streams.is_empty() && source_episode.is_none() {
        return Err(Error::new("DramaVibe player returned no HLS stream"));
    }
    let subtitle_api =
        Regex::new(r#"https://storage\.dramavibe\.cfd/[^\"'\\\s]+/subtitles(?:\?[^\"'\\\s]*)?"#)
            .map_err(regex_error)?
            .find(&html)
            .map(|value| value.as_str().to_string());
    Ok(DramaVibePlayer {
        streams,
        subtitle_api,
        source_episode,
    })
}

fn parse_dramavibe_sources(value: &Value) -> Result<Vec<String>> {
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(Error::new(
            "DramaVibe source API reports this video unavailable",
        ));
    }
    let list = value
        .get("list")
        .and_then(Value::as_array)
        .filter(|list| !list.is_empty() && list.len() <= 32)
        .ok_or_else(|| Error::new("DramaVibe source API returned no playable sources"))?;
    let mut streams = Vec::new();
    let mut seen = BTreeSet::new();
    // These URLs come from the checked host-fetched API response. The host
    // independently proves their origin and checks public DNS, including CDN
    // rotation; a guest-side static CDN list would defeat that policy.
    for candidate in value.get("src").into_iter().chain(list.iter()) {
        let Some(candidate) = candidate.as_str() else {
            return Err(Error::new(
                "DramaVibe source API returned an invalid source",
            ));
        };
        let url = Url::parse(candidate).map_err(url_error)?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port_or_known_default() != Some(443)
            || !url.path().to_ascii_lowercase().ends_with(".m3u8")
        {
            return Err(Error::new(
                "DramaVibe source API returned an invalid HLS URL",
            ));
        }
        if seen.insert(candidate.to_string()) {
            streams.push(candidate.to_string());
        }
    }
    Ok(streams)
}

fn parse_dramavibe_subtitles(value: &Value) -> Result<Vec<MediaTrack>> {
    let Some(items) = value.as_array() else {
        return Err(Error::new("DramaVibe returned invalid subtitle data"));
    };
    items
        .iter()
        .map(|item| {
            let url = item
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::new("DramaVibe subtitle had no URL"))?;
            validate_dramavibe_media_url(url)?;
            let language = item.get("lang").and_then(Value::as_str).unwrap_or("en");
            let format = item.get("format").and_then(Value::as_str).unwrap_or("srt");
            Ok(MediaTrack {
                url: url.to_string(),
                language: Some(language.to_string()),
                label: Some(language_label(language)),
                format: Some(format.to_string()),
                headers: media_headers("https://catalog.dramavibe.cfd/"),
                is_default: language.eq_ignore_ascii_case("en"),
                ..MediaTrack::default()
            })
        })
        .collect()
}

fn media_headers(referer: &str) -> std::collections::BTreeMap<String, String> {
    [
        ("Referer".to_string(), referer.to_string()),
        (
            "Origin".to_string(),
            "https://catalog.dramavibe.cfd".to_string(),
        ),
    ]
    .into_iter()
    .collect()
}

fn language_label(language: &str) -> String {
    match language.to_ascii_lowercase().as_str() {
        "en" | "eng" => "English".to_string(),
        value => value.to_ascii_uppercase(),
    }
}

fn streams_from_capture(
    response: &WebViewExtractResponse,
    referer: &str,
) -> Result<Vec<VideoStream>> {
    let script_url = response
        .value
        .as_ref()
        .and_then(|value| value.get("url"))
        .and_then(Value::as_str);
    let mut urls: Vec<String> = response
        .captured_requests
        .iter()
        .map(|request| request.url.clone())
        .filter(|url| media_url(url))
        .collect();
    if let Some(value) = script_url.filter(|url| media_url(url)) {
        urls.push(value.to_string());
    }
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
        return Err(Error::new(
            "AsianCTV player did not expose a playable stream",
        ));
    }
    Ok(urls
        .into_iter()
        .map(|url| {
            let lower = url.to_ascii_lowercase();
            let is_hls = lower.contains(".m3u8");
            let is_dash = lower.contains(".mpd");
            VideoStream {
                url,
                name: Some("VidBasic".to_string()),
                format: Some(if is_dash { "dash" } else { "hls" }.to_string()),
                is_hls,
                is_dash,
                requires_proxy: true,
                initialized: true,
                headers: [("Referer".to_string(), referer.to_string())]
                    .into_iter()
                    .chain([("Origin".to_string(), "https://vidbasic.live".to_string())])
                    .collect(),
                ..VideoStream::default()
            }
        })
        .collect())
}

fn streams_from_player_api(value: &Value, referer: &str) -> Result<Vec<VideoStream>> {
    let sources = value
        .get("sources")
        .ok_or_else(|| Error::new("VidBasic returned no sources"))?;
    let urls: Vec<&str> = if let Some(items) = sources.as_array() {
        items
            .iter()
            .filter_map(|item| item.get("file").and_then(Value::as_str))
            .collect()
    } else {
        sources
            .get("file")
            .and_then(Value::as_str)
            .into_iter()
            .collect()
    };
    if urls.is_empty() {
        return Err(Error::new("VidBasic returned no playable streams"));
    }
    Ok(urls
        .into_iter()
        .map(|url| {
            let lower = url.to_ascii_lowercase();
            let is_hls = lower.contains(".m3u8");
            let is_dash = lower.contains(".mpd");
            VideoStream {
                url: url.to_string(),
                name: Some("VidBasic".to_string()),
                format: Some(if is_dash { "dash" } else { "hls" }.to_string()),
                is_hls,
                is_dash,
                requires_proxy: true,
                initialized: true,
                headers: [
                    ("Referer".to_string(), referer.to_string()),
                    ("Origin".to_string(), "https://vidbasic.live".to_string()),
                ]
                .into_iter()
                .collect(),
                ..VideoStream::default()
            }
        })
        .collect())
}

fn player_id(value: &str) -> Result<String> {
    let url = Url::parse(value).map_err(url_error)?;
    let id = url
        .path_segments()
        .and_then(Iterator::last)
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| Error::new("invalid VidBasic player id"))?;
    Ok(id.to_string())
}

fn player_origin(value: &str) -> Result<String> {
    validate_player_url(value)?;
    let url = Url::parse(value).map_err(url_error)?;
    Ok(format!(
        "{}://{}/",
        url.scheme(),
        url.host_str().unwrap_or_default()
    ))
}

fn capture(needle: &str) -> WebViewRequestCapture {
    WebViewRequestCapture {
        url_contains: Some(needle.to_string()),
        limit: Some(8),
        ..WebViewRequestCapture::default()
    }
}

fn media_url(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    value.contains(".m3u8") || value.contains(".mpd")
}

fn validate_site_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    if url.scheme() != "https" || url.host_str() != Some("asianctv.in") {
        return Err(Error::new("unexpected AsianCTV URL"));
    }
    Ok(())
}

fn validate_player_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https"
        || !matches!(
            host,
            "vidbasic.live" | "megaplay.buzz" | "catalog.dramavibe.cfd"
        )
    {
        return Err(Error::new("unexpected AsianCTV player URL"));
    }
    Ok(())
}

fn player_host(value: &str) -> Result<String> {
    let url = Url::parse(value).map_err(url_error)?;
    url.host_str()
        .map(str::to_string)
        .ok_or_else(|| Error::new("AsianCTV player URL had no host"))
}

fn validate_dramavibe_media_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(url_error)?;
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https"
        || !matches!(
            host,
            "storage.dramavibe.cfd" | "cdn.dramav2.xyz" | "cdn.drama3.click"
        )
    {
        return Err(Error::new("unexpected DramaVibe media URL"));
    }
    Ok(())
}

fn validate_slug(value: &str) -> Result<&str> {
    if value.is_empty()
        || value.len() > 180
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(Error::new("invalid AsianCTV slug"));
    }
    Ok(value)
}

fn canonical_episode_url(key: &str) -> Result<String> {
    Ok(format!("{BASE_URL}/{}/", validate_slug(key)?))
}

fn series_slug(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    if url.host_str()? != "asianctv.in" {
        return None;
    }
    let parts: Vec<_> = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect();
    (parts.len() == 2 && parts[0] == "series")
        .then(|| parts[1].to_string())
        .filter(|slug| validate_slug(slug).is_ok())
}

fn episode_slug(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    if url.host_str()? != "asianctv.in" {
        return None;
    }
    let slug = url.path().trim_matches('/');
    validate_slug(slug).ok().map(str::to_string)
}

fn without_year(slug: &str) -> Option<&str> {
    let (base, year) = slug.rsplit_once('-')?;
    (!base.is_empty() && year.len() == 4 && year.bytes().all(|b| b.is_ascii_digit()))
        .then_some(base)
}

fn episode_to_series_slug(value: &str) -> Option<String> {
    let slug = episode_slug(value)?;
    let (base, number) = slug.rsplit_once("-episode-")?;
    let parts = number.split('-');
    (!base.is_empty()
        && parts.clone().count() <= 2
        && parts
            .into_iter()
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())))
    .then(|| base.to_string())
}

fn image_from_element(element: ElementRef<'_>) -> Option<ImageRequest> {
    ["data-original", "data-src", "src"]
        .into_iter()
        .find_map(|attribute| element.value().attr(attribute))
        .and_then(absolute)
        .map(|url| ImageRequest::get(url).header("Referer", format!("{BASE_URL}/")))
}

fn absolute(value: &str) -> Option<String> {
    Url::parse(BASE_URL)
        .ok()?
        .join(value)
        .ok()
        .map(|url| url.to_string())
}

fn paged_url(route: &str, page: u32) -> String {
    if page <= 1 {
        format!("{BASE_URL}{route}")
    } else {
        format!("{BASE_URL}{route}page/{page}/")
    }
}

fn text(root: &ElementRef<'_>, selector_text: &str) -> Result<String> {
    root.select(&selector(selector_text)?)
        .next()
        .map(|element| clean(&element.text().collect::<String>()))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::new(format!("AsianCTV is missing {selector_text}")))
}

fn clean(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_episode_suffix(value: &str) -> String {
    Regex::new(r"(?i)\s+Episode\s+\d+.*$")
        .ok()
        .map(|regex| regex.replace(value, "").into_owned())
        .unwrap_or_else(|| value.to_string())
}

fn title_from_slug(slug: &str) -> String {
    slug.split('-')
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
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
manatan_sdk::export_extension!(manatan_sdk::Extension::new().video("asianctv", AsianCtv));

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_lists_main_cards_and_their_pagination() {
        let sidebar = r#"<div class="content-right"><a href="https://asianctv.in/series/other/">Other</a><a class="next">Next</a></div>"#;
        let empty =
            parse_catalog_page(&format!(r#"<div class="content-left"></div>{sidebar}"#)).unwrap();
        assert!(empty.entries.is_empty());
        assert!(!empty.has_next_page);
        let html = format!(
            r#"<div class="content-left"><ul class="list-episode-item">
          <li><a href="/series/example/"><img data-original="/example.jpg"><span>1</span><h3>Example</h3></a></li>
          </ul><a class="next page-numbers">Next</a></div>{sidebar}"#
        );
        let page = parse_catalog_page(&html).unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].title, "Example");
        assert!(page.entries[0].cover.is_some());
        assert!(page.has_next_page);
    }

    #[test]
    fn separates_synopsis_from_labeled_metadata() {
        let html = r#"<div class="details"><div class="info"><h1>Drama</h1>
        <p><span>Description:</span></p><p>First paragraph.</p><p>Second paragraph.</p>
        <p><span>Country:</span>Example</p><p><span>Status:</span> <a>Completed</a></p></div></div>"#;
        let item = parse_details(html, "drama").unwrap();
        assert_eq!(
            item.description.as_deref(),
            Some("First paragraph.\n\nSecond paragraph.")
        );
        assert_eq!(item.status, Some(json!("COMPLETED")));
        let item = parse_details(r#"<div class="details"><div class="info"><h1>Drama</h1><p><span>Status:</span>Ongoing</p></div></div>"#, "drama").unwrap();
        assert_eq!(item.status, Some(json!("ONGOING")));
        assert!(item.description.is_none());
    }

    #[test]
    fn rejects_nested_episode_paths() {
        assert!(episode_to_series_slug("https://asianctv.in/example-episode-1/other").is_none());
        assert!(episode_to_series_slug("https://example.org/example-episode-1/").is_none());
    }

    #[test]
    fn parses_series_details_episodes_and_player() {
        let series = r#"
          <div class="details"><div class="img"><img src="/cover.jpg"></div>
          <div class="info"><h1>Test Drama (2026)</h1><a href="/genres/romance/">Romance</a></div></div>
          <ul class="all-episode"><li><a href="https://asianctv.in/test-drama-2026-episode-2/">
          <h3>Test Drama (2026) Episode 2</h3></a></li></ul>
        "#;
        let details = parse_details(series, "test-drama-2026").unwrap();
        assert_eq!(details.title, "Test Drama (2026)");
        assert_eq!(details.tags, vec!["Romance"]);
        let episodes = parse_episodes(series).unwrap();
        assert_eq!(episodes[0].episode_number, Some(2.0));

        let episode = r#"<div id="block-tab-video"><iframe src="https://vidbasic.live/stream/s-1/123"></iframe></div>"#;
        assert_eq!(
            parse_player_url(episode).unwrap(),
            "https://vidbasic.live/stream/s-1/123"
        );
    }

    #[test]
    fn derives_series_from_episode_urls() {
        assert_eq!(
            episode_to_series_slug("https://asianctv.in/dream-to-you-2026-episode-6/").as_deref(),
            Some("dream-to-you-2026")
        );
        assert!(validate_player_url("https://evil.example/video").is_err());
        assert_eq!(
            canonical_episode_url("vincenzo-2021-episode-1").unwrap(),
            "https://asianctv.in/vincenzo-2021-episode-1/"
        );
        assert!(canonical_episode_url("https://evil.example/video").is_err());
    }

    #[test]
    fn reads_streams_from_webkit_resource_timing() {
        let response = WebViewExtractResponse {
            value: Some(json!({
                "url": "blob:https://vidbasic.live/player",
                "urls": [
                    "https://media.example/master.m3u8",
                    "https://media.example/poster.jpg"
                ]
            })),
            ..WebViewExtractResponse::default()
        };
        let streams = streams_from_capture(&response, "https://vidbasic.live/stream/s-1/123")
            .expect("resource timing should expose the native-WebKit HLS URL");
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].url, "https://media.example/master.m3u8");
        assert!(streams[0].is_hls);
        assert!(streams[0].requires_proxy);
    }

    #[test]
    fn parses_vidbasic_source_api() {
        assert_eq!(
            player_id("https://vidbasic.live/stream/s-1/107754").unwrap(),
            "107754"
        );
        assert!(player_id("https://vidbasic.live/stream/s-1/not-a-number").is_err());
        let streams = streams_from_player_api(
            &json!({
                "sources": {
                    "file": "https://n9f2k.newdramaplay.buzz/series/id/master.m3u8"
                }
            }),
            "https://vidbasic.live/",
        )
        .unwrap();
        assert_eq!(streams.len(), 1);
        assert!(streams[0].is_hls);
        assert!(streams[0].requires_proxy);
        assert_eq!(
            streams[0].headers.get("Referer").map(String::as_str),
            Some("https://vidbasic.live/")
        );
        assert_eq!(
            player_origin("https://vidbasic.live/stream/s-1/107754").unwrap(),
            "https://vidbasic.live/"
        );
    }

    #[test]
    fn accepts_runtime_resolved_dramavibe_player() {
        let html = r#"<script>
          var src = ''; var srcCdnList = [];
          var subApi = "https://storage.dramavibe.cfd/api/public/video/test/subtitles?client=cdn2";
          fetch('/player_source.php?episode=' + 4858, {
            credentials: 'same-origin', headers: {'Accept': 'application/json'}
          });
        </script>"#;
        let player = parse_dramavibe_player(html)
            .expect("the player exposes its source API, not an inline playlist");
        assert_eq!(player.source_episode.as_deref(), Some("4858"));
        assert_eq!(
            player.subtitle_api.as_deref(),
            Some("https://storage.dramavibe.cfd/api/public/video/test/subtitles?client=cdn2")
        );
        let streams = parse_dramavibe_sources(&serde_json::json!({
            "ok": true,
            "src": "https://rotated.example/video/master.m3u8",
            "list": ["https://rotated.example/video/master.m3u8", "https://mirror.example/video/master.m3u8"]
        })).unwrap();
        assert_eq!(streams.len(), 2);
        for value in [
            serde_json::json!({"ok": false, "list": []}),
            serde_json::json!({"ok": true, "list": ["http://rotated.example/master.m3u8"]}),
            serde_json::json!({"ok": true, "list": ["https://user:pass@rotated.example/master.m3u8"]}),
        ] {
            assert!(parse_dramavibe_sources(&value).is_err());
        }
    }

    #[test]
    fn parses_current_dramavibe_player_and_subtitles() {
        let player = parse_dramavibe_player(
            r#"
            <script>
              window.__playlist="https://cdn.dramav2.xyz/video-id/video.m3u8";
              var srcCdnList = ["https://cdn.dramav2.xyz/video-id/video.m3u8", "https://cdn.drama3.click/video-id/video.m3u8"];
              var subApi = "https://storage.dramavibe.cfd/api/public/video/video-id/subtitles";
            </script>
            "#,
        )
        .unwrap();
        assert_eq!(player.streams.len(), 2);
        assert_eq!(
            player.subtitle_api.as_deref(),
            Some("https://storage.dramavibe.cfd/api/public/video/video-id/subtitles")
        );

        let subtitles = parse_dramavibe_subtitles(&json!([{
            "lang": "en",
            "format": "srt",
            "url": "https://cdn.dramav2.xyz/subs/video-id.en.srt?token=safe"
        }]))
        .unwrap();
        assert_eq!(subtitles.len(), 1);
        assert_eq!(subtitles[0].label.as_deref(), Some("English"));
        assert!(subtitles[0].is_default);
        assert!(validate_dramavibe_media_url("https://evil.example/video.m3u8").is_err());
    }

    #[test]
    fn latest_uses_recent_episode_cards_with_covers() {
        let html = r#"
          <div class="content-left">
            <ul class="list-episode-item">
              <li><a href="https://asianctv.in/against-the-current-2026-episode-10/">
                <img data-original="https://asianctv.in/wp-content/uploads/cover.jpg">
                <h2>Against the Current (2026)</h2>
              </a></li>
              <li><a href="https://asianctv.in/against-the-current-2026-episode-9/">
                <img data-original="https://asianctv.in/wp-content/uploads/cover.jpg">
                <h2>Against the Current (2026)</h2>
              </a></li>
            </ul>
          </div>
          <div class="content-right">
            <a href="https://asianctv.in/series/unrelated/"><h2>Unrelated</h2></a>
          </div>
        "#;
        let page = parse_latest_page(html).unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].key, "against-the-current-2026");
        assert_eq!(page.entries[0].title, "Against the Current (2026)");
        assert!(page.entries[0].cover.is_some());
    }
}
