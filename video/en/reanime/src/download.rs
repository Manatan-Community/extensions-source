use manatan_sdk::browser::{
    self, WebViewExtractRequest, WebViewExtractResponse, WebViewSession, WebViewWaitUntil,
};
use manatan_sdk::{client::Client, Error, PlayerArg, Result, VideoStream};
use serde_json::Value;
use url::Url;

use super::{media_headers, validate_player_url};

pub(super) fn resolve(player_url: &str, language: &str, name: &str) -> Result<VideoStream> {
    let metadata_url = metadata_url(player_url)?;
    let response = Client::browser()
        .get(metadata_url.as_str())
        .header("Accept", "application/json")
        .header("Referer", player_url)
        .timeout_ms(4_000)
        .max_body_bytes(64 * 1024)
        .send()?
        .error_for_status()?;
    let payload = response.json()?;
    let mut media = parse_metadata(&payload)?;
    if media.url.query().is_none() {
        let mut page = metadata_url;
        let path = page.path().trim_end_matches("/__data.json").to_owned();
        page.set_path(&path);
        media.url = download_link(&page, &media.url)?;
    }
    let ready = Client::browser()
        .get(media.url.as_str())
        .header("Range", "bytes=0-63")
        .header("Referer", "https://flixcloud.cc/")
        .timeout_ms(6_000)
        .max_body_bytes(16 * 1024)
        .send()?;
    if ready.status() != 206 || !media_header(ready.bytes()) {
        return Err(Error::new(
            "ReAnime server did not return playable video bytes",
        ));
    }

    let quality = media.quality.map(str::to_owned);
    let display_name = quality
        .as_ref()
        .map_or_else(|| name.to_string(), |q| format!("{name} · {q}"));
    Ok(VideoStream {
        url: media.url.into(),
        name: Some(display_name),
        quality,
        format: Some(media.format.into()),
        size_bytes: media.size,
        preferred: language == "sub",
        initialized: true,
        headers: media_headers(),
        mpv_args: vec![PlayerArg {
            name: "alang".into(),
            value: if language == "dub" {
                "eng"
            } else {
                "jpn,zho,kor"
            }
            .into(),
        }],
        extra: [("previewVtt".into(), Value::String(media.preview.into()))].into(),
        ..VideoStream::default()
    })
}

// Let the provider run its own verification and generate its normal download.
// Hand the resulting link to the native player instead of saving a second copy.
fn download_link(page: &Url, expected: &Url) -> Result<Url> {
    let response: WebViewExtractResponse = browser::extract(&WebViewExtractRequest {
        url: page.to_string(),
        cookie_url: Some("https://flixcloud.cc".into()),
        session: Some(WebViewSession {
            id: "reanime-download".into(),
            ..Default::default()
        }),
        wait_until: Some(WebViewWaitUntil::DomReady),
        wait_for_script: Some(
            r#"(() => {
            if (location.origin !== 'https://flixcloud.cc') return true;
            if (window.manatanFile) return true;
            const button = label => [...document.querySelectorAll('button')]
                .find(b => b.textContent.trim() === label && !b.disabled);
            if (!window.manatanRequested) {
                const request = button('Get Download Link');
                if (!request) return false;
                window.manatanRequested = true;
                request.click();
            }
            const save = button('Download File');
            if (save && !window.manatanSaving) {
                window.manatanSaving = true;
                document.addEventListener('click', event => {
                    const link = event.target.closest('a[href]');
                    if (link && link.pathname.startsWith('/download/')) {
                        event.preventDefault();
                        window.manatanFile = link.href;
                    }
                }, true);
                save.click();
            }
            return !!window.manatanFile;
        })()"#
                .into(),
        ),
        script: "window.manatanFile || ''".into(),
        timeout_ms: Some(30_000),
        headless: Some(true),
        cookies: true,
        headers: vec![("Referer".into(), "https://reanime.cz/".into())],
        method: Default::default(),
        body: None,
        user_agent: None,
        wait_for_selector: None,
        wait_for_event: None,
        preload_scripts: vec![],
        capture_requests: vec![],
        capture_events: vec![],
    })?;
    if Url::parse(&response.final_url)
        .map_err(super::url_error)?
        .origin()
        != page.origin()
    {
        return Err(Error::new("Unexpected download page redirect"));
    }
    checked_link(
        expected,
        response
            .value
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )
}

fn checked_link(expected: &Url, raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| Error::new("No download link was returned"))?;
    if url.origin() != expected.origin()
        || url.path() != expected.path()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !url
            .query_pairs()
            .any(|(k, v)| k == "token" && !v.is_empty())
    {
        return Err(Error::new("Unexpected download link"));
    }
    Ok(url)
}

fn metadata_url(player_url: &str) -> Result<Url> {
    validate_player_url(player_url)?;
    let mut url = Url::parse(player_url).map_err(super::url_error)?;
    let id = url
        .path()
        .trim_end_matches('/')
        .strip_prefix("/e/")
        .unwrap_or_default();
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Error::new("Invalid ReAnime player ID"));
    }
    let path = format!("/d/{id}/__data.json");
    url.set_path(&path);
    url.set_fragment(None);
    Ok(url)
}

struct Media<'a> {
    url: Url,
    preview: Url,
    format: &'static str,
    quality: Option<&'a str>,
    size: Option<u64>,
}

// SvelteKit's data response stores objects in a value table. The integers
// in the object fields are indices into that table, not the actual values.
fn parse_metadata(payload: &Value) -> Result<Media<'_>> {
    let invalid = || Error::new("ReAnime returned invalid download metadata");
    let table = payload["nodes"]
        .as_array()
        .and_then(|nodes| nodes.iter().rev().find_map(|node| node["data"].as_array()))
        .ok_or_else(invalid)?;
    let field = |entry: &Value| {
        entry
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|i| table.get(i))
    };
    let root = table.first().ok_or_else(invalid)?;
    let video = field(&root["video"]).ok_or_else(invalid)?;
    let download = field(&root["download"]).ok_or_else(invalid)?;
    if field(&download["disabled"]).and_then(Value::as_bool) == Some(true) {
        return Err(Error::new("The provider disabled downloads for this file"));
    }
    let file = field(&video["fileId"])
        .and_then(Value::as_str)
        .filter(|id| {
            id.len() == 36
                && id.bytes().enumerate().all(|(i, b)| {
                    if [8, 13, 18, 23].contains(&i) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                })
        })
        .ok_or_else(invalid)?;
    let token = field(&download["token"])
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty());
    if token.is_none()
        && field(&download["tokenPath"])
            .and_then(Value::as_str)
            .is_none()
    {
        return Err(invalid());
    }
    let base = field(&download["base"])
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let mut url = Url::parse(base).map_err(|_| invalid())?;
    if url.scheme() != "https"
        || url.path() != "/"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.host_str().is_some_and(|host| {
            host == "flixcloud.cc"
                || host
                    .strip_prefix("fetch")
                    .and_then(|host| host.strip_suffix(".flixcloud.cc"))
                    .is_some_and(|number| number.bytes().all(|b| b.is_ascii_digit()))
        })
    {
        return Err(invalid());
    }
    let format = match field(&video["filename"])
        .and_then(Value::as_str)
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("mkv") => "mkv",
        Some("mp4") => "mp4",
        _ => {
            return Err(Error::new(
                "ReAnime download has an unsupported video format",
            ))
        }
    };
    let preview = url
        .join(&format!("thumbnails_vtt/{file}"))
        .map_err(|_| invalid())?;
    url.set_path(&format!("/download/{file}"));
    if let Some(token) = token {
        url.query_pairs_mut().append_pair("token", token);
    }

    Ok(Media {
        url,
        preview,
        format,
        quality: field(&video["resolution"])
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty()),
        size: field(&video["sizeBytes"]).and_then(Value::as_u64),
    })
}

fn media_header(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) || bytes.get(4..8) == Some(b"ftyp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_the_provider_download_and_preview_from_the_svelte_value_table() {
        let payload = json!({"type":"data","nodes":[null,{"type":"data","data":[
            {"video":1,"download":2},
            {"fileId":3,"filename":4,"resolution":5,"sizeBytes":6},
            {"base":7,"token":8},
            "19eff0b7-3592-4b90-8f4f-34f2e1fa6e2a","Episode.mkv","1080p",256000,
            "https://fetch8.flixcloud.cc","example-token"
        ]}]});
        let result = parse_metadata(&payload).unwrap();
        assert_eq!(result.url.host_str(), Some("fetch8.flixcloud.cc"));
        assert_eq!(result.url.query(), Some("token=example-token"));
        assert!(result.preview.path().starts_with("/thumbnails_vtt/"));
        assert_eq!(result.quality, Some("1080p"));
        assert_eq!(result.size, Some(256000));
        assert_eq!(result.format, "mkv");
        let mut untrusted = payload;
        untrusted["nodes"][1]["data"][7] = json!("https://fetch8.flixcloud.cc.example.org");
        assert!(parse_metadata(&untrusted).is_err());
    }

    #[test]
    fn browser_link_must_match_the_selected_origin_and_file() {
        let mut payload = json!({"nodes":[{"data":[
            {"video":1,"download":2},
            {"fileId":3,"filename":4},
            {"base":5,"tokenPath":6,"disabled":7},
            "19eff0b7-3592-4b90-8f4f-34f2e1fa6e2a","Episode.mkv",
            "https://fetch8.flixcloud.cc","/file/verification",false
        ]}]});
        let expected = parse_metadata(&payload).unwrap().url;
        assert!(expected.query().is_none());
        let valid = format!("{expected}?token=example");
        assert!(checked_link(&expected, &valid).is_ok());
        let mut with_user = Url::parse(&valid).unwrap();
        with_user.set_username("fixture").unwrap();
        for bad in [
            valid.replace("fetch8.", "other."),
            valid.replace("19eff0b7", "29eff0b7"),
            with_user.into(),
            valid.replace("https://", "http://"),
            valid.replace("token=example", "token="),
            expected.to_string(),
        ] {
            assert!(checked_link(&expected, &bad).is_err());
        }
        payload["nodes"][0]["data"][7] = json!(true);
        assert!(parse_metadata(&payload).is_err());
    }

    #[test]
    fn keeps_the_server_variant_and_checks_video_signatures() {
        let url = metadata_url("https://flixcloud.cc/e/sample?v=2").unwrap();
        assert_eq!(
            url.as_str(),
            "https://flixcloud.cc/d/sample/__data.json?v=2"
        );
        assert!(media_header(&[0x1a, 0x45, 0xdf, 0xa3]));
        assert!(media_header(b"0000ftypisom"));
        assert!(!media_header(b"<html>"));
    }
}
