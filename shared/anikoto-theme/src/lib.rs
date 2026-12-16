//! AnikotoTheme video-family support derived from `yuzono/anime-extensions`.
//!
//! The upstream implementation is Apache-2.0. Android networking and the
//! local playlist server is deliberately replaced with Manatan host calls.

use std::{collections::BTreeMap, marker::PhantomData, sync::OnceLock};

mod delivery;

use aes::{
    cipher::{generic_array::GenericArray, BlockDecrypt, KeyInit},
    Aes256,
};
use base64::{engine::general_purpose, Engine};
use chrono::NaiveDateTime;
use manatan_common::{absolute_url, normalize_space, require};
use manatan_sdk::{
    client::Client,
    context,
    html::{self, ElementRef, Html, Selector},
    runtime, CatalogItem, Error, FilterDefinition, MediaSegment, MediaTrack, OptionItem, Paged,
    PlayerArg, PreferenceDefinition, Result, UrlResolveResult, VideoEpisode, VideoHoster,
    VideoSource, VideoStream,
};
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

const PLAY_ALLOWED_RATINGS: &[&str] = &["G", "PG", "PG-13", "R", "R+"];
const BLOCKED_CONTENT_TAGS: &[&str] = &["adult", "hentai", "porn", "smut"];

pub trait AnikotoConfig: 'static {
    const NAME: &'static str;
    const LANG: &'static str;
    const BASE_URL: &'static str;
    const DOMAINS: &'static [&'static str];
    const HOSTERS: &'static [&'static str];
    const MAPPER_URL: &'static str = "https://mapper.nekostream.site/api";

    fn listing_thumbnail_selector() -> &'static str {
        "div.poster img"
    }

    fn detail_thumbnail_selector() -> &'static str {
        "div.poster img, div.detail img"
    }

    fn synopsis_content_selector() -> &'static str {
        "div.synopsis > div.shorting > div.content"
    }

    fn alias_container_selector() -> &'static str {
        "div.alias"
    }

    fn score_label() -> &'static str {
        "Score"
    }

    fn episode_list_selector() -> &'static str {
        "div.episodes ul > li > a"
    }

    fn server_group_selector() -> &'static str {
        "div.servers > div.type"
    }

    fn server_item_selector() -> &'static str {
        "li"
    }

    fn server_name_selector() -> Option<&'static str> {
        None
    }

    fn canonical_server_name(raw: &str) -> String {
        raw.trim_end_matches(['-', ' ']).to_owned()
    }

    fn server_matches(configured: &str, actual: &str) -> bool {
        configured.eq_ignore_ascii_case(actual)
    }

    fn map_filter_value(_key: &str, value: &str) -> String {
        value.to_owned()
    }

    fn should_generate_search_vrf(query: &str) -> bool {
        !query.is_empty()
    }
}

struct StandardAnikotoConfig;

impl AnikotoConfig for StandardAnikotoConfig {
    const NAME: &'static str = "Anikoto";
    const LANG: &'static str = "en";
    const BASE_URL: &'static str = "https://example.invalid";
    const DOMAINS: &'static [&'static str] = &[];
    const HOSTERS: &'static [&'static str] = &[];
}

pub struct AnikotoSource<C: AnikotoConfig> {
    client: Client,
    marker: PhantomData<C>,
}

impl<C: AnikotoConfig> Default for AnikotoSource<C> {
    fn default() -> Self {
        Self {
            client: Client::browser(),
            marker: PhantomData,
        }
    }
}

impl<C: AnikotoConfig> AnikotoSource<C> {
    fn base_url(&self) -> String {
        let selected = context::preference::<String>("domain")
            .ok()
            .flatten()
            .unwrap_or_else(|| C::BASE_URL.to_owned());
        let selected_host = Url::parse(&selected)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        if selected_host
            .as_deref()
            .is_some_and(|host| C::DOMAINS.contains(&host))
        {
            selected.trim_end_matches('/').to_owned()
        } else {
            C::BASE_URL.trim_end_matches('/').to_owned()
        }
    }

    fn get_text(&self, url: &str, referer: Option<&str>, ajax: bool) -> Result<(String, String)> {
        let mut request = self
            .client
            .get(url)
            .cookies_for(url)
            .rate_limit(format!("anikoto:{}", host(url)?), 200);
        if let Some(referer) = referer {
            request = request.header("Referer", referer);
        }
        if ajax {
            request = request
                .header("Accept", "application/json, text/javascript, */*; q=0.01")
                .header("X-Requested-With", "XMLHttpRequest");
        }
        let response = request.send()?.error_for_status()?;
        Ok((response.text()?.to_owned(), response.final_url().to_owned()))
    }

    fn fetch_listing(&self, section: &str, page: u32) -> Result<Paged<CatalogItem>> {
        let url = search_url_for::<C>(
            &self.base_url(),
            "",
            page,
            &json!({"sort": section, "rating": PLAY_ALLOWED_RATINGS}),
        )?;
        if section != "latest-updated" {
            if let Some(cached) = delivery::cached(&url) {
                return Ok(cached);
            }
        }
        let (body, final_url) =
            self.get_text(&url, Some(&format!("{}/", self.base_url())), false)?;
        let result = parse_listing_html_for::<C>(&body, &final_url)?;
        if section != "latest-updated" {
            delivery::remember(&url, &result);
        }
        Ok(result)
    }

    fn anime_id(&self, item: &CatalogItem) -> Result<(String, String)> {
        let item_url = item
            .url
            .as_deref()
            .map(str::to_owned)
            .unwrap_or_else(|| absolute_url(&self.base_url(), &item.key).unwrap_or_default());
        if let Some(id) = item.extra.get("animeId").and_then(Value::as_str) {
            return Ok((id.to_owned(), item_url));
        }
        let (body, final_url) =
            self.get_text(&item_url, Some(&format!("{}/", self.base_url())), false)?;
        let document = html::document(&body);
        let id = first_attr(&document, "[data-id]", "data-id")
            .or_else(|| first_attr(&document, "[data-tip]", "data-tip"));
        Ok((
            require(id, "Anikoto details page has no anime id")?,
            final_url,
        ))
    }

    fn server_hosters(&self, episode: &VideoEpisode) -> Result<Vec<VideoHoster>> {
        let ids = episode
            .extra
            .get("serverIds")
            .and_then(Value::as_str)
            .or_else(|| episode.key.split('&').next())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Error::new("Anikoto episode has no server ids"))?;
        let episode_path = episode
            .extra
            .get("episodePath")
            .and_then(Value::as_str)
            .or(episode.url.as_deref())
            .unwrap_or_default();
        let referer = absolute_url(&self.base_url(), episode_path)?;
        let url = format!(
            "{}/ajax/server/list?servers={}",
            self.base_url(),
            encode(ids)
        );
        let (body, _) = self.get_text(&url, Some(&referer), true)?;
        let fragment = result_fragment(&body)?;
        let mut hosters = parse_server_list_html_for::<C>(&fragment, episode_path)?;
        hosters.extend(self.mapper_hosters(episode).unwrap_or_default());
        Ok(filter_hosters::<C>(hosters))
    }

    fn mapper_hosters(&self, episode: &VideoEpisode) -> Result<Vec<VideoHoster>> {
        let mal = extra_string(episode, "malId")?;
        let slug = extra_string(episode, "slug")?;
        let timestamp = extra_string(episode, "timestamp")?;
        let url = format!(
            "{}/mal/{}/{}/{}",
            C::MAPPER_URL.trim_end_matches('/'),
            encode(&mal),
            encode(&slug),
            encode(&timestamp)
        );
        let (body, _) = self.get_text(&url, Some(&format!("{}/", self.base_url())), true)?;
        let value: Value = serde_json::from_str(&body)?;
        let mut hosters = Vec::new();
        let Some(map) = value.as_object() else {
            return Ok(hosters);
        };
        for (name, value) in map {
            if name.eq_ignore_ascii_case("status") {
                continue;
            }
            let display = mapper_name(name);
            for (key, label) in [("sub", "H-Sub"), ("dub", "A-Dub")] {
                if let Some(url) = value
                    .get(key)
                    .and_then(|value| value.get("url"))
                    .and_then(Value::as_str)
                    .filter(|url| !url.trim().is_empty())
                {
                    hosters.push(VideoHoster {
                        key: format!("mapper:{name}:{key}"),
                        name: format!("{display} - {label}"),
                        url: Some(url.to_owned()),
                        lazy: true,
                        internal_data: Some(json!({"type": label, "serverId": url, "serverName": display, "episodePath": episode.url}).to_string()),
                        ..VideoHoster::default()
                    });
                }
            }
        }
        Ok(hosters)
    }

    fn resolve_hoster(&self, hoster: &VideoHoster) -> Result<Vec<VideoStream>> {
        let data: HosterData = serde_json::from_str(
            hoster
                .internal_data
                .as_deref()
                .ok_or_else(|| Error::new("Anikoto hoster has no internal data"))?,
        )?;
        let (embed_url, intro, outro) = if data.server_id.starts_with("http") {
            (data.server_id.clone(), None, None)
        } else {
            let referer = absolute_url(&self.base_url(), &data.episode_path)?;
            let url = format!(
                "{}/ajax/server?get={}",
                self.base_url(),
                encode(&data.server_id)
            );
            let (body, _) = self.get_text(&url, Some(&referer), true)?;
            let response: ServerResponse = serde_json::from_str(&body)?;
            (
                response.result.url,
                response
                    .result
                    .skip_data
                    .as_ref()
                    .and_then(|value| segment(&value.intro)),
                response
                    .result
                    .skip_data
                    .as_ref()
                    .and_then(|value| segment(&value.outro)),
            )
        };
        self.extract_player(&embed_url, &data, 0, intro, outro)
    }

    fn extract_player(
        &self,
        embed_url: &str,
        data: &HosterData,
        depth: u8,
        intro: Option<MediaSegment>,
        outro: Option<MediaSegment>,
    ) -> Result<Vec<VideoStream>> {
        ensure_depth(depth)?;
        if embed_url.contains("mewcdn.online/player/plyr.php") {
            return self.extract_mewcdn(embed_url, data, intro, outro);
        }
        if is_hls_url(embed_url) {
            return Ok(vec![stream(
                embed_url,
                data,
                None,
                Vec::new(),
                intro,
                outro,
            )?]);
        }
        let (body, _) = self.get_text(embed_url, Some(&format!("{}/", self.base_url())), false)?;
        if body.trim_start().starts_with("#EXTM3U") {
            return Ok(vec![stream(
                embed_url,
                data,
                None,
                Vec::new(),
                intro,
                outro,
            )?]);
        }
        if let Some(data_id) = capture(&body, r#"data-id=["']([^"']+)"#, 1) {
            return self.extract_sources_api(embed_url, &data_id, data, intro, outro);
        }
        if let Some(iframe) = capture(&body, r#"(?is)<iframe[^>]+src=["']([^"']+)"#, 1) {
            let next = absolute_url(embed_url, &iframe)?;
            return self.extract_player(&next, data, depth + 1, intro, outro);
        }
        let direct = capture(&body, r#"https?://[^\s"'<>]+\.m3u8[^\s"'<>]*"#, 0)
            .or_else(|| capture(&body, r#"(?is)<source[^>]+src=["']([^"']+\.m3u8[^"']*)"#, 1))
            .or_else(|| capture(&body, r#"(?i)(?:file|source|url|src)\s*[:=]\s*["']([^"']*(?:\.m3u8|/stream/)[^"']*)["']"#, 1));
        if let Some(direct) = direct {
            let url = absolute_url(embed_url, &direct)?;
            return Ok(vec![stream(
                &url,
                data,
                Some(embed_url),
                Vec::new(),
                intro,
                outro,
            )?]);
        }
        Err(Error::new(format!(
            "no supported stream found in {embed_url}"
        )))
    }

    fn extract_sources_api(
        &self,
        embed_url: &str,
        data_id: &str,
        data: &HosterData,
        intro: Option<MediaSegment>,
        outro: Option<MediaSegment>,
    ) -> Result<Vec<VideoStream>> {
        let embed = Url::parse(embed_url).map_err(url_error)?;
        let host = require(embed.host_str(), "player URL has no host")?;
        let origin = format!("{}://{}", embed.scheme(), host);
        let primary = source_api_url(embed_url, "getSources", data_id)?;
        let response = self
            .get_text(&primary, Some(embed_url), true)
            .and_then(|(body, _)| parse_source_response(&body));
        let (response, mut url) = match response {
            Ok(response) => response,
            Err(_) => {
                let fallback = source_api_url(embed_url, "getSourcesNew", data_id)?;
                let (body, _) = self.get_text(&fallback, Some(embed_url), true)?;
                parse_source_response(&body)?
            }
        };
        if response.tokenized == Some(1) {
            url = sign_megaplay_url(&url, runtime::now_millis())?;
        }
        let raw_tracks = response.tracks.unwrap_or_default();
        let preview = raw_tracks
            .iter()
            .find(|track| track.kind == "thumbnails")
            .map(|track| absolute_url(embed_url, &track.file))
            .transpose()?;
        let tracks = raw_tracks
            .into_iter()
            .filter(|track| track.kind == "captions")
            .map(|track| MediaTrack {
                url: absolute_url(embed_url, &track.file).unwrap_or(track.file),
                label: Some(track.label),
                ..MediaTrack::default()
            })
            .collect();
        let mut base = stream(
            &url,
            data,
            Some(&format!("{origin}/")),
            tracks,
            intro,
            outro,
        )?;
        if let Some(preview) = preview {
            base.extra.insert("previewVtt".into(), json!(preview));
        }
        let (playlist, final_url) = self.get_text(&url, Some(&format!("{origin}/")), false)?;
        let variants = delivery::renditions(&playlist, &final_url)?;
        let mut streams = Vec::new();
        for (url, quality) in variants {
            let mut variant = base.clone();
            variant.url = url;
            variant.quality = Some(quality.clone());
            variant.resolution = Some(quality.clone());
            variant.name = base
                .name
                .as_ref()
                .map(|name| format!("{}{}", name.strip_suffix("Auto").unwrap_or(name), quality));
            streams.push(variant);
        }
        base.url = final_url;
        streams.push(base);
        Ok(sort_streams(streams))
    }

    fn extract_mewcdn(
        &self,
        embed_url: &str,
        data: &HosterData,
        intro: Option<MediaSegment>,
        outro: Option<MediaSegment>,
    ) -> Result<Vec<VideoStream>> {
        let url = Url::parse(embed_url).map_err(url_error)?;
        let fragment = require(url.fragment(), "mewcdn player URL has no fragment")?;
        let decoded = general_purpose::STANDARD
            .decode(fragment)
            .or_else(|_| general_purpose::URL_SAFE.decode(fragment))
            .map_err(|error| Error::new(error.to_string()))?;
        let mut hls = String::from_utf8(decoded).map_err(|error| Error::new(error.to_string()))?;
        let body = self
            .get_text(embed_url, Some(&format!("{}/", self.base_url())), false)?
            .0;
        if let Some(map) = capture(&body, r#"(?s)var\s+HOST_MAP\s*=\s*\{([^}]+)\}"#, 1) {
            let entries = Regex::new(r#"['"]([^'"]+)['"]\s*:\s*['"]([^'"]+)['"]"#).unwrap();
            for captures in entries.captures_iter(&map) {
                if hls.contains(&captures[1]) {
                    hls = hls.replace(&captures[1], &captures[2]);
                    break;
                }
            }
        }
        Ok(vec![stream(
            &hls,
            data,
            Some("https://mewcdn.online/"),
            Vec::new(),
            intro,
            outro,
        )?])
    }
}

impl<C: AnikotoConfig> VideoSource for AnikotoSource<C> {
    fn refresh_episodes(
        &mut self,
        request: manatan_sdk::CatalogRefreshRequest<VideoEpisode>,
    ) -> Result<Option<manatan_sdk::CatalogRefresh<VideoEpisode>>> {
        if !request.fetch_details && !request.fetch_entries {
            return Ok(Some(manatan_sdk::CatalogRefresh::default()));
        }
        let details = if request.fetch_details {
            self.details(request.item)?
        } else {
            request.item
        };
        let entries = if request.fetch_entries {
            let (id, item_url) = self.anime_id(&details)?;
            let endpoint = format!(
                "{}/ajax/episode/list/{}?vrf={}",
                self.base_url(),
                encode(&id),
                encode(&vrf_encrypt(&id))
            );
            let (body, _) = self.get_text(&endpoint, Some(&item_url), true)?;
            Some(parse_episodes_json_for::<C>(&body, &item_url)?)
        } else {
            None
        };
        Ok(Some(manatan_sdk::CatalogRefresh {
            item: request.fetch_details.then_some(details),
            entries,
        }))
    }
    fn popular(&mut self, page: u32) -> Result<Paged<CatalogItem>> {
        self.fetch_listing("most-viewed", page)
    }

    fn latest(&mut self, page: u32) -> Result<Paged<CatalogItem>> {
        self.fetch_listing("latest-updated", page)
    }

    fn search(&mut self, query: &str, page: u32, filters: &Value) -> Result<Paged<CatalogItem>> {
        let filters = play_safe_filters(filters)?;
        let url = search_url_for::<C>(&self.base_url(), query, page, &filters)?;
        let (body, final_url) =
            self.get_text(&url, Some(&format!("{}/", self.base_url())), false)?;
        parse_listing_html_for::<C>(&body, &final_url)
    }

    fn details(&mut self, item: CatalogItem) -> Result<CatalogItem> {
        let url = item.url.as_deref().unwrap_or(&item.key);
        let url = absolute_url(&self.base_url(), url)?;
        let (body, final_url) =
            self.get_text(&url, Some(&format!("{}/", self.base_url())), false)?;
        let mut parsed = parse_details_html_for::<C>(&body, &final_url)?;
        apply_content_rating(&mut parsed);
        parsed.key = item.key;
        Ok(parsed)
    }

    fn episodes(&mut self, item: CatalogItem) -> Result<Vec<VideoEpisode>> {
        let (id, item_url) = self.anime_id(&item)?;
        let endpoint = format!(
            "{}/ajax/episode/list/{}?vrf={}",
            self.base_url(),
            encode(&id),
            encode(&vrf_encrypt(&id))
        );
        let (body, _) = self.get_text(&endpoint, Some(&item_url), true)?;
        parse_episodes_json_for::<C>(&body, &item_url)
    }

    fn streams(&mut self, item: CatalogItem, episode: VideoEpisode) -> Result<Vec<VideoStream>> {
        let hosters = self.server_hosters(&episode)?;
        let mut streams = Vec::new();
        let mut errors = Vec::new();
        for hoster in hosters {
            match self.hoster_streams(item.clone(), episode.clone(), hoster.clone()) {
                Ok(found) => streams.extend(found),
                Err(error) => errors.push(format!("{}: {error}", hoster.name)),
            }
        }
        if streams.is_empty() && !errors.is_empty() {
            return Err(Error::new(errors.join("; ")));
        }
        Ok(sort_streams(streams))
    }

    fn hosters(&mut self, _item: CatalogItem, episode: VideoEpisode) -> Result<Vec<VideoHoster>> {
        self.server_hosters(&episode)
    }

    fn seek_previews(
        &mut self,
        _item: &CatalogItem,
        _episode: &VideoEpisode,
        stream: &VideoStream,
    ) -> Result<Option<manatan_sdk::SeekPreviewTrack>> {
        let Some(url) = stream.extra.get("previewVtt").and_then(Value::as_str) else {
            return Ok(None);
        };
        let mut request = self
            .client
            .get(url)
            .cookies_for(url)
            .timeout_ms(8_000)
            .max_body_bytes(2 * 1024 * 1024);
        for (name, value) in &stream.headers {
            request = request.header(name, value);
        }
        let response = request.send()?.error_for_status()?;
        manatan_common::seek_preview::preview_track(
            response.text()?,
            response.final_url(),
            &stream.headers,
        )
        .map(Some)
    }

    fn hoster_streams(
        &mut self,
        _item: CatalogItem,
        _episode: VideoEpisode,
        hoster: VideoHoster,
    ) -> Result<Vec<VideoStream>> {
        self.resolve_hoster(&hoster)
    }

    fn filters(&mut self) -> Result<Vec<FilterDefinition>> {
        Ok(anikoto_filters(2027))
    }

    fn preferences(&mut self) -> Result<Vec<PreferenceDefinition>> {
        Ok(anikoto_preferences::<C>())
    }

    fn item_url(&mut self, item: &CatalogItem) -> Result<Option<String>> {
        Ok(Some(absolute_url(
            &self.base_url(),
            item.url.as_deref().unwrap_or(&item.key),
        )?))
    }

    fn episode_url(
        &mut self,
        _item: &CatalogItem,
        episode: &VideoEpisode,
    ) -> Result<Option<String>> {
        episode
            .url
            .as_deref()
            .map(|url| absolute_url(&self.base_url(), url))
            .transpose()
    }

    fn handle_url(&mut self, candidate: &str) -> Result<Option<UrlResolveResult>> {
        let base = Url::parse(&self.base_url()).map_err(url_error)?;
        let url = Url::parse(candidate).map_err(url_error)?;
        if base.host_str() != url.host_str() || !url.path().starts_with("/watch/") {
            return Ok(None);
        }
        let (item_path, episode_number) = split_episode_path(url.path());
        let item_url = absolute_url(&self.base_url(), &item_path)?;
        let item = self.details(CatalogItem {
            key: item_path.clone(),
            url: Some(item_url),
            language: Some(C::LANG.to_owned()),
            ..CatalogItem::default()
        })?;
        let mut result = UrlResolveResult {
            item: Some(item),
            ..UrlResolveResult::default()
        };
        if let Some(number) = episode_number {
            result.episode_key = Some(url.path().to_owned());
            result.video_episode = Some(VideoEpisode {
                key: url.path().to_owned(),
                episode_number: Some(number),
                url: Some(url.to_string()),
                language: Some(C::LANG.to_owned()),
                ..VideoEpisode::default()
            });
        }
        Ok(Some(result))
    }
}

pub fn listing_url(base: &str, section: &str, page: u32) -> Result<String> {
    let mut url = Url::parse(base).map_err(url_error)?;
    url.set_path(&format!("/{}/", section.trim_matches('/')));
    url.query_pairs_mut()
        .append_pair("page", &page.max(1).to_string());
    Ok(url.to_string())
}

pub fn search_url(base: &str, query: &str, page: u32, filters: &Value) -> Result<String> {
    search_url_for::<StandardAnikotoConfig>(base, query, page, filters)
}

pub fn search_url_for<C: AnikotoConfig>(
    base: &str,
    query: &str,
    page: u32,
    filters: &Value,
) -> Result<String> {
    let mut url = Url::parse(base).map_err(url_error)?;
    url.set_path("/filter");
    let vrf = if C::should_generate_search_vrf(query) {
        vrf_encrypt(query)
    } else {
        String::new()
    };
    let mut pairs = url.query_pairs_mut();
    pairs
        .append_pair("keyword", query)
        .append_pair("page", &page.max(1).to_string())
        .append_pair("vrf", &vrf);
    for key in [
        "genre",
        "season",
        "year",
        "term_type",
        "status",
        "language",
        "rating",
    ] {
        for value in filter_values(filters, key) {
            pairs.append_pair(&format!("{key}[]"), &C::map_filter_value(key, &value));
        }
    }
    if let Some(sort) = filters
        .get("sort")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        pairs.append_pair("sort", sort);
    }
    drop(pairs);
    Ok(url.to_string())
}

fn filter_values(filters: &Value, key: &str) -> Vec<String> {
    match filters.get(key) {
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Value::Object(values)) => values
            .iter()
            .filter(|(_, value)| value.as_bool().unwrap_or(false))
            .map(|(key, _)| key.clone())
            .collect(),
        Some(Value::String(value)) if !value.is_empty() => vec![value.clone()],
        _ => Vec::new(),
    }
}

fn play_safe_filters(filters: &Value) -> Result<Value> {
    let mut filters = filters
        .as_object()
        .cloned()
        .ok_or_else(|| Error::new("Anikoto search filters must be a JSON object"))?;
    filters.insert("rating".into(), json!(PLAY_ALLOWED_RATINGS));
    if let Some(Value::Array(genres)) = filters.get_mut("genre") {
        genres.retain(|value| value.as_str() != Some("214"));
    }
    Ok(Value::Object(filters))
}

pub fn parse_listing_html(source: &str, base: &str) -> Result<Paged<CatalogItem>> {
    parse_listing_html_for::<StandardAnikotoConfig>(source, base)
}

pub fn parse_listing_html_for<C: AnikotoConfig>(
    source: &str,
    base: &str,
) -> Result<Paged<CatalogItem>> {
    if let Some(result) = delivery::native_listing::<C>(source, base) {
        return result;
    }
    let document = html::document(source);
    let items = selector("div.ani.items > div.item")?;
    let link = selector("a.name")?;
    let image = selector(C::listing_thumbnail_selector())?;
    let next = selector("nav > ul.pagination > li.active ~ li")?;
    let mut entries = Vec::new();
    for element in document.select(&items) {
        let Some(anchor) = element.select(&link).next() else {
            continue;
        };
        let Some(href) = attr(anchor, "href") else {
            continue;
        };
        let title = normalize_space(&html::text(anchor));
        if title.is_empty() {
            continue;
        }
        let href = absolute_url(base, &strip_episode_suffix(&href))?;
        let key = Url::parse(&href).map_err(url_error)?.path().to_owned();
        let cover = element.select(&image).next().and_then(|image| {
            attr(image, "data-src")
                .or_else(|| attr(image, "src"))
                .and_then(|candidate| absolute_url(base, &candidate).ok())
        });
        let mut item = CatalogItem::new(key, title);
        item.url = Some(href);
        item.cover = cover.map(Into::into);
        // The request that produced this listing is forced to the
        // non-explicit ratings accepted by the Play-safe package.
        item.content_rating = Some("suggestive".to_owned());
        entries.push(item);
    }
    Ok(Paged::new(entries, document.select(&next).next().is_some()))
}

pub fn parse_details_html(source: &str, page_url: &str) -> Result<CatalogItem> {
    parse_details_html_for::<StandardAnikotoConfig>(source, page_url)
}

pub fn parse_details_html_for<C: AnikotoConfig>(
    source: &str,
    page_url: &str,
) -> Result<CatalogItem> {
    let document = html::document(source);
    let title = first_text(&document, "h1.title, h2.title")
        .ok_or_else(|| Error::new("Anikoto details page has no title"))?;
    let mut item = CatalogItem::new(Url::parse(page_url).map_err(url_error)?.path(), title);
    item.url = Some(page_url.to_owned());
    item.cover = first_element(&document, C::detail_thumbnail_selector())
        .and_then(|image| attr(image, "data-src").or_else(|| attr(image, "src")))
        .and_then(|url| absolute_url(page_url, &url).ok())
        .map(Into::into);
    item.tags = metadata_links(&document, "Genres")?;
    item.authors = metadata_links(&document, "Studios")?;
    item.description = first_text(&document, C::synopsis_content_selector());
    item.rating =
        metadata_value(&document, C::score_label())?.and_then(|value| extract_decimal(&value));
    if let Some(aliases) = first_text(&document, C::alias_container_selector()) {
        item.extra.insert("aliases".into(), json!(aliases));
    }
    item.status = metadata_value(&document, "Status")?.map(|value| {
        let status = match value.to_ascii_lowercase().as_str() {
            "ongoing anime" | "currently airing" => "ongoing",
            "finished airing" | "completed" => "completed",
            _ => "unknown",
        };
        json!(status)
    });
    if let Some(id) = first_attr(&document, "[data-id]", "data-id")
        .or_else(|| first_attr(&document, "[data-tip]", "data-tip"))
    {
        item.extra.insert("animeId".into(), json!(id));
    }
    item.initialized = true;
    item.content_rating = Some("suggestive".to_owned());
    Ok(item)
}

fn apply_content_rating(item: &mut CatalogItem) {
    let explicit = item.tags.iter().any(|tag| {
        let normalized = tag.trim().to_ascii_lowercase();
        BLOCKED_CONTENT_TAGS.iter().any(|blocked| {
            normalized == *blocked
                || normalized.contains(&format!("{blocked} "))
                || normalized.contains(&format!(" {blocked}"))
        })
    });
    item.content_rating = Some(if explicit { "adult" } else { "suggestive" }.to_owned());
}

pub fn parse_episodes_json(source: &str, anime_url: &str) -> Result<Vec<VideoEpisode>> {
    parse_episodes_json_for::<StandardAnikotoConfig>(source, anime_url)
}

pub fn parse_episodes_json_for<C: AnikotoConfig>(
    source: &str,
    anime_url: &str,
) -> Result<Vec<VideoEpisode>> {
    let fragment = result_fragment(source)?;
    let document = html::fragment(&fragment);
    let episodes = selector(C::episode_list_selector())?;
    let name = selector("span.d-title")?;
    let mut entries = Vec::new();
    for anchor in document.select(&episodes) {
        let number = attr(anchor, "data-num")
            .and_then(|value| value.parse::<f32>().ok())
            .unwrap_or_default();
        let ids = attr(anchor, "data-ids").unwrap_or_default();
        if ids.is_empty() {
            continue;
        }
        let parent = anchor.parent().and_then(ElementRef::wrap);
        let title_attr = parent
            .and_then(|element| attr(element, "title"))
            .unwrap_or_default();
        let episode_title = parent
            .and_then(|element| element.select(&name).next())
            .map(html::text)
            .filter(|value| !value.is_empty())
            .or_else(|| episode_title_from_tooltip(&title_attr));
        let number_label = number_label(number);
        let default_title = format!("Episode {number_label}");
        let episode_path = format!(
            "{}/ep-{number_label}",
            strip_episode_suffix(Url::parse(anime_url).map_err(url_error)?.path())
        );
        let mut extra = BTreeMap::new();
        extra.insert("serverIds".into(), json!(ids));
        extra.insert("episodePath".into(), json!(episode_path));
        for (attribute, key) in [
            ("data-mal", "malId"),
            ("data-slug", "slug"),
            ("data-timestamp", "timestamp"),
        ] {
            if let Some(value) = attr(anchor, attribute).filter(|value| !value.is_empty()) {
                extra.insert(key.into(), json!(value));
            }
        }
        let labels: Vec<String> = [
            (attr(anchor, "data-sub").as_deref() == Some("1"), "Sub"),
            (
                title_attr.to_ascii_lowercase().contains("softsub"),
                "SoftSub",
            ),
            (attr(anchor, "data-dub").as_deref() == Some("1"), "Dub"),
        ]
        .into_iter()
        .filter(|(present, _)| *present)
        .map(|(_, label)| label.to_owned())
        .collect();
        let release_group = (!labels.is_empty()).then(|| labels.join(" & "));
        let date_uploaded = attr(anchor, "data-timestamp")
            .and_then(|value| value.parse::<i64>().ok())
            .and_then(|timestamp| timestamp.checked_mul(1_000))
            .or_else(|| episode_date_from_tooltip(&title_attr));
        entries.push(VideoEpisode {
            key: format!("{ids}&epurl={episode_path}"),
            title: Some(match episode_title {
                Some(value) if value != default_title => format!("{default_title}: {value}"),
                _ => default_title,
            }),
            episode_number: Some(number),
            date_uploaded,
            url: Some(absolute_url(anime_url, &episode_path)?),
            release_group,
            is_filler: has_class(anchor, "filler"),
            labels,
            extra,
            ..VideoEpisode::default()
        });
    }
    // The site renders episodes oldest-first, while the Manatan SDK contract
    // requires extension episode lists to be newest-first. Keep that ordering
    // normalization at the shared source boundary so every Anikoto-theme
    // package produces the same host-independent episode identity.
    entries.reverse();
    Ok(entries)
}

fn episode_title_from_tooltip(tooltip: &str) -> Option<String> {
    let title = ["Release:", "Released:", "Softsub"]
        .into_iter()
        .fold(tooltip, |current, marker| {
            current
                .split_once(marker)
                .map_or(current, |(before, _)| before)
        })
        .trim();
    (!title.is_empty()).then(|| title.to_owned())
}

fn episode_date_from_tooltip(tooltip: &str) -> Option<i64> {
    static RELEASE_DATE: OnceLock<Regex> = OnceLock::new();
    let capture = RELEASE_DATE
        .get_or_init(|| {
            Regex::new(r"Releas(?:e|ed):\s*(\d{4}/\d{2}/\d{2}\s+\d{2}:\d{2})")
                .expect("valid episode release date pattern")
        })
        .captures(tooltip)?
        .get(1)?
        .as_str();
    NaiveDateTime::parse_from_str(capture, "%Y/%m/%d %H:%M")
        .ok()
        .map(|date| date.and_utc().timestamp_millis())
}

pub fn parse_server_list_html(source: &str, episode_path: &str) -> Result<Vec<VideoHoster>> {
    parse_server_list_html_for::<StandardAnikotoConfig>(source, episode_path)
}

pub fn parse_server_list_html_for<C: AnikotoConfig>(
    source: &str,
    episode_path: &str,
) -> Result<Vec<VideoHoster>> {
    let document = html::fragment(source);
    let types = selector(C::server_group_selector())?;
    let label_selector = selector("label")?;
    let servers = selector(C::server_item_selector())?;
    let server_name_selector = C::server_name_selector().map(selector).transpose()?;
    let mut hosters = Vec::new();
    for group in document.select(&types) {
        let label_text = group
            .select(&label_selector)
            .next()
            .map(html::text)
            .unwrap_or_default();
        let kind = type_label(
            &label_text,
            attr(group, "data-type").as_deref().unwrap_or_default(),
        );
        for server in group.select(&servers) {
            if has_class(server, "download-icon") {
                continue;
            }
            let Some(server_id) = attr(server, "data-link-id") else {
                continue;
            };
            let raw_name = server_name_selector
                .as_ref()
                .and_then(|selector| server.select(selector).next())
                .map(html::text)
                .unwrap_or_else(|| html::text(server));
            let name = C::canonical_server_name(&normalize_space(&raw_name));
            if name.is_empty() {
                continue;
            }
            hosters.push(VideoHoster {
                key: server_id.clone(),
                name: format!("{} - {kind}", name.trim_end_matches(['-', ' '])),
                lazy: true,
                internal_data: Some(json!({"type": kind, "serverId": server_id, "serverName": name, "episodePath": episode_path}).to_string()),
                ..VideoHoster::default()
            });
        }
    }
    Ok(hosters)
}

const DEFAULT_TYPES: &[&str] = &["Sub", "HSub", "Dub", "A-Dub"];

fn enabled_values(key: &str, defaults: &[&str]) -> Vec<String> {
    // An absent preference means the choices shown in settings. An explicitly
    // empty selection must stay empty, and unlisted servers must stay disabled.
    context::preference::<Vec<String>>(key)
        .ok()
        .flatten()
        .unwrap_or_else(|| defaults.iter().map(|value| (*value).into()).collect())
}

fn filter_hosters<C: AnikotoConfig>(hosters: Vec<VideoHoster>) -> Vec<VideoHoster> {
    let enabled_servers = enabled_values("servers", C::HOSTERS);
    let enabled_types = enabled_values("types", DEFAULT_TYPES);
    let preferred_server = context::preference::<String>("server").ok().flatten();
    let preferred_server = preferred_server
        .as_deref()
        .or_else(|| C::HOSTERS.first().copied());
    let mut preferred = Vec::new();
    let mut others = Vec::new();
    for hoster in hosters {
        let Some(data) = hoster
            .internal_data
            .as_deref()
            .and_then(|value| serde_json::from_str::<HosterData>(value).ok())
        else {
            continue;
        };
        if !enabled_servers
            .iter()
            .any(|value| C::server_matches(value, &data.server_name))
            || !enabled_types
                .iter()
                .any(|value| type_matches(value, &data.kind))
        {
            continue;
        }
        // Stable stream sorting keeps the preferred server first for equal language and quality.
        if preferred_server.is_some_and(|value| C::server_matches(value, &data.server_name)) {
            preferred.push(hoster);
        } else {
            others.push(hoster);
        }
    }
    preferred.extend(others);
    preferred
}

fn type_matches(configured: &str, actual: &str) -> bool {
    configured.eq_ignore_ascii_case(actual)
        || (configured.eq_ignore_ascii_case("HSub") && actual.eq_ignore_ascii_case("H-Sub"))
}

fn stream(
    url: &str,
    data: &HosterData,
    referer: Option<&str>,
    subtitles: Vec<MediaTrack>,
    intro: Option<MediaSegment>,
    outro: Option<MediaSegment>,
) -> Result<VideoStream> {
    let parsed = Url::parse(url).map_err(url_error)?;
    let stream_host = require(parsed.host_str(), "stream URL has no host")?;
    let referer = referer
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}://{stream_host}/", parsed.scheme()));
    let referer_url = Url::parse(&referer).map_err(url_error)?;
    let origin = format!(
        "{}://{}",
        referer_url.scheme(),
        require(referer_url.host_str(), "stream referer has no host")?
    );
    let headers = BTreeMap::from([
        ("Referer".into(), referer),
        ("Origin".into(), origin),
        // Carry the resolver's browser identity into HLS and thumbnail fetches.
        (
            "User-Agent".into(),
            manatan_sdk::client::BROWSER_USER_AGENT.into(),
        ),
    ]);
    let preferred_type = context::preference::<String>("type").ok().flatten();
    Ok(VideoStream {
        url: url.to_owned(),
        name: Some(format!(
            "{} - {} - Auto",
            data.server_name.trim_end_matches(['-', ' ']),
            data.kind
        )),
        quality: Some("Auto".into()),
        format: Some("hls".into()),
        is_hls: true,
        preferred: type_matches(
            preferred_type.as_deref().unwrap_or(DEFAULT_TYPES[0]),
            &data.kind,
        ),
        initialized: true,
        headers,
        subtitles,
        intro,
        outro,
        mpv_args: vec![PlayerArg {
            name: "demuxer-lavf-o".into(),
            value: "force_mpegts=1".into(),
        }],
        ffmpeg_stream_args: vec![PlayerArg {
            name: "force_mpegts".into(),
            value: "1".into(),
        }],
        ..VideoStream::default()
    })
}

pub fn vrf_encrypt(input: &str) -> String {
    let mut value = exchange(input, "AP6GeR8H0lwUz1", "UAz8Gwl10P6ReH");
    value = general_purpose::URL_SAFE.encode(rc4("ItFKjuWokn4ZpB", value.as_bytes()));
    value = general_purpose::URL_SAFE.encode(rc4("fOyt97QWFB3", value.as_bytes()));
    value = exchange(&value, "1majSlPQd2M5", "da1l2jSmP5QM");
    value = exchange(&value, "CPYvHj09Au3", "0jHA9CPYu3v");
    value = value.chars().rev().collect();
    value = general_purpose::URL_SAFE.encode(rc4("736y1uTJpBLUX", value.as_bytes()));
    general_purpose::URL_SAFE.encode(value.as_bytes())
}

fn rc4(key: &str, input: &[u8]) -> Vec<u8> {
    let key = key.as_bytes();
    let mut state = [0u8; 256];
    for (index, value) in state.iter_mut().enumerate() {
        *value = index as u8;
    }
    let mut j = 0usize;
    for index in 0..256 {
        j = (j + state[index] as usize + key[index % key.len()] as usize) & 255;
        state.swap(index, j);
    }
    let (mut i, mut j) = (0usize, 0usize);
    input
        .iter()
        .map(|byte| {
            i = (i + 1) & 255;
            j = (j + state[i] as usize) & 255;
            state.swap(i, j);
            byte ^ state[(state[i] as usize + state[j] as usize) & 255]
        })
        .collect()
}

fn exchange(input: &str, source: &str, target: &str) -> String {
    input
        .chars()
        .map(|character| {
            source
                .find(character)
                .and_then(|index| target.chars().nth(index))
                .unwrap_or(character)
        })
        .collect()
}

pub fn anikoto_filters(current_year: i32) -> Vec<FilterDefinition> {
    vec![
        select(
            "sort",
            "Sort order",
            &[
                ("Default", "default"),
                ("Latest Updated", "latest-updated"),
                ("Latest Added", "latest-added"),
                ("Score", "score"),
                ("Name A-Z", "name-az"),
                ("Release Date", "release-date"),
                ("Most Viewed", "most-viewed"),
                ("Number of episodes", "number_of_episodes"),
            ],
        ),
        check_group(
            "genre",
            "Genre",
            &[
                ("Action", "1"),
                ("Adventure", "2"),
                ("Comedy", "8"),
                ("Drama", "62"),
                ("Fantasy", "3"),
                ("Harem", "215"),
                ("Historical", "70"),
                ("Horror", "222"),
                ("Isekai", "74"),
                ("Magic", "203"),
                ("Martial Arts", "114"),
                ("Mecha", "123"),
                ("Military", "125"),
                ("Music", "242"),
                ("Mystery", "57"),
                ("Psychological", "73"),
                ("Romance", "28"),
                ("School", "14"),
                ("Sci-Fi", "12"),
                ("Seinen", "50"),
                ("Shoujo", "252"),
                ("Shounen", "15"),
                ("Slice of Life", "35"),
                ("Sports", "29"),
                ("Super Power", "16"),
                ("Supernatural", "9"),
                ("Thriller", "54"),
            ],
        ),
        check_group(
            "season",
            "Season",
            &[
                ("Fall", "fall"),
                ("Summer", "summer"),
                ("Spring", "spring"),
                ("Winter", "winter"),
            ],
        ),
        FilterDefinition::Group {
            id: "year".into(),
            name: "Year".into(),
            filters: (1980..=current_year + 1)
                .rev()
                .map(|year| FilterDefinition::CheckBox {
                    id: year.to_string(),
                    name: year.to_string(),
                    default: false,
                })
                .collect(),
        },
        check_group(
            "term_type",
            "Type",
            &[
                ("Movie", "Movie"),
                ("TV", "TV"),
                ("OVA", "OVA"),
                ("ONA", "ONA"),
                ("Special", "Special"),
                ("Music", "Music"),
            ],
        ),
        check_group(
            "status",
            "Status",
            &[
                ("Finished Airing", "finished-airing"),
                ("Currently Airing", "currently-airing"),
                ("Not Yet Aired", "not-yet-aired"),
            ],
        ),
        check_group("language", "Language", &[("Sub", "sub"), ("Dub", "dub")]),
        check_group(
            "rating",
            "Rating",
            &[
                ("PG", "PG"),
                ("PG-13", "PG-13"),
                ("G", "G"),
                ("R", "R"),
                ("R+", "R+"),
            ],
        ),
    ]
}

fn anikoto_preferences<C: AnikotoConfig>() -> Vec<PreferenceDefinition> {
    vec![
        PreferenceDefinition::Select {
            key: "domain".into(),
            title: "Preferred domain".into(),
            options: C::DOMAINS
                .iter()
                .map(|host| OptionItem {
                    label: (*host).into(),
                    value: format!("https://{host}"),
                })
                .collect(),
            default: C::BASE_URL.into(),
        },
        PreferenceDefinition::Select {
            key: "quality".into(),
            title: "Preferred quality".into(),
            options: options(&[
                ("1080p", "1080p"),
                ("720p", "720p"),
                ("480p", "480p"),
                ("360p", "360p"),
            ]),
            default: "1080p".into(),
        },
        PreferenceDefinition::Select {
            key: "server".into(),
            title: "Preferred server".into(),
            options: C::HOSTERS
                .iter()
                .map(|value| OptionItem {
                    label: (*value).into(),
                    value: (*value).into(),
                })
                .collect(),
            default: C::HOSTERS.first().copied().unwrap_or_default().into(),
        },
        PreferenceDefinition::MultiSelect {
            key: "servers".into(),
            title: "Enabled servers".into(),
            summary: None,
            options: C::HOSTERS
                .iter()
                .map(|value| OptionItem {
                    label: (*value).into(),
                    value: (*value).into(),
                })
                .collect(),
            default: C::HOSTERS.iter().map(|value| (*value).into()).collect(),
        },
        PreferenceDefinition::Select {
            key: "type".into(),
            title: "Preferred language".into(),
            options: options(&[
                ("Sub", "Sub"),
                ("Hard Sub", "HSub"),
                ("Dub", "Dub"),
                ("Alternate Dub", "A-Dub"),
            ]),
            default: DEFAULT_TYPES[0].into(),
        },
        PreferenceDefinition::MultiSelect {
            key: "types".into(),
            title: "Enabled languages".into(),
            summary: None,
            options: options(&[
                ("Sub", "Sub"),
                ("Hard Sub", "HSub"),
                ("Dub", "Dub"),
                ("Alternate Dub", "A-Dub"),
            ]),
            default: DEFAULT_TYPES.iter().map(|value| (*value).into()).collect(),
        },
    ]
}

fn select(id: &str, name: &str, values: &[(&str, &str)]) -> FilterDefinition {
    FilterDefinition::Select {
        id: id.into(),
        name: name.into(),
        options: options(values),
        default_index: 0,
    }
}

fn check_group(id: &str, name: &str, values: &[(&str, &str)]) -> FilterDefinition {
    FilterDefinition::Group {
        id: id.into(),
        name: name.into(),
        filters: values
            .iter()
            .map(|(label, value)| FilterDefinition::CheckBox {
                id: (*value).into(),
                name: (*label).into(),
                default: false,
            })
            .collect(),
    }
}

fn options(values: &[(&str, &str)]) -> Vec<OptionItem> {
    values
        .iter()
        .map(|(label, value)| OptionItem {
            label: (*label).into(),
            value: (*value).into(),
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HosterData {
    #[serde(rename = "type")]
    kind: String,
    server_id: String,
    server_name: String,
    episode_path: String,
}

#[derive(Debug, Deserialize)]
struct ResultResponse {
    result: String,
}

#[derive(Debug, Deserialize)]
struct ServerResponse {
    result: ServerResult,
}

#[derive(Debug, Deserialize)]
struct ServerResult {
    url: String,
    #[serde(default, rename = "skip_data")]
    skip_data: Option<SkipData>,
}

#[derive(Debug, Deserialize)]
struct SkipData {
    #[serde(default)]
    intro: Vec<f64>,
    #[serde(default)]
    outro: Vec<f64>,
}

#[derive(Debug, Deserialize)]
struct SourceResponse {
    #[serde(default)]
    sources: Value,
    #[serde(default)]
    enc: Option<String>,
    #[serde(default, rename = "t")]
    tokenized: Option<u8>,
    #[serde(default)]
    tracks: Option<Vec<SourceTrack>>,
}

#[derive(Debug, Deserialize)]
struct SourceTrack {
    file: String,
    kind: String,
    #[serde(default)]
    label: String,
}

fn result_fragment(source: &str) -> Result<String> {
    serde_json::from_str::<ResultResponse>(source)
        .map(|response| response.result)
        .map_err(Error::from)
}

fn source_url(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Object(value) => value.get("file").and_then(Value::as_str).map(str::to_owned),
        Value::Array(value) => value.first().and_then(source_url),
        _ => None,
    }
}

fn parse_source_response(source: &str) -> Result<(SourceResponse, String)> {
    let response: SourceResponse = serde_json::from_str(source)?;
    let url = match source_url(&response.sources) {
        Some(url) => Some(url),
        None => response
            .enc
            .as_deref()
            .map(decrypt_megaplay_source)
            .transpose()?
            .as_ref()
            .and_then(source_url),
    };
    let url = url
        .filter(|value| value.starts_with("http"))
        .ok_or_else(|| Error::new("player source API returned no HLS URL"))?;
    Ok((response, url))
}

fn decrypt_megaplay_source(encrypted: &str) -> Result<Value> {
    let mut ciphertext = general_purpose::URL_SAFE_NO_PAD
        .decode(encrypted)
        .or_else(|_| general_purpose::URL_SAFE.decode(encrypted))
        .or_else(|_| general_purpose::STANDARD.decode(encrypted))
        .map_err(|error| Error::new(format!("invalid encrypted player source: {error}")))?;
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err(Error::new(
            "encrypted player source has invalid AES block length",
        ));
    }

    let mut key = [0_u8; 32];
    key[..16].copy_from_slice(b"i?LMTAx0Q6,:}50U");
    let iv = *b"W0;27ToaUpl_P%'c";
    let cipher = Aes256::new_from_slice(&key)
        .map_err(|error| Error::new(format!("invalid player source key: {error}")))?;
    let mut previous = iv;
    let (blocks, remainder) = ciphertext.as_chunks_mut::<16>();
    debug_assert!(remainder.is_empty());
    for block in blocks {
        let encrypted_block = *block;
        cipher.decrypt_block(GenericArray::from_mut_slice(block));
        for (byte, previous_byte) in block.iter_mut().zip(previous) {
            *byte ^= previous_byte;
        }
        previous = encrypted_block;
    }

    let padding = usize::from(*ciphertext.last().unwrap_or(&0));
    if padding == 0
        || padding > 16
        || padding > ciphertext.len()
        || !ciphertext[ciphertext.len() - padding..]
            .iter()
            .all(|byte| usize::from(*byte) == padding)
    {
        return Err(Error::new(
            "encrypted player source has invalid PKCS#7 padding",
        ));
    }
    ciphertext.truncate(ciphertext.len() - padding);
    serde_json::from_slice(&ciphertext).map_err(Error::from)
}

fn sign_megaplay_url(source: &str, now_millis: i64) -> Result<String> {
    let mut url = Url::parse(source).map_err(url_error)?;
    let Some(relative_path) = url.path().strip_prefix("/anime/") else {
        return Ok(source.to_owned());
    };
    let token_path = relative_path
        .strip_suffix("/master.m3u8")
        .unwrap_or(relative_path);
    let expires = now_millis.div_euclid(1_000).saturating_add(120);
    let payload = format!("{expires}|{token_path}");
    let signature = hmac_sha256(b"MpCdnT0k3n!9f2K#xQ7vL5mR8wN1pY4s", payload.as_bytes());
    let token = format!(
        "{}.{}",
        general_purpose::URL_SAFE_NO_PAD.encode(payload),
        general_purpose::URL_SAFE_NO_PAD.encode(signature)
    );
    url.query_pairs_mut().append_pair("token", &token);
    Ok(url.into())
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0_u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        key_block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36_u8; BLOCK_SIZE];
    let mut outer_pad = [0x5c_u8; BLOCK_SIZE];
    for index in 0..BLOCK_SIZE {
        inner_pad[index] ^= key_block[index];
        outer_pad[index] ^= key_block[index];
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner);
    outer.finalize().into()
}

fn source_api_url(embed_url: &str, endpoint: &str, data_id: &str) -> Result<String> {
    let mut url = Url::parse(embed_url).map_err(url_error)?;
    let session = url
        .query_pairs()
        .find(|(key, _)| key == "s")
        .map(|(_, value)| value.into_owned());
    url.set_path(&format!("/stream/{endpoint}"));
    url.set_query(None);
    url.set_fragment(None);
    let mut query = url.query_pairs_mut();
    query.append_pair("id", data_id).append_pair("st", "other");
    if let Some(session) = session {
        query.append_pair("s", &session);
    }
    drop(query);
    Ok(url.into())
}

fn segment(values: &[f64]) -> Option<MediaSegment> {
    (values.len() >= 2 && values[1] > values[0]).then(|| MediaSegment {
        start_seconds: values[0],
        end_seconds: values[1],
    })
}

fn sort_streams(mut streams: Vec<VideoStream>) -> Vec<VideoStream> {
    let quality = context::preference::<String>("quality")
        .ok()
        .flatten()
        .unwrap_or_else(|| "1080p".into());
    streams.sort_by_key(|stream| stream.quality.as_deref() != Some(quality.as_str()));
    streams.sort_by_key(|stream| !stream.preferred);
    streams
}

fn type_label(label: &str, data_type: &str) -> String {
    match label.trim().to_ascii_lowercase().as_str() {
        "sub" => "Sub".into(),
        "h-sub" => "H-Sub".into(),
        "hsub" => "HSub".into(),
        "dub" => "Dub".into(),
        "a-dub" | "adub" => "A-Dub".into(),
        "s-sub" => "S-Sub".into(),
        _ => match data_type.to_ascii_lowercase().as_str() {
            "sub" => "Sub".into(),
            "hsub" => "HSub".into(),
            "dub" => "Dub".into(),
            "adub" => "A-Dub".into(),
            "" => {
                if label.is_empty() {
                    "Unknown".into()
                } else {
                    label.into()
                }
            }
            value => value.into(),
        },
    }
}

fn mapper_name(value: &str) -> String {
    match value.to_ascii_lowercase().as_str() {
        "gogoanime" => "Vidstream".into(),
        "anivibe" => "Vibe-Stream".into(),
        "animepahe" => "Kiwi-Stream".into(),
        _ => value.into(),
    }
}

fn strip_episode_suffix(value: &str) -> String {
    Regex::new(r"(?i)/ep-[0-9]+(?:\.[0-9]+)?/?$")
        .unwrap()
        .replace(value, "")
        .into_owned()
}

fn split_episode_path(value: &str) -> (String, Option<f32>) {
    let number = Regex::new(r"(?i)/ep-([0-9]+(?:\.[0-9]+)?)/?$")
        .unwrap()
        .captures(value)
        .and_then(|captures| captures.get(1))
        .and_then(|value| value.as_str().parse().ok());
    (strip_episode_suffix(value), number)
}

fn number_label(value: f32) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        value.to_string()
    }
}

fn extra_string(episode: &VideoEpisode, key: &str) -> Result<String> {
    episode
        .extra
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| Error::new(format!("episode is missing {key}")))
}

fn is_hls_url(value: &str) -> bool {
    value.contains(".m3u8") && !value.contains("/stream/")
}

fn capture(source: &str, pattern: &str, group: usize) -> Option<String> {
    Regex::new(pattern)
        .ok()?
        .captures(source)?
        .get(group)
        .map(|value| value.as_str().to_owned())
}

fn encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn ensure_depth(depth: u8) -> Result<()> {
    if depth > 3 {
        Err(Error::new("player iframe nesting exceeded the safe limit"))
    } else {
        Ok(())
    }
}

fn host(value: &str) -> Result<String> {
    Url::parse(value)
        .map_err(url_error)?
        .host_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::new("URL has no host"))
}

fn selector(value: &str) -> Result<Selector> {
    html::selector(value)
}
fn attr(element: ElementRef<'_>, name: &str) -> Option<String> {
    html::attribute(element, name)
}
fn first_element<'a>(document: &'a Html, value: &str) -> Option<ElementRef<'a>> {
    selector(value)
        .ok()
        .and_then(|selector| document.select(&selector).next())
}
fn first_text(document: &Html, value: &str) -> Option<String> {
    first_element(document, value)
        .map(html::text)
        .filter(|value| !value.is_empty())
}
fn first_attr(document: &Html, value: &str, name: &str) -> Option<String> {
    first_element(document, value).and_then(|element| attr(element, name))
}
fn metadata_links(document: &Html, label: &str) -> Result<Vec<String>> {
    let containers = selector("div")?;
    let links = selector("span > a")?;
    for container in document.select(&containers) {
        let value = normalize_space(&html::text(container));
        if value.starts_with(label) {
            let entries = container
                .select(&links)
                .map(html::text)
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>();
            if !entries.is_empty() {
                return Ok(entries);
            }
        }
    }
    Ok(Vec::new())
}
fn metadata_value(document: &Html, label: &str) -> Result<Option<String>> {
    let containers = selector("div")?;
    let span = selector("span")?;
    for container in document.select(&containers) {
        let value = normalize_space(&html::text(container));
        if value.starts_with(label) {
            if let Some(value) = container.select(&span).next().map(html::text) {
                if !value.is_empty() {
                    return Ok(Some(value));
                }
            }
        }
    }
    Ok(None)
}
fn extract_decimal(value: &str) -> Option<f32> {
    Regex::new(r"[0-9]+(?:\.[0-9]+)?")
        .ok()?
        .find(value)?
        .as_str()
        .parse()
        .ok()
}
fn has_class(element: ElementRef<'_>, name: &str) -> bool {
    element.value().classes().any(|value| value == name)
}
fn url_error(error: url::ParseError) -> Error {
    Error::new(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_install_filters_unlisted_servers_before_resolution() {
        let hoster = |name: &str| VideoHoster {
            name: name.into(),
            internal_data: Some(
                json!({
                    "type": "Sub",
                    "serverId": "1",
                    "serverName": name,
                    "episodePath": "/watch/example"
                })
                .to_string(),
            ),
            ..VideoHoster::default()
        };
        let filtered =
            filter_hosters::<AlternateLayout>(vec![hoster("Kiwi-Stream"), hoster("Unlisted")]);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "Kiwi-Stream");
    }

    #[test]
    fn hard_sub_matches_both_server_labels() {
        assert!(type_matches("HSub", "H-Sub"));
        assert!(type_matches("HSub", "HSub"));
        assert!(!type_matches("Sub", "H-Sub"));
    }

    #[test]
    fn language_preference_survives_an_unavailable_server() {
        let candidate = |kind: &str| {
            let data = HosterData {
                kind: kind.into(),
                server_name: "Backup".into(),
                server_id: "1".into(),
                episode_path: "/watch/example".into(),
            };
            stream(
                "https://media.example.test/master.m3u8",
                &data,
                None,
                vec![],
                None,
                None,
            )
            .unwrap()
        };
        let ranked = sort_streams(vec![candidate("Dub"), candidate("Sub")]);
        assert!(ranked[0].preferred);
        assert_eq!(ranked[0].name.as_deref(), Some("Backup - Sub - Auto"));
        assert!(!ranked[1].preferred);
    }

    struct AlternateLayout;

    impl AnikotoConfig for AlternateLayout {
        const NAME: &'static str = "Alternate";
        const LANG: &'static str = "en";
        const BASE_URL: &'static str = "https://alternate.invalid";
        const DOMAINS: &'static [&'static str] = &["alternate.invalid"];
        const HOSTERS: &'static [&'static str] = &["Kiwi-Stream"];

        fn listing_thumbnail_selector() -> &'static str {
            "a.poster img"
        }

        fn detail_thumbnail_selector() -> &'static str {
            "section#w-info div.poster img"
        }

        fn synopsis_content_selector() -> &'static str {
            "div.synopsis > div.content"
        }

        fn score_label() -> &'static str {
            "Scores"
        }

        fn episode_list_selector() -> &'static str {
            "ul.episodes > li > a"
        }

        fn server_group_selector() -> &'static str {
            "div.type"
        }

        fn server_item_selector() -> &'static str {
            "a.server"
        }

        fn server_name_selector() -> Option<&'static str> {
            Some("span")
        }

        fn canonical_server_name(raw: &str) -> String {
            if raw.to_ascii_lowercase().starts_with("server") {
                let suffix = raw.get("Server".len()..).unwrap_or_default().trim();
                let suffix = if suffix.is_empty() {
                    String::new()
                } else {
                    format!(" {suffix}")
                };
                return format!("Kiwi-Stream{suffix}");
            }
            raw.trim_end_matches(['-', ' ']).to_owned()
        }

        fn server_matches(configured: &str, actual: &str) -> bool {
            configured.eq_ignore_ascii_case(actual)
                || actual.strip_prefix(configured).is_some_and(|suffix| {
                    let suffix = suffix.trim();
                    !suffix.is_empty() && suffix.chars().all(|value| value.is_ascii_digit())
                })
        }

        fn map_filter_value(key: &str, value: &str) -> String {
            if key == "rating" {
                value.to_ascii_lowercase().replace('-', "_")
            } else {
                value.to_owned()
            }
        }

        fn should_generate_search_vrf(query: &str) -> bool {
            !query.trim().is_empty()
        }
    }

    #[test]
    fn constructs_listing_search_and_vrf_urls() {
        assert_eq!(
            listing_url("https://animewave.to", "most-viewed", 2).unwrap(),
            "https://animewave.to/most-viewed/?page=2"
        );
        let url = search_url(
            "https://animewave.to",
            "one piece",
            3,
            &json!({"genre":["1","2"],"language":["sub"],"sort":"score"}),
        )
        .unwrap();
        assert!(url.contains("keyword=one+piece"));
        assert!(url.contains("genre%5B%5D=1"));
        assert!(url.contains("language%5B%5D=sub"));
        assert_eq!(vrf_encrypt("1642"), "cE9mNXJ6YVdvNzBacjZSTQ==");
    }

    #[test]
    fn constructs_typed_source_api_urls() {
        assert_eq!(
            source_api_url(
                "https://megaplay.buzz/stream/s-2/42/sub",
                "getSources",
                "42"
            )
            .unwrap(),
            "https://megaplay.buzz/stream/getSources?id=42&st=other"
        );
        let url = Url::parse(
            &source_api_url(
                "https://player.example:8443/stream/42/dub?s=a%2Bb%26c&ignored=1#fragment",
                "getSourcesNew",
                "42&43",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            url.origin().ascii_serialization(),
            "https://player.example:8443"
        );
        assert_eq!(url.path(), "/stream/getSourcesNew");
        assert_eq!(url.fragment(), None);
        assert_eq!(
            url.query_pairs().collect::<Vec<_>>(),
            vec![
                ("id".into(), "42&43".into()),
                ("st".into(), "other".into()),
                ("s".into(), "a+b&c".into()),
            ]
        );
    }

    #[test]
    fn parses_list_details_episodes_and_servers() {
        let page = parse_listing_html(
            include_str!("../tests/fixtures/list.html"),
            "https://animewave.to/",
        )
        .unwrap();
        assert_eq!(page.entries[0].title, "Example Anime");
        assert_eq!(page.entries[0].key, "/watch/example-anime-abcd");
        assert!(page.has_next_page);
        let details = parse_details_html(
            include_str!("../tests/fixtures/details.html"),
            "https://animewave.to/watch/example-anime-abcd",
        )
        .unwrap();
        assert_eq!(details.extra["animeId"], "42");
        assert_eq!(details.tags, ["Action", "Fantasy"]);
        let episodes = parse_episodes_json(
            include_str!("../tests/fixtures/episodes.json"),
            "https://animewave.to/watch/example-anime-abcd",
        )
        .unwrap();
        assert_eq!(episodes.len(), 2);
        assert_eq!(episodes[0].episode_number, Some(2.0));
        assert_eq!(episodes[0].title.as_deref(), Some("Episode 2: Second"));
        assert_eq!(episodes[0].date_uploaded, Some(2_000));
        assert_eq!(episodes[0].release_group.as_deref(), Some("Sub & SoftSub"));
        assert!(episodes[0].is_filler);
        assert_eq!(episodes[0].labels, ["Sub", "SoftSub"]);
        assert!(!episodes[1].is_filler);
        let fragment = result_fragment(include_str!("../tests/fixtures/servers.json")).unwrap();
        let hosters = parse_server_list_html(&fragment, "/watch/example-anime-abcd/ep-1").unwrap();
        assert_eq!(hosters[0].name, "VidPlay-1 - Sub");
    }

    #[test]
    fn rejects_malformed_required_payloads() {
        assert!(parse_details_html("<html></html>", "https://animewave.to/watch/missing").is_err());
        assert!(parse_episodes_json("{}", "https://animewave.to/watch/missing").is_err());
        assert!(ensure_depth(4).is_err());
    }

    #[test]
    fn enforces_play_safe_listings_and_classifies_detail_ratings() {
        let filters = play_safe_filters(&json!({
            "genre": ["1", "214"],
            "rating": ["Rx"]
        }))
        .unwrap();
        assert_eq!(filters["genre"], json!(["1"]));
        assert_eq!(filters["rating"], json!(PLAY_ALLOWED_RATINGS));

        let mut details = parse_details_html(
            r#"<html><h1 class="title">Blocked</h1><div>Genres <span><a>Hentai</a></span></div></html>"#,
            "https://animewave.to/watch/blocked",
        )
        .unwrap();
        apply_content_rating(&mut details);
        assert_eq!(details.content_rating.as_deref(), Some("adult"));

        let mut suggestive_details = parse_details_html(
            r#"<html><h1 class="title">Suggestive</h1><div>Genres <span><a>Ecchi</a></span></div></html>"#,
            "https://animewave.to/watch/suggestive",
        )
        .unwrap();
        apply_content_rating(&mut suggestive_details);
        assert_eq!(
            suggestive_details.content_rating.as_deref(),
            Some("suggestive")
        );
        assert!(!anikoto_filters(2027)
            .iter()
            .any(|filter| { serde_json::to_string(filter).unwrap().contains("Rx") }));
    }

    #[test]
    fn streams_match_the_native_mpv_transport_contract() {
        let data = HosterData {
            kind: "Sub".into(),
            server_id: "1".into(),
            server_name: "Vidstream-2".into(),
            episode_path: "/watch/example/ep-1".into(),
        };
        let video = stream(
            "https://fetch.nexabloom.top/anime/example/master.m3u8",
            &data,
            Some("https://megaplay.buzz/"),
            Vec::new(),
            None,
            None,
        )
        .unwrap();

        assert!(!video.requires_proxy);
        assert!(video.segment_processing.is_none());
        assert_eq!(
            video.headers.get("Origin").map(String::as_str),
            Some("https://megaplay.buzz")
        );
        assert_eq!(
            video.headers.get("User-Agent").map(String::as_str),
            Some(manatan_sdk::client::BROWSER_USER_AGENT)
        );
        assert_eq!(video.mpv_args[0].name, "demuxer-lavf-o");
        assert_eq!(video.mpv_args[0].value, "force_mpegts=1");
        assert_eq!(video.ffmpeg_stream_args[0].name, "force_mpegts");
        assert_eq!(video.ffmpeg_stream_args[0].value, "1");
    }

    #[test]
    fn supports_alternate_theme_selectors_and_normalization() {
        let listing = parse_listing_html_for::<AlternateLayout>(
            r#"<div class="ani items"><div class="item"><a class="name" href="/watch/a">A</a><a class="poster"><img data-src="/a.jpg"></a></div></div>"#,
            AlternateLayout::BASE_URL,
        )
        .unwrap();
        assert_eq!(
            listing.entries[0]
                .cover
                .as_ref()
                .map(|request| request.url.as_str()),
            Some("https://alternate.invalid/a.jpg")
        );

        let episodes = parse_episodes_json_for::<AlternateLayout>(
            r#"{"result":"<ul class='episodes'><li><a data-num='1' data-ids='7'></a></li></ul>"}"#,
            "https://alternate.invalid/watch/a",
        )
        .unwrap();
        assert_eq!(episodes.len(), 1);

        let hosters = parse_server_list_html_for::<AlternateLayout>(
            r#"<div class="type" data-type="sub"><a class="server" data-link-id="9"><span>Server 2</span></a></div>"#,
            "/watch/a/ep-1",
        )
        .unwrap();
        assert_eq!(hosters[0].name, "Kiwi-Stream 2 - Sub");
        assert!(AlternateLayout::server_matches(
            "Kiwi-Stream",
            "Kiwi-Stream 2"
        ));

        let search = search_url_for::<AlternateLayout>(
            AlternateLayout::BASE_URL,
            " ",
            1,
            &json!({"rating": ["PG-13"]}),
        )
        .unwrap();
        assert!(search.contains("rating%5B%5D=pg_13"));
        assert!(search.contains("vrf="));
    }

    #[test]
    fn decrypts_and_signs_current_megaplay_sources() {
        let (response, url) =
            parse_source_response(include_str!("../tests/fixtures/encrypted-sources.json"))
                .unwrap();
        assert_eq!(response.tokenized, Some(1));
        assert_eq!(
            url,
            "https://fetch.nexabloom.top/anime/4b5ed938de41e4ff532c02c27dfd143a/ede456520a20b3eafbb954fb2e654765/master.m3u8"
        );

        let signed = sign_megaplay_url(&url, 1_789_235_941_000).unwrap();
        let signed = Url::parse(&signed).unwrap();
        let token = signed
            .query_pairs()
            .find_map(|(key, value)| (key == "token").then(|| value.into_owned()))
            .unwrap();
        let (payload, signature) = token.split_once('.').unwrap();
        assert_eq!(
            general_purpose::URL_SAFE_NO_PAD.decode(payload).unwrap(),
            b"1789236061|4b5ed938de41e4ff532c02c27dfd143a/ede456520a20b3eafbb954fb2e654765"
        );
        assert_eq!(
            general_purpose::URL_SAFE_NO_PAD.decode(signature).unwrap(),
            [
                18, 62, 113, 78, 234, 149, 41, 228, 237, 207, 104, 20, 148, 209, 36, 103, 122, 153,
                155, 177, 79, 98, 162, 212, 18, 182, 146, 13, 202, 74, 67, 201,
            ]
        );
    }

    #[test]
    fn rejects_invalid_encrypted_megaplay_sources() {
        assert!(decrypt_megaplay_source("not-a-valid-aes-payload").is_err());
    }
}
