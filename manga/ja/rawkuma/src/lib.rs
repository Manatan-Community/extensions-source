use manatan_common::{absolute_url, extract_number, normalize_space, selector};
use manatan_sdk::{
    client::Client,
    html::{self, Html},
    model::{
        CatalogItem, FilterDefinition, ImageRequest, MangaChapter, MangaPage, Paged, SortOption,
        SortSelection, UrlResolveResult,
    },
    Error, MangaSource, Result,
};
use serde_json::Value;
use url::Url;

const BASE: &str = "https://rawkuma.net";
const SORTS: [&str; 5] = ["popular", "newest", "added", "oldest", "title"];

struct Rawkuma;

// Keep existing library keys stable even though the website moved its pages.
fn series_key(url: &str) -> Result<String> {
    let canonical = link(url)?;
    Ok(canonical[BASE.len()..].replacen("/series/", "/manga/", 1))
}

fn link(key: &str) -> Result<String> {
    let full = absolute_url(BASE, key)?;
    let u = Url::parse(&full).map_err(|e| Error::new(e.to_string()))?;
    if u.origin().ascii_serialization() != BASE {
        return Err(Error::new("Invalid series origin"));
    }
    let path = u
        .path()
        .trim_end_matches('/')
        .replacen("/manga/", "/series/", 1);
    if !path.starts_with("/series/") {
        return Err(Error::new("Invalid series path"));
    }
    Ok(format!("{BASE}{path}"))
}
fn document(url: &str) -> Result<Html> {
    let r = Client::browser()
        .get(url)
        .cookies_for(BASE)
        .send()?
        .error_for_status()?;
    Ok(html::document(r.text()?))
}
fn list(query: &str, page: u32, sort: &str) -> Result<Paged<CatalogItem>> {
    let mut u = Url::parse("https://rawkuma.net/library").unwrap();
    u.query_pairs_mut()
        .append_pair("sort", sort)
        .append_pair("page", &page.max(1).to_string())
        .append_pair("q", &query.replace('–', "-"));
    let d = document(u.as_str())?;
    let title = selector("a.v17LatestTitle[href]")?;
    let img = selector("img[src]")?;
    let mut items = Vec::new();
    for card in d.select(&selector("article.v17LatestCard")?) {
        let Some(a) = card.select(&title).next() else {
            continue;
        };
        let url = link(a.value().attr("href").unwrap())?;
        let mut item = CatalogItem::new(series_key(&url)?, normalize_space(&html::text(a)));
        item.url = Some(url);
        item.language = Some("ja".into());
        item.content_rating = Some("adult".into());
        item.cover = card
            .select(&img)
            .next()
            .and_then(|i| i.value().attr("src"))
            .map(ImageRequest::get);
        items.push(item);
    }
    let next = d.select(&selector(".pagination a[href]")?).any(|a| {
        a.value()
            .attr("href")
            .and_then(|h| u.join(h).ok())
            .is_some_and(|l| {
                l.query_pairs()
                    .any(|(k, v)| k == "page" && v == (page + 1).to_string())
            })
    });
    Ok(Paged::new(items, next))
}
impl MangaSource for Rawkuma {
    fn popular(&mut self, page: u32) -> Result<Paged<CatalogItem>> {
        list("", page, "popular")
    }
    fn latest(&mut self, page: u32) -> Result<Paged<CatalogItem>> {
        list("", page, "newest")
    }
    fn filters(&mut self) -> Result<Vec<FilterDefinition>> {
        Ok(vec![FilterDefinition::Sort {
            id: "sort".into(),
            name: "Sort".into(),
            options: SORTS
                .iter()
                .map(|s| SortOption {
                    value: s.to_string(),
                    label: s.to_string(),
                })
                .collect(),
            default: Some(SortSelection {
                index: 0,
                ascending: false,
            }),
        }])
    }
    fn search(&mut self, q: &str, page: u32, f: &Value) -> Result<Paged<CatalogItem>> {
        let sort = &f["sort"];
        let selected = sort
            .as_str()
            .or_else(|| sort["value"].as_str())
            .or_else(|| SORTS.get(sort["index"].as_u64()? as usize).copied())
            .filter(|value| SORTS.contains(value))
            .unwrap_or("popular");
        list(q, page, selected)
    }

    fn details(&mut self, mut i: CatalogItem) -> Result<CatalogItem> {
        let url = link(&i.key)?;
        let d = document(&url)?;
        i.title = d
            .select(&selector("main h1, h1")?)
            .next()
            .map(html::text)
            .ok_or_else(|| Error::new("Missing series title"))?;
        i.description = d
            .select(&selector(".mangaSynopsis")?)
            .next()
            .map(html::text);
        i.tags = d
            .select(&selector("a.mangaGenreBtn")?)
            .map(html::text)
            .collect();
        i.cover = d
            .select(&selector("main img[src*='/cover/']")?)
            .next()
            .and_then(|i| i.value().attr("src"))
            .map(ImageRequest::get)
            .or(i.cover);
        i.url = Some(url);
        i.initialized = true;
        Ok(i)
    }
    fn chapters(&mut self, i: CatalogItem) -> Result<Vec<MangaChapter>> {
        let d = document(&link(&i.key)?)?;
        d.select(&selector("a.chapterMainLink[href]")?)
            .map(|a| {
                let url = link(a.value().attr("href").unwrap())?;
                let t = normalize_space(&html::text(a));
                Ok(MangaChapter {
                    key: url.clone(),
                    url: Some(url),
                    chapter_number: extract_number(&t),
                    title: Some(t),
                    language: Some("ja".into()),
                    ..Default::default()
                })
            })
            .collect()
    }
    fn pages(&mut self, _: CatalogItem, c: MangaChapter) -> Result<Vec<MangaPage>> {
        let url = link(&c.key)?;
        natsuid_manga::parse_pages_html(&document(&url)?, &url, "img.readerPage")
    }
    fn item_url(&mut self, i: &CatalogItem) -> Result<Option<String>> {
        link(&i.key).map(Some)
    }
    fn chapter_url(&mut self, _: &CatalogItem, c: &MangaChapter) -> Result<Option<String>> {
        link(&c.key).map(Some)
    }
    fn handle_url(&mut self, candidate: &str) -> Result<Option<UrlResolveResult>> {
        let Ok(url) = link(candidate) else {
            return Ok(None);
        };
        let (book, chapter) = url
            .split_once("/chapter/")
            .map(|(b, _)| (b, Some(url.clone())))
            .unwrap_or((&url, None));
        Ok(Some(UrlResolveResult {
            item: Some(self.details(CatalogItem::new(series_key(book)?, ""))?),
            chapter_key: chapter,
            ..Default::default()
        }))
    }
}
#[cfg(target_arch = "wasm32")]
manatan_sdk::export_extension!(manatan_sdk::Extension::new().manga("rawkuma", Rawkuma));
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};

    const MANIFEST: &str = include_str!("../manifest.json");
    const ICON: &[u8] = include_bytes!("../assets/icon.png");
    const ICON_SHA256: &str = "241f75509486150d6df210dde1b7bb58ebd90cdd30da05aadef7f1953645744a";

    #[test]
    fn legacy_series_and_current_chapters_stay_on_the_site() {
        assert_eq!(
            link("/manga/example/").unwrap(),
            "https://rawkuma.net/series/example"
        );
        assert_eq!(
            link("/series/example/chapter/2").unwrap(),
            "https://rawkuma.net/series/example/chapter/2"
        );
        assert!(link("https://other.invalid/series/example").is_err());
        assert_eq!(
            series_key("https://rawkuma.net/series/example").unwrap(),
            "/manga/example"
        );
    }

    #[test]
    fn metadata_matches_expected_configuration() {
        let manifest: Value = serde_json::from_str(MANIFEST).expect("manifest parses");

        assert_eq!(manifest["id"], "rawkuma");
        assert_eq!(manifest["contentType"], "manga");
        assert_eq!(manifest["license"], "Apache-2.0");
        assert_eq!(
            manifest["permissions"]["network"]["allow"],
            json!([
                "https://rawkuma.net",
                "https://*.rawkuma.net",
                "https://*.rawkuma.com",
                "https://*.kumacdn.club",
                "https://*.kyut.dev"
            ])
        );
        assert_eq!(manifest["permissions"]["cookies"], true);
        assert_eq!(manifest["permissions"]["webview"], true);
        assert_eq!(
            manifest["sources"],
            json!([{
                "id": "rawkuma",
                "name": "Rawkuma",
                "lang": "ja",
                "contentType": "manga",
                "baseUrl": "https://rawkuma.net",
                "contentRating": "adult",
                "capabilities": {
                    "search": true,
                    "latest": true,
                    "filters": true,
                    "urlResolution": true
                },
                "listings": [
                    { "id": "popular", "name": "Popular" },
                    { "id": "latest", "name": "Latest" }
                ],
                "urlPatterns": [
                    { "pattern": "https://rawkuma.net/series/*", "kind": "item-or-chapter" },{ "pattern": "https://rawkuma.net/manga/*", "kind": "item-or-chapter" }
                ],
                "tags": ["natsuid"]
            }])
        );
    }

    #[test]
    fn icon_digest_matches_manifest() {
        let manifest: Value = serde_json::from_str(MANIFEST).expect("manifest parses");

        assert_eq!(manifest["assets"][0]["sha256"], ICON_SHA256);
        assert_eq!(format!("{:x}", Sha256::digest(ICON)), ICON_SHA256);
    }
}
