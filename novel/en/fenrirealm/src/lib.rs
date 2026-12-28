use novel_pages::*;
const BASE: &str = "https://fenrirealm.com";
pub struct Source;
#[cfg(target_arch = "wasm32")]
manatan_sdk::export_extension!(manatan_sdk::Extension::new().novel("fenrirealm", Source));
use manatan_sdk::browser::{
    self, WebViewExtractRequest, WebViewExtractResponse, WebViewSession, WebViewWaitUntil,
};
const API: &str = "/api/new/v2/series";
fn series(v: &Value) -> Result<CatalogItem> {
    let link = format!("{BASE}/series/{}", field(v, "slug")?);
    slug(&link)?;
    let cover = v["cover"]
        .as_str()
        .and_then(|v| url(BASE, v).ok())
        .map(String::from);
    let mut i = item(&link, field(v, "title")?, cover);
    i.tags = v["genres"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x["name"].as_str().map(String::from))
        .collect();
    i.description = v["description"].as_str().map(String::from);
    Ok(i)
}
fn slug(key: &str) -> Result<&str> {
    let p = parts(BASE, key, "series")?;
    if p.len() != 1 {
        return Err(Error::new("Invalid series URL"));
    }
    Ok(p[0])
}
fn list(n: u32, sort: &str, q: &str) -> Result<Paged<CatalogItem>> {
    let mut link = url(BASE, API)?;
    link.query_pairs_mut()
        .append_pair("page", &n.to_string())
        .append_pair("per_page", "12")
        .append_pair("sort", sort);
    if !q.trim().is_empty() {
        link.query_pairs_mut().append_pair("search", q.trim());
    }
    let data = api(BASE, link.as_str())?;
    let rows = data["data"]
        .as_array()
        .ok_or_else(|| Error::new("Missing series list"))?;
    Ok(Paged::new(
        rows.iter().map(series).collect::<Result<_>>()?,
        data["meta"]["last_page"].as_u64().unwrap_or(0) > u64::from(n),
    ))
}
fn toc(key: &str, rows: &Value) -> Result<Vec<NovelChapter>> {
    let mut out = vec![];
    for row in rows
        .as_array()
        .ok_or_else(|| Error::new("Missing chapter list"))?
    {
        if row["type"] != "text" || row["locked"]["price"] != 0 {
            continue;
        }
        let link = format!("{key}/{}", field(row, "slug")?);
        if parts(BASE, &link, "series")?.len() != 2 {
            continue;
        }
        let label = field(row, "name").unwrap_or("").trim();
        let name = match field(row, "title") {
            Ok(t) if label.is_empty() || t.starts_with(label) => t.into(),
            Ok(t) => format!("{label} — {t}"),
            Err(_) if label.is_empty() => {
                format!("Chapter {}", link.rsplit('/').next().unwrap_or_default())
            }
            Err(_) => label.into(),
        };
        out.push((
            row["index"].as_u64().unwrap_or(0),
            chapter(link, name, row["number"].as_f64().map(|n| n as f32)),
        ));
    }
    out.sort_by_key(|e| std::cmp::Reverse(e.0));
    Ok(out.into_iter().map(|e| e.1).collect())
}
impl NovelSource for Source {
    fn popular(&mut self, n: u32) -> Result<Paged<CatalogItem>> {
        list(n, "popular", "")
    }
    fn latest(&mut self, n: u32) -> Result<Paged<CatalogItem>> {
        list(n, "latest", "")
    }
    fn search(&mut self, q: &str, n: u32, _: &Value) -> Result<Paged<CatalogItem>> {
        list(n, "popular", q)
    }
    fn details(&mut self, i: CatalogItem) -> Result<CatalogItem> {
        let mut result = series(&api(BASE, &format!("{API}/{}", slug(&i.key)?))?)?;
        result.initialized = true;
        Ok(result)
    }
    fn chapters(&mut self, i: CatalogItem) -> Result<Vec<NovelChapter>> {
        toc(
            &i.key,
            &api(BASE, &format!("{API}/{}/chapters", slug(&i.key)?))?,
        )
    }
    fn text(&mut self, i: CatalogItem, c: NovelChapter) -> Result<NovelText> {
        let path = parts(BASE, &c.key, "series")?;
        if path.len() != 2 || path[0] != slug(&i.key)? {
            return Err(Error::new("Chapter does not match series"));
        }
        let response: WebViewExtractResponse = browser::extract(&WebViewExtractRequest {
            url: c.key.clone(),
            method: Default::default(),
            body: None,
            cookie_url: None,
            session: Some(WebViewSession {
                id: "reader".into(),
                ..Default::default()
            }),
            headers: vec![],
            user_agent: None,
            wait_until: Some(WebViewWaitUntil::DomReady),
            wait_for_script: None,
            wait_for_selector: Some(".chapter-view .reader-area p".into()),
            wait_for_event: None,
            script: include_str!("reader.js").into(),
            timeout_ms: Some(25000),
            cookies: false,
            headless: Some(true),
            preload_scripts: vec![],
            capture_requests: vec![],
            capture_events: vec![],
        })?;
        let data = response
            .value
            .ok_or_else(|| Error::new("No public chapter text"))?;
        wordpress_novel::chapter_text(
            &html::document(field(&data, "html")?),
            "body",
            &c.key,
            c.title,
        )
    }
    fn handle_url(&mut self, s: &str) -> Result<Option<UrlResolveResult>> {
        let Ok(p) = parts(BASE, s, "series") else {
            return Ok(None);
        };
        if p.len() > 2 {
            return Ok(None);
        }
        Ok(Some(resolve(
            format!("{BASE}/series/{}", p[0]),
            (p.len() == 2).then(|| s.trim_end_matches('/').to_owned()),
        )))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_text_only() {
        let rows = serde_json::json!([{"slug":"1","name":"","title":"Chapter 1","type":"text","locked":{"price":0}},{"slug":"2","type":"text","locked":{"price":2}}]);
        assert_eq!(
            toc("https://fenrirealm.com/series/a", &rows).unwrap().len(),
            1
        );
    }
}
