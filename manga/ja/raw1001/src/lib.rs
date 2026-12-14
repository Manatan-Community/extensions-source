use liliana_manga::LilianaConfig;
#[cfg(target_arch = "wasm32")]
use liliana_manga::LilianaMangaSource;

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
struct Raw1001;

impl LilianaConfig for Raw1001 {
    const BASE_URL: &'static str = "https://raw1001.net";
    const CONTENT_RATING: Option<&'static str> = Some("adult");
}

#[cfg(target_arch = "wasm32")]
manatan_sdk::export_extension!(
    manatan_sdk::Extension::new().manga("raw1001", LilianaMangaSource::<Raw1001>::default())
);

#[cfg(test)]
mod tests {
    use super::Raw1001;
    use liliana_manga::{
        extract_chapter_id, parse_chapters_html, parse_page_list_html, LilianaConfig,
        PageListResponseDto,
    };
    use manatan_sdk::{html, MangaPage, PageContent};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::process::Command;
    use url::Url;

    const MANIFEST: &str = include_str!("../manifest.json");
    const ICON: &[u8] = include_bytes!("../assets/icon.png");
    const ICON_SHA256: &str = "f40b1f906500efba773616e75e107b35f1acca60d068e85fdc0afea5a94a4415";

    #[test]
    fn metadata_matches_live_hosts_and_adult_rating() {
        let manifest: Value = serde_json::from_str(MANIFEST).expect("manifest parses");

        assert_eq!(manifest["id"], "raw1001");
        assert_eq!(manifest["contentType"], "manga");
        assert_eq!(manifest["license"], "Apache-2.0");
        assert_eq!(
            manifest["permissions"]["network"]["allow"],
            json!([
                "https://raw1001.net",
                "https://sg.cdnkk.top",
                "https://cdn.cdnkk.top",
                "https://mgraw1111.wordpress.com"
            ])
        );
        assert_eq!(
            manifest["sources"],
            json!([{
                "id": "raw1001",
                "name": "Raw1001",
                "lang": "ja",
                "contentType": "manga",
                "baseUrl": "https://raw1001.net",
                "contentRating": "adult",
                "capabilities": { "search": true, "latest": true, "filters": true, "urlResolution": true, "operations": ["manga.refresh"] },
                "listings": [
                    { "id": "popular", "name": "Popular" },
                    { "id": "latest", "name": "Latest" }
                ],
                "urlPatterns": [{ "pattern": "https://raw1001.net/manga/*", "kind": "item-or-chapter" }],
                "tags": ["liliana"]
            }])
        );
    }

    fn assert_declared_page_origins(pages: &[MangaPage], chapter_url: &str) {
        assert!(
            !pages.is_empty(),
            "no reader pages returned by {chapter_url}"
        );
        let manifest: Value = serde_json::from_str(MANIFEST).expect("manifest parses");
        let allowed = manifest["permissions"]["network"]["allow"]
            .as_array()
            .expect("network allowlist");
        let undeclared: std::collections::BTreeSet<_> = pages
            .iter()
            .map(|page| {
                let PageContent::Url { url, .. } = &page.content else {
                    panic!("expected a Raw1001 image URL in {chapter_url}");
                };
                Url::parse(url).unwrap().origin().ascii_serialization()
            })
            .filter(|origin| {
                !allowed
                    .iter()
                    .any(|pattern| pattern.as_str() == Some(origin))
            })
            .collect();
        assert!(
            undeclared.is_empty(),
            "{chapter_url} has undeclared image origins: {undeclared:?}"
        );
    }

    #[test]
    fn chapter_one_image_origin_is_declared() {
        let chapter_url = "https://raw1001.net/manga/kingudamu002/di1hua";
        let document = html::document(
            r#"<div class="separator" data-index="0"><a href="https://cdn.cdnkk.top/archive/page-01.webp"></a></div>
            <div class="separator" data-index="1"><a href="https://sg.cdnkk.top/current/page-02.webp"></a></div>"#,
        );
        let pages = parse_page_list_html(&document, chapter_url).unwrap();
        assert_eq!(pages.len(), 2);
        assert_declared_page_origins(&pages, chapter_url);
    }

    fn fetch_live(url: &str, ajax_referer: Option<&str>) -> (String, String) {
        let mut curl = Command::new("curl");
        curl.args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-time",
            "25",
            "--write-out",
            "\n%{url_effective}",
        ]);
        if let Some(referer) = ajax_referer {
            curl.args([
                "--referer",
                referer,
                "--header",
                "X-Requested-With: XMLHttpRequest",
                "--header",
                "Accept: application/json, text/javascript, */*; q=0.01",
            ]);
        }
        let output = curl.arg(url).output().expect("run curl");
        assert!(
            output.status.success(),
            "{url}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let response = String::from_utf8(output.stdout).expect("UTF-8 response");
        let (body, final_url) = response
            .rsplit_once('\n')
            .expect("response and effective URL");
        (body.to_owned(), final_url.to_owned())
    }

    #[test]
    #[ignore = "uses the live Raw1001 site"]
    fn live_reader_image_origins_are_declared() {
        let series_url = format!("{}/manga/kingudamu002", Raw1001::BASE_URL);
        let (body, final_url) = fetch_live(&series_url, None);
        let chapters = parse_chapters_html(&html::document(&body), &final_url).unwrap();
        let first = chapters
            .iter()
            .find(|chapter| chapter.chapter_number == Some(1.0))
            .expect("Kingdom Chapter 1");
        let latest = chapters.first().expect("Kingdom latest chapter");
        assert_ne!(
            first.url, latest.url,
            "need both an older chapter and a recent chapter"
        );
        for chapter in [first, latest] {
            let chapter_url = chapter.url.as_deref().expect("chapter URL");
            let (body, final_url) = fetch_live(chapter_url, None);
            let pages = parse_page_list_html(&html::document(&body), &final_url).unwrap();
            let pages = if pages.is_empty() {
                let id = extract_chapter_id(&body).unwrap();
                let ajax_url = format!("{}/ajax/image/list/chap/{id}", Raw1001::BASE_URL);
                let (body, _) = fetch_live(&ajax_url, Some(&final_url));
                let response: PageListResponseDto = serde_json::from_str(&body).unwrap();
                assert!(
                    response.status,
                    "reader AJAX request failed for {final_url}"
                );
                parse_page_list_html(&html::document(&response.html), &final_url).unwrap()
            } else {
                pages
            };
            assert_declared_page_origins(&pages, &final_url);
        }
    }

    #[test]
    fn icon_digest_matches_manifest() {
        let manifest: Value = serde_json::from_str(MANIFEST).expect("manifest parses");

        assert_eq!(manifest["assets"][0]["sha256"], ICON_SHA256);
        assert_eq!(format!("{:x}", Sha256::digest(ICON)), ICON_SHA256);
    }
}
