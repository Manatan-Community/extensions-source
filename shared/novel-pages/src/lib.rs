pub use manatan_common::{attr, normalize_space, selector};
pub use manatan_sdk::{
    client::{BrowserChallengePolicy, Client},
    html::{self, ElementRef, Html},
    CatalogItem, Error, ImageRequest, NovelChapter, NovelSource, NovelText, Paged, Result,
    UrlResolveResult,
};
pub use serde_json::Value;
pub use url::Url;

pub fn url(base: &str, path: &str) -> Result<Url> {
    let root = Url::parse(base).map_err(|_| Error::new("Invalid site"))?;
    root.join(path)
        .ok()
        .filter(|u| {
            u.origin() == root.origin() && u.username().is_empty() && u.password().is_none()
        })
        .ok_or_else(|| Error::new("Unexpected novel URL"))
}
pub fn parts<'a>(base: &str, raw: &'a str, prefix: &str) -> Result<Vec<&'a str>> {
    let path = raw
        .strip_prefix(base)
        .and_then(|s| s.strip_prefix('/'))
        .and_then(|s| s.strip_prefix(prefix))
        .and_then(|s| s.strip_prefix('/'))
        .ok_or_else(|| Error::new("Wrong source or path"))?;
    let ids: Vec<_> = path.trim_end_matches('/').split('/').collect();
    if ids.iter().any(|s| {
        s.is_empty()
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'%'))
            || s.to_ascii_lowercase().contains("%2e")
            || s.to_ascii_lowercase().contains("%2f")
    }) {
        return Err(Error::new("Invalid source identifier"));
    }
    Ok(ids)
}
pub fn page(base: &str, link: &str) -> Result<Html> {
    let r = Client::browser()
        .get(url(base, link)?.as_str())
        .send_with_challenge(&BrowserChallengePolicy::cloudflare(base))?
        .error_for_status()?;
    url(base, r.final_url())?;
    Ok(html::document(r.text()?))
}
pub fn api(base: &str, link: &str) -> Result<Value> {
    Client::browser()
        .get(url(base, link)?.as_str())
        .send()?
        .error_for_status()?
        .json()
}
pub fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Error::new(format!("Missing {k}")))
}
pub fn text(root: ElementRef, css: &str) -> Result<Option<String>> {
    Ok(root
        .select(&selector(css)?)
        .next()
        .map(|n| normalize_space(&html::text(n)))
        .filter(|s| !s.is_empty()))
}
pub fn item(link: &str, title: &str, cover: Option<String>) -> CatalogItem {
    let mut i = CatalogItem::new(link, title);
    i.url = Some(link.into());
    i.language = Some("en".into());
    i.cover = cover.map(ImageRequest::get);
    i
}
pub fn chapter(link: String, name: String, num: Option<f32>) -> NovelChapter {
    NovelChapter {
        key: link.clone(),
        url: Some(link),
        title: Some(name),
        chapter_number: num,
        language: Some("en".into()),
        ..Default::default()
    }
}
pub fn resolve(link: String, ch: Option<String>) -> UrlResolveResult {
    UrlResolveResult {
        item: Some(item(&link, "", None)),
        novel_chapter: ch.map(|k| NovelChapter {
            key: k.clone(),
            url: Some(k),
            ..Default::default()
        }),
        ..Default::default()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unrelated_links() {
        let b = "https://site.test";
        for s in [
            "https://site.test.evil/series/a",
            "https://site.test/series/../a",
            "https://site.test/series/%2e%2e/a",
        ] {
            assert!(parts(b, s, "series").is_err())
        }
        assert!(url(b, "//elsewhere.test").is_err());
    }
}
