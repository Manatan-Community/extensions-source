use novel_pages::*;
const BASE: &str = "https://www.royalroad.com";
pub struct Source;
#[cfg(target_arch = "wasm32")]
manatan_sdk::export_extension!(manatan_sdk::Extension::new().novel("royalroad", Source));
fn fiction(link: &str) -> Result<String> {
    let p = parts(BASE, link, "fiction")?;
    if p[0].parse::<u64>().is_err() {
        return Err(Error::new("Missing fiction ID"));
    }
    Ok(format!("{BASE}/fiction/{}", p[0]))
}
fn listing(d: &Html, n: u32) -> Result<Paged<CatalogItem>> {
    let mut rows = Vec::new();
    for card in d.select(&selector(".fiction-list-item")?) {
        let Some(h) = card
            .select(&selector("a[href*='/fiction/']")?)
            .next()
            .and_then(|a| attr(a, "href"))
        else {
            continue;
        };
        let link = url(BASE, &h)?.to_string();
        let img = card.select(&selector("img")?).next();
        let title = text(card, ".fiction-title a,h2 a")?
            .or_else(|| img.and_then(|a| attr(a, "alt")))
            .ok_or_else(|| Error::new("Missing fiction title"))?;
        let cover = img
            .and_then(|a| attr(a, "src"))
            .and_then(|h| Url::parse(BASE).ok()?.join(&h).ok())
            .map(String::from);
        let mut i = item(&fiction(&link)?, &title, cover);
        i.url = Some(link);
        rows.push(i);
    }
    let next = n.saturating_add(1).to_string();
    let more = d
        .select(&selector(".pagination a[href]")?)
        .filter_map(|a| attr(a, "href"))
        .filter_map(|h| url(BASE, &h).ok())
        .any(|u| u.query_pairs().any(|(k, v)| k == "page" && v == next));
    Ok(Paged::new(rows, more))
}
fn list(n: u32, sort: &str, q: &str) -> Result<Paged<CatalogItem>> {
    let mut link = url(BASE, "/fictions/search")?;
    link.query_pairs_mut()
        .append_pair("page", &n.to_string())
        .append_pair("orderBy", sort);
    if !q.trim().is_empty() {
        link.query_pairs_mut().append_pair("title", q.trim());
    }
    listing(&page(BASE, link.as_str())?, n)
}
fn toc(d: &Html, key: &str) -> Result<Vec<NovelChapter>> {
    let mut rows = Vec::new();
    for node in d.select(&selector("script")?) {
        let raw = node.text().collect::<String>();
        let Some((_, tail)) = raw.split_once("window.chapters") else {
            continue;
        };
        let Some(tail) = tail.trim_start().strip_prefix('=') else {
            continue;
        };
        let Some(Ok(values)) = serde_json::Deserializer::from_str(tail)
            .into_iter::<Vec<Value>>()
            .next()
        else {
            continue;
        };
        for v in values {
            let link = url(BASE, field(&v, "url")?)?.to_string();
            if fiction(&link)? != key || !link.contains("/chapter/") {
                return Err(Error::new("Invalid chapter URL"));
            }
            rows.push(chapter(
                link,
                field(&v, "title")?.into(),
                Some((rows.len() + 1) as f32),
            ));
        }
        break;
    }
    if rows.is_empty() {
        for a in d.select(&selector(
            "#chapters tr td:first-child a[href*='/chapter/']",
        )?) {
            let Some(h) = attr(a, "href") else { continue };
            let link = url(BASE, &h)?.to_string();
            if fiction(&link)? == key {
                rows.push(chapter(link, normalize_space(&html::text(a)), None))
            }
        }
    }
    if rows.is_empty() {
        return Err(Error::new("No public chapters on this fiction page"));
    }
    rows.reverse();
    Ok(rows)
}
impl NovelSource for Source {
    fn popular(&mut self, n: u32) -> Result<Paged<CatalogItem>> {
        list(n, "popularity", "")
    }
    fn latest(&mut self, n: u32) -> Result<Paged<CatalogItem>> {
        list(n, "last_update", "")
    }
    fn search(&mut self, q: &str, n: u32, _: &Value) -> Result<Paged<CatalogItem>> {
        list(n, "relevance", q)
    }
    fn details(&mut self, mut i: CatalogItem) -> Result<CatalogItem> {
        let d = page(BASE, &fiction(&i.key)?)?;
        let root = d.root_element();
        i.title =
            text(root, ".fic-title h1,h1")?.ok_or_else(|| Error::new("Fiction title missing"))?;
        i.description = text(root, ".description .hidden-content,.description")?;
        i.authors = text(root, ".fic-title a[href*='/profile/']")?
            .into_iter()
            .collect();
        i.cover = d
            .select(&selector("meta[property='og:image']")?)
            .next()
            .and_then(|n| attr(n, "content"))
            .or_else(|| {
                d.select(&selector(".fic-header img, img.cover-art, .fiction-info img").ok()?)
                    .next()
                    .and_then(|img| attr(img, "src"))
            })
            .and_then(|h| Url::parse(BASE).ok()?.join(&h).ok())
            .map(String::from)
            .map(ImageRequest::get)
            .or(i.cover);
        i.tags = d
            .select(&selector(".fiction-tag")?)
            .map(|a| normalize_space(&html::text(a)))
            .collect();
        i.initialized = true;
        Ok(i)
    }
    fn chapters(&mut self, i: CatalogItem) -> Result<Vec<NovelChapter>> {
        let key = fiction(&i.key)?;
        toc(&page(BASE, &key)?, &key)
    }
    fn text(&mut self, i: CatalogItem, c: NovelChapter) -> Result<NovelText> {
        if fiction(&c.key)? != fiction(&i.key)? || !c.key.contains("/chapter/") {
            return Err(Error::new("Invalid chapter"));
        }
        wordpress_novel::chapter_text(&page(BASE, &c.key)?, ".chapter-content", &c.key, c.title)
    }
    fn handle_url(&mut self, s: &str) -> Result<Option<UrlResolveResult>> {
        let Ok(u) = url(BASE, s) else { return Ok(None) };
        let link = &u[..url::Position::AfterPath];
        let Ok(key) = fiction(link) else {
            return Ok(None);
        };
        Ok(Some(resolve(
            key,
            link.contains("/chapter/").then(|| link.to_string()),
        )))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listing_and_chapters() {
        let d = html::document(
            r#"<div class="fiction-list-item"><a href="/fiction/5/book"><img alt="A"></a></div><script>window.chapters = [{"title":"One","url":"/fiction/5/book/chapter/10/one"},{"title":"Two","url":"/fiction/5/book/chapter/11/two"}];</script>"#,
        );
        let i = listing(&d, 1).unwrap().entries.remove(0);
        assert_eq!(i.title, "A");
        assert_eq!(toc(&d, &i.key).unwrap()[0].title.as_deref(), Some("Two"));
        assert!(toc(&d, "https://www.royalroad.com/fiction/6").is_err());
    }
}
