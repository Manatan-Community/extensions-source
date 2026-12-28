use novel_pages::*;
const BASE: &str = "https://curspe.com";
pub struct Source;
#[cfg(target_arch = "wasm32")]
manatan_sdk::export_extension!(manatan_sdk::Extension::new().novel("curspe", Source));
fn catalog(doc: &Html, n: u32) -> Result<Paged<CatalogItem>> {
    let mut out = Vec::new();
    for card in doc.select(&selector("article.jarc-card, a.novel-card")?) {
        let link = attr(card, "href")
            .or_else(|| {
                card.select(&selector("a.jarc-name").ok()?)
                    .next()
                    .and_then(|a| attr(a, "href"))
            })
            .ok_or_else(|| Error::new("Missing series link"))?;
        let link = url(BASE, &link)?.to_string();
        if parts(BASE, &link, "novels")?.len() != 1 {
            continue;
        }
        let title =
            text(card, ".jarc-name,h3")?.ok_or_else(|| Error::new("Missing series title"))?;
        let cover = card
            .select(&selector("img")?)
            .next()
            .and_then(|i| attr(i, "src"));
        out.push(item(&link, &title, cover));
    }
    let more = doc
        .select(&selector("[data-max-pages]")?)
        .next()
        .and_then(|a| attr(a, "data-max-pages"))
        .and_then(|s| s.parse::<u32>().ok())
        .is_some_and(|m| m > n)
        || doc
            .select(&selector("a.next.page-numbers")?)
            .next()
            .is_some();
    Ok(Paged::new(out, more))
}
fn list(n: u32, sort: &str, q: &str) -> Result<Paged<CatalogItem>> {
    let mut link = url(BASE, "/novels/")?;
    if q.trim().is_empty() {
        link.query_pairs_mut()
            .append_pair("orderby", sort)
            .append_pair("pg", &n.to_string());
    } else {
        link.query_pairs_mut()
            .append_pair("s", q.trim())
            .append_pair("paged", &n.to_string());
    }
    catalog(&page(BASE, link.as_str())?, n)
}
fn toc(doc: &Html, key: &str) -> Result<Vec<NovelChapter>> {
    let mut out = Vec::new();
    for a in doc.select(&selector("a.wn-chapter-item[data-locked='0']")?) {
        let Some(link) = attr(a, "href") else {
            continue;
        };
        let link = url(BASE, &link)?.to_string();
        if !link.starts_with(key) || parts(BASE, &link, "novels")?.len() != 2 {
            continue;
        }
        let name = text(a, ".wn-chapter-title")?
            .or_else(|| attr(a, "data-title"))
            .ok_or_else(|| Error::new("Chapter title missing"))?;
        out.push(chapter(link, name.clone(), wordpress_novel::number(&name)));
    }
    out.reverse();
    if out.is_empty() {
        return Err(Error::new("No public chapters available"));
    }
    Ok(out)
}
impl NovelSource for Source {
    fn popular(&mut self, n: u32) -> Result<Paged<CatalogItem>> {
        list(n, "views", "")
    }
    fn latest(&mut self, n: u32) -> Result<Paged<CatalogItem>> {
        list(n, "date", "")
    }
    fn search(&mut self, q: &str, n: u32, _: &Value) -> Result<Paged<CatalogItem>> {
        list(n, "date", q)
    }
    fn details(&mut self, mut i: CatalogItem) -> Result<CatalogItem> {
        let d = page(BASE, &i.key)?;
        let r = d.root_element();
        i.title = text(r, ".wn-title")?.ok_or_else(|| Error::new("Series not found"))?;
        i.description = text(r, ".wn-synopsis")?;
        i.cover = d
            .select(&selector("img.attachment-novel-cover-single")?)
            .next()
            .and_then(|a| attr(a, "src"))
            .map(ImageRequest::get)
            .or(i.cover);
        i.initialized = true;
        Ok(i)
    }
    fn chapters(&mut self, i: CatalogItem) -> Result<Vec<NovelChapter>> {
        toc(&page(BASE, &i.key)?, &i.key)
    }
    fn text(&mut self, i: CatalogItem, c: NovelChapter) -> Result<NovelText> {
        if !c.key.starts_with(&i.key) || parts(BASE, &c.key, "novels")?.len() != 2 {
            return Err(Error::new("Wrong series"));
        }
        wordpress_novel::chapter_text(&page(BASE, &c.key)?, ".chapter-content", &c.key, c.title)
    }
    fn handle_url(&mut self, s: &str) -> Result<Option<UrlResolveResult>> {
        let Ok(u) = url(BASE, s) else { return Ok(None) };
        let Ok(p) = parts(BASE, &u[..url::Position::AfterPath], "novels") else {
            return Ok(None);
        };
        if p.len() > 2 {
            return Ok(None);
        }
        let series = format!("{BASE}/novels/{}/", p[0]);
        Ok(Some(resolve(
            series.clone(),
            p.get(1).map(|x| format!("{series}{x}/")),
        )))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_chapters_only() {
        let d = html::document(
            r#"<a class="wn-chapter-item" data-title="Chapter 1" data-locked="0" href="/novels/a/one/"></a><a class="wn-chapter-item" data-title="Chapter 2" data-locked="1" href="/novels/a/two/"></a>"#,
        );
        assert_eq!(toc(&d, "https://curspe.com/novels/a/").unwrap().len(), 1);
    }
}
